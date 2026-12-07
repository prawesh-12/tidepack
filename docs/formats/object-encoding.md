# Object encoding

This page fixes the bytes of every object Tidepack stores: chunks, trees and snapshots. The same object must encode to the same bytes on every machine and every version, so that peers with the same repository keys and ID version agree on its name.

Status: **implemented**. The source of truth for object ids and encodings.

## Ids

An id is 32 bytes:

```text
v1 = BLAKE3 keyed hash (id key, plaintext encoding)
v2 = BLAKE3 keyed hash (id key, kind byte || plaintext encoding)
```

The authenticated key-file version selects the algorithm for every ID in the repository, including verification. The kind byte is 1 for chunk, 2 for tree and 3 for snapshot. Writers create v2 repositories. Reads and writes to a v1 repository continue using v1.

The key belongs to the repository (see [encryption](encryption.md)), so ids are a MAC. Only key holders can compute them. A chunk's plaintext is its raw bytes; a tree's and a snapshot's are the encodings below.

- Text form: 64 lowercase hex characters.
- Short form: the first 12 hex characters, used in `tidepack log`.
- A user-supplied id prefix must be at least 6 hex characters; the CLI rejects ambiguous prefixes.

## Primitive rules

| Name | Layout |
|---|---|
| `u8`, `u16`, `u32`, `u64`, `i64` | little-endian, fixed width |
| `bytes16` | `u16` length, then that many bytes |
| `bytes32` | `u32` length, then that many bytes |
| `id` | 32 raw bytes |

There is no padding, alignment or optional trailing field. A decoder rejects trailing bytes, unknown kinds and every rule broken below. A layout change gets a new magic, never a silent extension.

## Object kinds

| Kind | Code | Plaintext |
|---|---|---|
| Chunk | `1` | raw file bytes, split by [chunking](chunking.md) |
| Tree | `2` | `TPT1` encoding |
| Snapshot | `3` | `TPS1` encoding |

## Tree (`TPT1`)

```text
magic        4 bytes   "TPT1"
count        u32
entries      count × entry, sorted by name bytes (memcmp), names unique

entry:
  kind       u8        1 = file, 2 = symlink, 3 = dir
  name       bytes16   1..=255 bytes; no NUL, no '/', not "." or ".."
  if file:
    perm       u32      st_mode & 0o777
    mtime_sec  i64      seconds since the Unix epoch (may be negative)
    mtime_nsec u32      0..=999_999_999
    size       u64      total file size
    nchunks    u32
    chunks     nchunks × id, in file order
  if symlink:
    target     bytes32  1..=4096 bytes, exactly what readlink returned
  if dir:
    perm       u32
    tree       id       child tree; an empty folder points at the empty tree
```

Names are sorted by raw bytes, never by locale. `"B"` (0x42) sorts before `"a"` (0x61), and NFD `é` (0x65 0xcc 0x81) sorts before NFC `é` (0xc3 0xa9).

Not stored, on purpose: owner, group, setuid/setgid/sticky bits, extended attributes, ACLs, hard-link identity, and folder or symlink mtimes.

The empty tree is `54 50 54 31 00 00 00 00` (`TPT1`, count 0). Its id differs per repository because it is keyed.

## Snapshot (`TPS1`)

```text
magic          4 bytes   "TPS1"
root           id        root tree
nparents       u8        0..=8
parents        nparents × id
created_at_ms  u64       Unix time in milliseconds
method         u8        1 = Hook, 2 = DoubleScan, 3 = FsSnapshot, 4 = Fuzzy
machine_id     bytes16   UUID string of the machine
machine_name   bytes16   human name, defaults to the hostname
message        bytes32   UTF-8, may be empty
workspace_path bytes32   absolute checkout path at capture time, raw bytes
has_sessions   u8        0 or 1
sessions       id        only when has_sessions = 1
tool_version   bytes16   for example "tidepack 0.1.0"
```

`workspace_path` lets handoff rewrite old paths inside agent session files.

## Errors

A decoder returns one of: `BadMagic`, `Truncated`, `TrailingBytes`, `UnsortedOrDuplicateName`, `InvalidName`, `BadKind`, `BadMethod`, `TooManyParents`, `NsecOutOfRange`, `TargetTooLong`, `EmptyTarget`, `BadSessionsFlag`, `InvalidUtf8`, `BadPerm` (a file or folder `perm` above `0o777`: setuid, setgid and sticky bits are never stored). `TreeBuilder` applies the same entry rules, so a tree it builds always decodes. It never panics and never allocates from an untrusted count without first bounding that count by the bytes that remain.
