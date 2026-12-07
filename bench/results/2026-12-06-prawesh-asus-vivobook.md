# Benchmark results (2026-12-06, prawesh-asus-vivobook)

Measured with `bench/run.sh` (hyperfine timings, warm cache) and
`bench/engine` (storage engines, chunker speed, security costs).
Raw numbers: the JSON files in `raw/` next to this file, merged into
`2026-12-06-prawesh-asus-vivobook.json`.

## Machine

- **CPU:** 12th Gen Intel(R) Core(TM) i5-12450H (12 threads)
- **RAM:** 15.3 GiB
- **Disk:** nvme0n1 INTEL SSDPEKNU512GZ 476.9G nvme
- **Filesystem (repo):** ext4
- **OS:** Ubuntu 26.04.1 LTS
- **Kernel:** 7.0.0-44-generic
- **Power:** plugged in (AC online)
- **Tidepack:** tidepack 0.1.0
- **Tidepack commit:** f922a0a08829bbd1b4f1fb3a2b7ee4592cf0f315
- **hyperfine:** hyperfine 2.0.0
- **rsync:** rsync  version 3.5.2  protocol version 33
- **restic:** restic 0.18.1 compiled with go1.26.0 on linux/amd64
- **git:** git version 2.53.0
- **rustc:** rustc 1.100.1 (20ddd0171 2026-11-25)

## Workload timings (hyperfine medians)

| Workload | First snap | Next snap (1 file) | Hook snap | Restore to empty | Fork | git worktree | cp -r |
|---|---|---|---|---|---|---|---|
| rust | 1,437 ms | 74.7 ms | 67.6 ms | 252 ms | 103 ms | 18.5 ms | 149 ms |
| python | 871 ms | 118 ms | 144 ms | 177 ms | 2,808 ms | 26.0 ms | 26.7 ms |
| nextjs | 2,682 ms | 235 ms | 172 ms | 1,273 ms | 1,173 ms | 19.2 ms | 326 ms |

Hook budget (plan 22): under 300 ms warm on the `rust` workload.
Measured rust hook snap: **67.6 ms**. Within the 300 ms budget.

## Comparisons (same folder, competitor defaults)

| Workload | rsync first | rsync second | restic first | restic second | Tidepack push first | Tidepack push second |
|---|---|---|---|---|---|---|
| nextjs | 855 ms | 128 ms | 10,026 ms | 1,118 ms | 111.4 MiB | 3.6 KiB |
| python | 86.4 ms | 56.4 ms | 5,223 ms | 760 ms | 18.1 MiB | 3.9 KiB |
| rust | 281 ms | 57.2 ms | 1,638 ms | 771 ms | 92.8 MiB | 9.2 KiB |

Transfer bytes, first and second run (1 file changed between):

| Workload | Tidepack push 1 | Tidepack push 2 | rsync 1 | rsync 2 |
|---|---|---|---|---|
| nextjs | 111.4 MiB | 3.6 KiB | 385.3 MiB | 612.7 KiB |
| python | 18.1 MiB | 3.9 KiB | 27.6 MiB | 48.7 KiB |
| rust | 92.8 MiB | 9.2 KiB | 389.5 MiB | 83.0 KiB |

## Sizes

| Workload | Store | Workspace folder | Store / folder |
|---|---|---|---|
| nextjs | 121.2 MiB | 383.9 MiB | 0.32 |
| python | 19.0 MiB | 27.5 MiB | 0.69 |
| rust | 94.0 MiB | 389.3 MiB | 0.24 |

Store size is the whole store home (all snapshots kept so far in that
bench store) after the setup snap and push, not one snapshot.

## Budget checks

- Second push bytes < 5% of first (nextjs): 0.003%. Within budget.
- Second push bytes < 5% of first (python): 0.021%. Within budget.
- Second push bytes < 5% of first (rust): 0.010%. Within budget.
- Hook snap after a 100 MB binary rewrite (rust): 9,522 ms. Recorded, no budget (plan 22).
- Rescan of 100,000 unchanged files (no-change snap): 1,113 ms. Within the 1.5 s budget.

## Storage engines (§8.5 re-run in Rust, real disk)

Workload: 60,000 chunks, average 6,665 bytes (381.4 MiB plaintext), 5 runs each, fresh directory per run.
Engine A stores plaintext blobs in a `WITHOUT ROWID` SQLite table (WAL,
`synchronous = FULL`, 1,000 rows per transaction). Engine B is the shipped
store: objects compressed, sealed and appended to packs, index in SQLite,
1,000 objects per write transaction.

| Engine | Write | Random read | Sequential (pack) order | Size on disk |
|---|---|---|---|---|
| A: all in SQLite | 32,088 ms | 1,124 ms | 1,093 ms | 488.0 MiB |
| B: packs + SQLite index | 9,556 ms | 490 ms | 468 ms | 27.9 MiB |

For reference, the original Python run (design doc §8.5, 30 Nov 2026, tmpfs,
SQLite 3.46, same workload): A write 2.18 s, random read 1.25 s, disk 509 MB
(+28%); B write 0.20 s, random read 0.25 s, pack-order read 0.07 s, disk
396 MB + index. Ours is the same workload on a real disk, so fsync costs
are included in both engines here.

