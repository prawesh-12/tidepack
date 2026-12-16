# Encryption

Every Tidepack repository is encrypted. There is no plaintext mode: a master key is made at `init`, wrapped with `age` for each identity allowed to open the store, and every working key is derived from it. Object contents, pack footers and small metadata records are sealed with XChaCha20-Poly1305, and their lengths are padded with Padmé.

Status: **implemented**. Everything on this page is part of the format.

## Keys

```text
master_key   32 bytes from the OS random number generator, made once at init

object_key   = BLAKE3 derive_key("tidepack 2026-11-30 object encryption v1",      master_key)
footer_key   = BLAKE3 derive_key("tidepack 2026-11-30 pack footer encryption v1", master_key)
record_key   = BLAKE3 derive_key("tidepack 2026-11-30 record encryption v1",      master_key)
id_key       = BLAKE3 derive_key("tidepack 2026-11-30 object id v1",              master_key)
name_key     = BLAKE3 derive_key("tidepack 2026-11-30 ref name v1",               master_key)
chunk_poly   = BLAKE3 derive_key("tidepack 2026-11-30 chunker polynomial v1",     master_key)
chunk_aes    = BLAKE3 derive_key("tidepack 2026-11-30 chunker block cipher v1",   master_key)
```

The context strings are part of the format. Never reuse one for another purpose, and never use `master_key` directly. Each derived key lives in one `RepoKeys` value, is zeroized on drop, and is never printed (`Debug` says `RepoKeys(<redacted>)`). The object, footer, record and name keys are held in `secrecy::SecretBox`; the id key and the chunker keys have their own types that zeroize on drop. `RepoKeys` cannot be cloned.

`chunk_poly` is read as the first 16 bytes little-endian, reduced modulo `2^127 − 1`; a result of zero becomes one. It is the keyed Chk-PHTE polynomial described in [chunking](chunking.md). `chunk_aes` is the chunker's AES-256 key.

Randomness for keys and nonces comes only from the OS random number generator.

## Padmé padding

```rust
pub fn padme(l: u64) -> u64 {
    if l < 2 { return l; }
    let e = 63 - u64::from(l.leading_zeros());          // floor(log2 l)
    let s = 64 - u64::from(e.leading_zeros());          // floor(log2 e) + 1
    let mask = (1u64 << (e - s)) - 1;
    (l + mask) & !mask
}
```

This is the Padmé rule from Nikitin et al., *Reducing Metadata Leakage from Encrypted Files and Communication with PURBs* (PETS 2019). Only the top `O(log log n)` bits of a length can vary inside a bucket, and the overhead is at most 12%. For example, `padme(9) = 10`, `padme(100) = 104`, `padme(1000) = 1024`, `padme(1_048_577) = 1_081_344`.

## Sealing an object

```text
inner  = compression (u8: 0 none, 1 zstd) || raw_len (u32 LE) || data_len (u32 LE) || data || zero bytes
         total length of inner = padme(9 + data_len)
nonce  = 24 random bytes
aad    = "tidepack object v1" || repo_id (16 bytes) || id (32 bytes) || kind (u8)
stored = nonce (24) || XChaCha20Poly1305(object_key).encrypt(nonce, inner, aad)
```

The ciphertext includes the 16-byte authentication tag. Overhead is therefore 40 bytes plus at most 12% padding.

`open_object` checks, in order: the authentication tag; `data_len <= len(inner) − 9`; every padding byte is zero; the total length is exactly the padded length; `compression` is 0 or 1; and `raw_len` is within the cap for the kind. Any failure is an error, never a partial result.

The repository id, object id and kind are in the AAD so that swapping two stored objects, pointing a footer at another object's bytes, or copying an object from another repository fails authentication instead of returning the wrong data. The compression flag and raw length are inside the ciphertext, so storage never learns how compressible an object was or its exact uncompressed size.

## Sealing a pack footer

```text
inner  = footer plaintext || zero bytes up to padme(len)
aad    = "tidepack pack footer v1" || repo_id (16 bytes) || pack header (8 bytes)
stored = nonce (24) || XChaCha20Poly1305(footer_key).encrypt(nonce, inner, aad)
```

The footer plaintext starts with its entry count (see the [pack format](pack.md)), so the zero padding can be removed unambiguously.

## Sealing a record

Small metadata stored on remotes uses one shape. Record types are `1` for ref state and `2` for repository configuration; new types are added to this page.

```text
inner  = record_type (u8) || body_len (u32 LE) || body (JSON, no extra whitespace) || zero bytes
         total length of inner = padme(5 + body_len)
aad    = "tidepack record v1" || repo_id (16 bytes) || record_type || caller context
stored = nonce (24) || XChaCha20Poly1305(record_key).encrypt(nonce, inner, aad)
```

