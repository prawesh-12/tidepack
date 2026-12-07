# Pack format

A pack is one append-only file of sealed objects, a sealed footer that indexes them, and a short plaintext trailer. The same bytes are used on local disk, on an SSH remote and in S3: pushes copy packs as they are.

Status: **implemented**. Everything on this page is part of the format.

## Layout

```text
offset 0   header   8 bytes
             magic     4 bytes  "TDPK"
             version   u8       1
             flags     u8       bit 0 = encrypted (always 1), bit 1 = tree pack, other bits 0
             reserved  u16      0
offset 8   entries  sealed objects (see encryption.md), back to back, no separators
           footer   sealed with footer_key and Padmé-padded (see encryption.md)
           trailer  16 bytes, never encrypted
             footer_offset  u64
             footer_len     u32
             magic          4 bytes  "TDPE"
```

All integers are little-endian.

Pinned bytes: a data pack's header is `54 44 50 4b 01 01 00 00`; a tree pack's is `54 44 50 4b 01 03 00 00`.

### Footer plaintext

```text
count    u32
entries  count × 45 bytes, in offset order
  id          32 bytes  keyed object id (object-encoding.md)
  kind        u8        1 chunk, 2 tree, 3 snapshot
  offset      u64       from the start of the file
  stored_len  u32       bytes on disk: nonce + padded ciphertext + tag
```

The footer is sealed with the pack header as part of its associated data, so a footer can't be moved onto a pack of the other kind. Compression and raw length are not in the footer: they live inside each sealed object.

## Pack id and file name

- **Pack id** = plain BLAKE3 of the whole file, header to trailer. It is a hash of ciphertext, so it reveals nothing about content. It is computed while writing.
- Final path: `<store>/packs/<first 2 hex of id>/<64 hex>.pack`.
- While being written: `<store>/tmp/<16 random hex>.pack.tmp`.

## Two kinds of pack

- **Data packs** hold only chunks (flag bit 1 clear).
- **Tree packs** hold only trees and snapshots (flag bit 1 set).

Keeping trees together lets sync and `verify` read every tree without touching file data.

## Size

A writer seals a pack when the next entry would take its entry bytes past **32 MiB**, and at every commit. Small packs are merged later by gc.

## Sealing

1. Append entries to `tmp/x.pack.tmp` through a buffer, hashing every byte written.
2. Write the sealed footer and the trailer.
3. Flush the buffer, then `fsync` the file.
4. Create `packs/ab/` if missing (mode `0700`) and `fsync` `packs/`.
5. Rename the file to `packs/ab/<id>.pack`.
6. `fsync` `packs/ab/`.

After the folder fsync the pack is durable and immutable, but it is **not part of the store** until the single SQLite commit that records it (see [architecture](../architecture.md)). A pack on disk with no row in `meta.db` is an orphan that gc removes.

## Opening a pack

A reader rejects the whole pack as corrupt unless all of these hold:

- header magic `TDPK`, version 1, reserved bytes zero, the encrypted flag set, no unknown flag bits;
- trailer magic `TDPE`, `footer_offset ≥ 8`, and `footer_offset + footer_len + 16` equals the file size;
- the footer opens with the footer key;
- `4 + count × 45` fits in the footer plaintext, and every byte after the entries is zero;
- entries start at offset 8, each starts where the previous one ended, and the last ends at `footer_offset`;
- every entry's kind matches the pack kind.

Header and trailer checks need no key; a storage server (`serve`) applies them to every pack it receives.

## Reading one object

1. Read `stored_len` bytes at `offset` (positioned reads; packs are never memory-mapped, because a truncated file under a mapping crashes the process).
2. Open the sealed object with its id, kind and repository id as associated data.
3. Check the raw length against the cap for the kind; decompress to exactly that length.
4. Check that the ID computed with the authenticated repository version, footer entry kind and plaintext equals the stored ID.
5. Any failure is a `Corrupt` error naming the pack and the object. The bytes are never returned.

## What a storage server can see

A pack's id, its size, whether it is a tree pack, and the padded length of its footer. Not how many objects it holds, where they start, or their ids.

Readers validate footer and entry lengths before allocating. New packs bound their sealed footer to the 16 MiB wire limit. Locally, legacy footers may span all entries permitted by the historical 32 MiB data target. A push copies selected entries into wire-sized packs when an older pack exceeds either wire limit. Indexed offsets, kinds, IDs and lengths must match the authenticated footer.