Packs write 3.4× faster than all-in-SQLite on this disk.

## The cost of security

- Keyed Chk-PHTE chunker: **77 MB/s per core** (256 chunks over 1.0 GiB).
- FastCDC v2020 (bench-only baseline, same min/avg/max shape): 2356 MB/s per core.
- Keyed chunker budget: at least 70 MB/s. Within budget. The gap is the price of keyed boundaries (AES + field arithmetic per position); small files skip the chunker entirely.

- Sealing + Padmé padding overhead on incompressible chunks: **3.3%** of plaintext (1.3 MiB to 1.3 MiB). Bound is 12%; small objects carry the fixed seal overhead, large ones the padding rule.

- Object ids at 6656 bytes: keyed_hash 2,479 ns/op vs plain hash 2,482 ns/op.

## Dedupe threshold study (ripgrep release tags)

Each tag was built and snapped (sources + `target/`) under three
chunk-parameter sets. `stored` sums sealed entry bytes (no tree objects);
wall time is the bench walk + chunk + store; chunker time is the
chunking pass alone. Files at or under `small_file_max` skip the chunker.

| Parameters (small_file_max / min_len+lambda) | Tags | Stored entries (sum) | Chunks (sum) | Wall (sum) | Chunker (sum) | meta.db (avg) |
|---|---|---|---|---|---|---|
| 256K/256K | 10 | 4,269 MiB | 121,773 | 423 s | 117 s | 1.5 MiB |
| 1M/768K-default | 10 | 4,334 MiB | 83,182 | 341 s | 144 s | 826.0 KiB |
| 4M/2M | 10 | 4,415 MiB | 72,657 | 193 s | 97 s | 756.8 KiB |

Reading it: the shipped default (1M/768K) stores 1.5% more than the finest
setting (256K/256K) with 32% fewer chunks, and the coarsest (4M/2M) stores
3.4% more with 40% fewer chunks still. That is the dedupe cost of bigger thresholds
is small on real build trees, while the wall time drops from 423 s to 193 s
because files under 4 MiB skip the chunker entirely. The default sits at a
reasonable knee: most of the chunk-count saving for a 1.5% storage premium.

## Where Tidepack loses, and why

- Chunking big files is ~31× slower than FastCDC (77 vs 2356 MB/s per core): keyed boundaries cost AES + field arithmetic at every position. Files up to 1 MiB skip the chunker, so ordinary source snaps barely notice. The extreme case is in the budget checks: a hook snap after a 100 MB binary rewrite takes 9.5 s, almost all of it chunking, compressing and sealing the new binary. Rebuilds that rewrite large binaries will feel this on every turn.
- First snapshots trail rsync's first transfer (rust: 1,437 ms vs 281 ms; nextjs: 2,682 ms vs 855 ms) because rsync streams raw bytes while Tidepack chunks, compresses, seals, builds trees and indexes. Against restic's first backup Tidepack is comparable (rust 1,437 ms vs 1,638 ms; python 871 ms vs 5,223 ms; nextjs 2,682 ms vs 10,026 ms). Restic has no bulk chunking advantage here, and its second backups are slower than Tidepack's next snaps on every workload.
- Transfer bytes are where Tidepack wins back: a second push after one changed file sends 3.6 to 9.2 KiB (under 0.03% of the first push) where rsync resends 48 to 613 KiB, and first pushes send 24 to 29% of rsync's bytes on the heavy workloads (66% on python). That is dedupe plus compression. Rsync was run with defaults, no compression.
- Fork is the weakest comparison on this machine: git worktree adds a checkout in ~20 ms by sharing the object store, while Tidepack fork snapshots the folder and then copies file by file, 103 ms on rust, 2,808 ms on python, 1,173 ms on nextjs. Ext4 has no reflinks to fall back on, so it pays a full copy plus per-file overhead. Nextjs `cp -r` takes 326 ms. On a reflink filesystem the same fork is near-instant; `tidepack doctor` says which filesystems your machine has.
- Restore to an empty folder is slower than `cp -r` on nextjs (1,273 ms vs 326 ms): every file is re-assembled from verified chunks with modes restored, not streamed. It is the price of the checked-on-read promise.
- Rescanning 100,000 unchanged files takes 1.11 s for a no-change snap. It is inside the 1.5 s budget, but with little headroom on a machine this size. Process startup and store opening are part of that second.

What the security does *not* cost, measured: keyed object ids are indistinguishable from plain BLAKE3 (2,479 vs 2,482 ns/op at 6.5 KiB), sealing plus Padmé padding adds 3.3% on incompressible data against a 12% bound, and the keyed chunker holds 77 MB/s per core against its 70 MB/s budget. On a real disk the packs engine also beats all-in-SQLite at its own game: 3.4× faster writes, 2.3× faster random reads and far less disk on this compressible workload. The §8.5 decision survives contact with an NVMe drive and real fsyncs.

_(The bullets above the paragraphs are regenerated from the tables on each run by `bench/report.py`; the paragraphs are maintained by hand in this committed file.)_
