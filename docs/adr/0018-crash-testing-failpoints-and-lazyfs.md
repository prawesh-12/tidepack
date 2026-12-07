# 0018. Crash testing: crash points, a kill loop and LazyFS

- **Status:** Accepted
- **Date:** 2026-12-05
- **Revised:** 2026-12-07, before the first release. The power-loss test now restores the last acknowledged tree after each cut. The earlier check compared only newly completed snapshots against the live folder.

## Context
Tidepack promises that a snapshot, once `snap` returns, survives a crash or power loss, and that a crash never leaves a half-written snapshot ([ADR 0006](0006-single-writer-single-commit-point.md)). Unit tests can't show this: what matters is the order of `write`, `fsync`, `rename` and the SQLite commit, and what the disk still holds when the power goes. Studies of real applications ([Pillai et al., OSDI '14](https://www.usenix.org/conference/osdi14/technical-sessions/presentation/pillai)) find that crash bugs hide exactly there.

Two different failures need two different tests. Killing a process (`kill -9`) checks the **order** of writes, but the kernel's page cache survives it, so it can't show a missing `fsync`. A power cut loses everything not yet synced, which checks **durability**.

## Options considered
| Option | For | Against |
|---|---|---|
| The `fail` crate ([tikv/fail-rs](https://github.com/tikv/fail-rs)) | Mature; many actions (panic, sleep, return) | A global registry and a dependency in the store, for the one action we need |
| **Own crash points behind a cargo feature** | About 40 lines; compiled out of normal builds; `abort()` behaves like `kill -9` | Only one action; we maintain it |
| Only random `kill -9` | No code in the product at all | Rarely lands on the dangerous moments; can't be replayed |
| [CrashMonkey](https://github.com/utsaslab/crashmonkey) or `dm-log-writes` | Records and replays every block write | Kernel modules and root; hard to run in CI |
| **[LazyFS](https://github.com/dsrhaslab/lazyfs)** ([VLDB '24](https://www.vldb.org/pvldb/vol17/p3017-ramos.pdf)) | A FUSE filesystem with its own page cache that can drop every unsynced write on command; runs as a normal user | Linux only; needs FUSE; slower |

## Decision
- **Crash points**: a `failpoint(name)` call at each point of the write order, compiled only with the `failpoints` cargo feature. It aborts the process when `TIDEPACK_FAILPOINT` is `name`, or `name:N` for the N-th hit. The names are pinned in [formats/verify.md](../formats/verify.md).
- **Kill tests** (`tidepack-e2e`, `--features failpoints`): one deterministic crash at every point, a crash during restore, and a loop of random crash points and `kill -9` at random moments within a snap's measured duration. After each crash, `verify` must pass and restoring `main` must give the last confirmed tree, or the new one only if the crash came after `COMMIT`.
- **Power-loss test** (`tests/lazyfs/run.sh`): the store lives on LazyFS. At random moments a snap is killed and LazyFS drops every unsynced write. After remount, `verify` must pass. Each acknowledged ID must still resolve, and restoring the latest one into a fresh checkout must reproduce the saved file set and contents.
- `verify --rebuild-index` rebuilds `meta.db` from the packs, since the index is only a cache ([ADR 0002](0002-packs-for-bytes-sqlite-for-metadata.md)).

## Consequences
- The write order is tested at every point on every CI run, and durability whenever LazyFS is available.
- A test binary is built with the feature into `target/failpoints`; release builds never contain crash points. The feature is the only test seam in the write path.
- LazyFS runs on Linux only. macOS durability rests on `sync_all` (`F_FULLFSYNC`) and review.
- If an operation is added to the write order, it gets a crash point and a row in the table.
