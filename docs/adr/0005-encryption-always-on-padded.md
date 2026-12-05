# 0005. Encryption always on: one master key wrapped with age, sealed and padded objects

- **Status:** Accepted
- **Date:** 2026-11-30
- **Revised:** 2026-11-30, before the first public release, in the security hardening ([ADR 0016](0016-remotes-are-untrusted-storage.md)): an earlier draft made encryption optional, using age for the data itself. Changed to always-on encryption with padding.

## Context
Snapshots go to other machines, backup disks and S3 buckets. A stolen bucket must reveal nothing about contents, names or structure, and as little as practical about sizes. Encryption has to be cheap enough for tens of thousands of objects per snapshot.

## Options considered
| Option | For | Against |
|---|---|---|
| Optional encryption (a plaintext mode) | Simpler debugging | Two formats to secure and test; keyed ids and keyed chunking need a key anyway |
| [age](https://age-encryption.org/v1) for every object | One well-reviewed tool | About 200 bytes and a public-key operation per object |
| **One master key wrapped with age per recipient; XChaCha20-Poly1305 per object; Padmé padding** | 40 bytes plus at most 12% per object, over 1 GB/s; many people, machines or hardware keys can each unwrap the master key; sizes are blurred | Two layers of cryptography to get right |

The master-key pattern is the one [restic](https://restic.readthedocs.io/en/stable/100_references.html) and Borg use.

## Decision
- Every repository is encrypted. A random 32-byte master key is wrapped with age, one key file per recipient: X25519 identities, generated passphrases or recovery keys (scrypt), hardware keys through age plugins, and native post-quantum recipients once the Rust `age` library supports them.
- Separate keys for objects, pack footers, small records, ids, ref names and the chunker are derived from the master key with [BLAKE3 `derive_key`](https://docs.rs/blake3/latest/blake3/fn.derive_key.html) and fixed context strings.
- Each object is sealed as `nonce (24 random bytes) || XChaCha20-Poly1305(compression flag || raw length || data length || data || zero padding)`. The authenticated data binds the repository id, the object's id and its kind. The padded length follows the Padmé rule ([Nikitin et al., PETS 2019](https://petsymposium.org/popets/2019/popets-2019-0056.php)).
- Pack footers and small records (ref states, the repository config) are sealed and padded the same way.
- Keys live only in zeroizing secret containers; core dumps are disabled before keys are loaded.

## Consequences
- Packs are pushed as they are, with no re-encryption.
- Swapped, relabelled or transplanted objects fail to decrypt instead of returning wrong data.
- Random 24-byte nonces make nonce reuse practically impossible (the reason for XChaCha rather than 12-byte-nonce ChaCha20).
- The data itself uses 256-bit symmetric keys, considered safe against quantum computers. X25519 key wrapping is not; recovery keys and passphrases are, and native post-quantum recipients become the default when available.
- XChaCha20-Poly1305 isn't key-committing. That only matters if one ciphertext is tried under several keys, which Tidepack never does.
- Losing every way to unwrap the master key loses the data. `tidepack init` suggests making a recovery key.