For a ref record the caller context is the ref's hidden name. Opening with a different record type or context fails authentication.

## Key files

A key file lives in the store at `keys/<key_id>.age`, where `key_id` is the first 16 hex characters of the BLAKE3 hash of the file's bytes. The file is binary `age`, not armored. Its plaintext is this JSON, serialized with no extra whitespace:

```json
{"v":2,"repo_id":"<32 hex>","master_key":"<64 hex>"}
```

The authenticated integer `v` selects the repository’s [object ID algorithm](object-encoding.md#ids). All wraps of one repository use the same version. New repositories use 2. Clients supporting only 1 reject 2 on unlock. Clients reject unknown versions.

There is one key file per recipient. Adding access writes a **new** key file that wraps the same master key. Removing a key file is not revocation: anyone who opened the store before still knows the master key. Real revocation is a re-key, and the repository's re-key command says so.

Accepted recipients are X25519 (`age1…`), passphrase (scrypt), plugin recipients for hardware keys (`age1yubikey1…`, `age1se1…`, `age1tpm1…`, through the `age` crate's plugin feature when the plugin is installed), and native hybrid post-quantum recipients (`age1pq…`).

Unlocking tries every key file with every available identity. The first file that decrypts and whose `repo_id` matches wins. If none match, the error distinguishes no key files, no matching identity, and a key file for another repository.

## Identity file

The local identity is `$TIDEPACK_CONFIG_DIR/identity.txt`: an age secret key in a file with mode `0600`, inside a directory with mode `0700`. New identities are hybrid post-quantum (`AGE-SECRET-KEY-PQ-1…`); X25519 identities still open key files that were wrapped to them. The first `tidepack init` on a machine creates it if it is missing, and its public half is always a recipient of a new repository's first key file.

The file is opened with `O_NOFOLLOW`. It is refused if it is a symlink, is not owned by the current user, or is group- or world-readable, and the error says how to fix it, as OpenSSH does for private keys. The identity file is the one thing a user must carry to a new machine themselves, like an SSH key.

## Recovery keys and passphrases

A recovery key is 32 bytes from the OS random number generator, shown once as 52 base32 characters in groups of four (64 characters including the separating hyphens), and stored offline by the user. It wraps the master key with age's scrypt recipient, so it is symmetric and post-quantum safe today. It is the way back if every machine is lost.

A generated passphrase uses the same alphabet and grouping. A user-chosen passphrase is read from standard input and must be at least 16 characters; it is never accepted as a command-line argument or environment variable, because both leak into process lists and shell history.

## Process hardening

Before any command unlocks keys, Tidepack calls `setrlimit(Resource::Core, 0)` and, on Linux, `set_dumpable_behavior(NotDumpable)`. A crash therefore cannot write keys to a core dump, and another process of the same user cannot attach with `ptrace`. Native identity, recovery-file and passphrase input buffers are cleared on drop. Libraries, I/O buffers, recovery output and swap can retain copies. Tidepack disables core dumps before opening keys.

Swap can still hold memory. Use encrypted swap; Tidepack does not `mlock`, which would require `unsafe`.

## What storage can see

| Hidden | Visible |
|---|---|
| File contents, names, folder layout, symlink targets, agent sessions, snapshot messages, machine names, ref names, the repository's workspace name | Number of packs and their padded sizes; when uploads happen; padded object sizes (an SSH remote's index); which objects are equal (same keyed id); which packs hold trees; ref version and fence numbers, the owning machine's random id and its lease expiry on SSH remotes (needed for compare-and-swap with fencing) |

Identical plaintext chunks produce identical keyed ids and padded sizes, so storage can tell that two pieces are equal without learning what they are. This is inherent to deduplication. Encryption also does not hide the fact that two snapshots are related, or the total amount stored.

## Post-quantum

Data is encrypted with 256-bit symmetric keys, which are considered safe against quantum computers. The weak point is the public-key wrapping of the master key: data stolen today could be decrypted later when the master key is unwrapped ("harvest now, decrypt later"). Recovery keys and passphrases use scrypt and are already post-quantum safe. The `age` 0.13 crate ships native `age1pq` recipients (ML-KEM-768 with X25519), so new local identities are hybrid post-quantum by default and a re-key can add a post-quantum key file to an existing repository. Key files wrapped to an X25519 identity keep working.

The CLI loads a native PQ identity or a private single-line recovery file supplied with `--unlock-file FILE`. The store API also accepts existing X25519 identities. Each wrap independently opens the master key. Adding stronger wraps leaves earlier wraps usable. See the [recovery instructions](../security.md#recover-access-on-another-machine).
