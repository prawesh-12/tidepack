# 0006. One writer thread and one SQLite commit per snapshot

- **Status:** Accepted
- **Date:** 2026-11-30

## Context
Hashing and compressing are CPU work and should use every core. Writing to packs and SQLite must be ordered and crash-safe. A snapshot must never be reported as saved before it is durable.

## Options considered
| Option | For | Against |
|---|---|---|
| Every worker writes its own packs and rows | Maximum parallelism | Many writers fight over SQLite; ordering and crash safety get hard |
| Acknowledge early, write in the background | Faster-looking snapshots | Needs pending maps and tombstones to stay correct (as Blobasaur found); "saved" may be a lie after a crash |
| **Parallel hashers, one writer, one commit** | Simple ordering; group commit; nothing is "saved" until it is | The writer can become the bottleneck |

## Decision
- Hashing and compression run in parallel. Finished chunks go to a single writer thread over a bounded channel of 64 items ([`crossbeam-channel::bounded`](https://docs.rs/crossbeam-channel/0.5/crossbeam_channel/fn.bounded.html)). When the writer falls behind, the full channel slows the hashers instead of filling memory.
- Commit order: data first, pointer last. Packs are written, `fsync`ed, renamed into place, and the folder is `fsync`ed. Then **one** SQLite transaction inserts the index rows and the snapshot row and moves the ref.
- Every process that writes holds the store lock (`store.lock`).
- Cleanup work (gc deletes) goes through the same writer, in small batches.

## Consequences
- A crash before the commit leaves the old state untouched, with orphan packs that gc removes. A crash after it leaves the full snapshot. There is no third state.
- No rename dance for refs: the SQLite commit is the single moment a snapshot starts to exist.
- Why the folder `fsync` matters: a rename isn't durable until its directory is synced ([LWN: ensuring data reaches disk](https://lwn.net/Articles/457667/), [Dan Luu: files are hard](https://danluu.com/file-consistency/)).
- If the writer proves to be the bottleneck, the benchmarks will show it, and a change needs a new ADR.
