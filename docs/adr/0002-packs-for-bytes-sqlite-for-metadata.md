# 0002. Store bytes in append-only pack files and metadata in SQLite

- **Status:** Accepted
- **Date:** 2026-11-30

## Context
A snapshot can hold hundreds of thousands of chunks. Writing them must be fast, a crash at any moment must leave the store at the old state or the new one, and the same data must be easy to send to another machine or to an S3 bucket.

## Options considered
| Option | For | Against |
|---|---|---|
| One file per chunk | Simplest | Millions of files; inode and file-handle limits; slowest |
| All chunks as BLOB rows in SQLite (the approach of [Zerodha's Blobasaur](https://zerodha.tech/blog/high-performance-distributed-blob-storage/)) | Transactional and simple; SQLite beats one-file-per-blob for small blobs ([SQLite: internal vs external blobs](https://www.sqlite.org/intern-v-extern-blob.html)) | Every byte goes through the B-tree and is written twice (WAL, then checkpoint); an S3 bucket can't host a SQLite file, so remotes would need a second format |
| **Append-only pack files + SQLite for metadata** | Sequential writes, one `fsync` per pack, bytes written once; local and remote stores use the same pack files | Two pieces to keep consistent (solved by the commit order in [ADR 0006](0006-single-writer-single-commit-point.md)) |

A prototype benchmark (Python, 60,000 chunks averaging 6.5 KiB, SQLite in WAL mode with `synchronous = FULL`, on an in-memory filesystem to measure the engines alone):

| Engine | Write | Random read | Read in pack order |
|---|---|---|---|
| All chunks in SQLite | 2.18 s | 1.25 s | n/a |
| Packs + SQLite index | 0.20 s | 0.25 s | 0.07 s |

The Rust implementation re-runs this on a real disk; results will be published with the other benchmarks.

## Decision
Chunk bytes go into append-only pack files of about 32 MiB, each ending in a footer that lists its objects. SQLite (`meta.db`, WAL mode, `synchronous = FULL`) holds the object index, refs, snapshot list, stat cache and gc state.

## Consequences
- Writes are sequential and fast; restore and push read in pack order, which is faster still.
- Packs are the source of truth: `tidepack verify --rebuild-index` can rebuild the SQLite index from pack footers alone.
- Deleting data means rewriting packs (repack) rather than deleting rows ([ADR 0015](0015-gc-grace-leases-fresh-mark.md)).
- `synchronous = FULL` costs one extra sync per snapshot; `NORMAL` could lose the last commits on power loss ([SQLite pragma docs](https://www.sqlite.org/pragma.html#pragma_synchronous)), which would break the "saved means saved" promise.
