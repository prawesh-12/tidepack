# 0004. Keyed content-defined chunking (Chk-PHTE) for big files

- **Status:** Accepted
- **Date:** 2026-11-30
- **Revised:** 2026-11-30, before the first public release, in the security hardening ([ADR 0016](0016-remotes-are-untrusted-storage.md)): an earlier draft used FastCDC with its public gear table. Changed because public cut points can fingerprint files.

## Context
Most files in a code workspace are small, but workspaces also hold big ones: bundles, SQLite files, git pack files, model weights. Changing a few bytes of a 200 MB file shouldn't store 200 MB again, so big files are cut at points chosen by their content.

But where a file is cut is a **fingerprint**: the sequence of chunk lengths identifies a known file even through encryption. In 2025, [Truong, Merz, Scarlata, Günther and Paterson](https://eprint.iacr.org/2025/558) (ACM CCS 2025) showed that the keyed chunkers in Borg, Bupstash, Duplicacy, Restic and Tarsnap (secret gear tables, secret polynomials, random seeds) all allow the key to be recovered from a single known file, after which fingerprinting works again. They also gave a provably secure construction.

## Options considered
| Option | For | Against |
|---|---|---|
| Whole-file hashing only | One hash per file; nothing to fingerprint inside a file | A 1-byte change re-stores the whole file |
| FastCDC with its public gear table | Fast, well known | Cut points are a public function of the content: fingerprintable |
| FastCDC or a rolling hash with a secret table or seed | Cheap | The folklore approach the 2025 paper broke |
| **Chk-PHTE: rolling polynomial hash over a 64-byte window in GF(2^127 − 1), then AES-256 as a PRF, cut when the output's low bits are zero** | Provably secure (cut decisions look like independent coin flips to anyone without the key) | Slower: one 127-bit multiply and one AES call per byte. A prototype ran at about 75 MB/s per core, against about 1,500 MB/s for FastCDC on the same core: about as slow as zstd compression |

## Decision
- Files up to 1 MiB are one chunk.
- Larger files are cut with Chk-PHTE exactly as in the paper's Fig. 4, inside its canonical chunking loop (Fig. 1). Minimum 256 KiB, maximum 4 MiB, cut probability 2^-19 per position, so chunks average about 768 KiB.
- The polynomial key and the AES key are derived from the master key.
- Each chunk is compressed once with zstd level 3, and stored raw if compression doesn't make it smaller.
- An optimised (batched) implementation must produce exactly the same cut points as a plain reference implementation.

## Consequences
- Storage can't use chunk boundaries to recognise files, even ones it chose and sent you.
- Chunking big files costs more CPU; the benchmarks publish the cost next to FastCDC's. Small files, the common case, aren't affected.
- Identical chunks still look identical (same keyed id, same padded length); that's inherent to deduplication. Padding and packing limit what else leaks ([ADR 0005](0005-encryption-always-on-padded.md)).
- The thresholds are stored per repository, so changing defaults never re-chunks an existing store.
