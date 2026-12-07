# 0003. Name every object by a keyed BLAKE3 hash of its plaintext

- **Status:** Accepted
- **Date:** 2026-11-30
- **Revised:** 2026-11-30, before the first public release, in the security hardening ([ADR 0016](0016-remotes-are-untrusted-storage.md)): an earlier draft named objects by plain (unkeyed) BLAKE3. Changed so that ids reveal nothing to someone without the key.

- **Superseded for new repositories by:** [ADR 0022](0022-version-object-ids-by-kind.md)

## Context
Chunks, trees and snapshots need names. Content-addressing (naming data by its hash, as [git does](https://git-scm.com/book/en/v2/Git-Internals-Git-Objects)) gives deduplication for free, lets every read be checked, and makes re-sending data harmless. But ids end up wherever data goes: in pack footers, in indexes, in protocol messages. With a plain hash, anyone who sees ids and holds a copy of some file can compute that file's id and confirm the store contains it.

## Options considered
| Option | For | Against |
|---|---|---|
| SHA-256, unkeyed (restic's choice) | Universal | Confirms known files to anyone who sees ids; slower than BLAKE3 |
| BLAKE3, unkeyed | Very fast | Same leak |
| **BLAKE3 in keyed mode, key derived from the repository's master key** (Borg's approach, with HMAC or keyed BLAKE2/BLAKE3: [Borg security internals](https://borgbackup.readthedocs.io/en/stable/internals/security.html)) | Ids reveal only equality, never content; same speed as unkeyed BLAKE3 | No deduplication across repositories; tests need a fixed test key |

## Decision
An object's id is `blake3::keyed_hash(id_key, encoded plaintext)`, 32 bytes, for every object kind. `id_key` is derived from the master key with BLAKE3's key derivation and a fixed context string ([ADR 0005](0005-encryption-always-on-padded.md)). Every object read is checked against its id before use; a mismatch is an error.

The only unkeyed BLAKE3 uses are names of things that are already ciphertext: pack ids (the hash of an encrypted pack file) and key-file names.

## Consequences
- A stolen bucket or a storage server can't test whether you store a given file.
- Ids can't be computed without the key, so ids, chunking and encryption all depend on one master key; there's no plaintext mode.
- Two repositories never share chunks, even for identical files.
- Changing a repository's key changes every id, so real key revocation means rewriting the kept history under a new key: `tidepack rekey` ([ADR 0015](0015-gc-grace-leases-fresh-mark.md)).
