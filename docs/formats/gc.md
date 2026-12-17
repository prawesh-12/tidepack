# Garbage collection and retention

`tidepack gc` deletes what nothing needs, without ever deleting what something needs (promise 5). It forgets old snapshots by a retention policy, marks packs no remaining snapshot uses, waits out a grace period, re-checks liveness, and only then deletes. A push or hook snapshot running at the same moment can never end up pointing at deleted data. The decision behind the grace period, the fresh re-check and the upload leases is [ADR 0015](../adr/0015-gc-grace-leases-fresh-mark.md).

## Who runs gc where

| Store | Who runs it | Why |
|---|---|---|
| Local store | `tidepack gc` on this machine | has the key, can read trees |
| SSH / file remote | `tidepack gc --remote <name>` from any machine with the key | `serve` never holds a key (see [wire protocol](wire-protocol.md)), so the client marks; the remote supplies the clock and enforces the grace period and upload leases itself |
| S3 remote | `tidepack gc --remote <name>` from any machine with the key | there is no server; the client does the work, using S3's timestamps as the clock |

The key holder opens the remote pack footers and locates the snapshots that retention considers. For a head missing locally, the planner reads and verifies remote snapshot and tree metadata in memory. It follows first parents while their closures are available and keeps packs containing unknown snapshots. Both dry-run and real cleanup leave local refs, history and the remote index untouched.

## Retention: forgetting snapshots

For each ref, walk its history (the `log_parent` chain) and **keep**:

- the head of every ref, including side refs and `fork/*`
- the newest `keep_last` snapshots (default 50)
- the newest snapshot in each of the last `keep_hourly` hours (default 48)
- the newest snapshot in each of the last `keep_daily` days (default 30)
- every snapshot named in `remote_refs` (what remotes are known to hold)

The defaults live in `.tidepack.toml`:

```toml
[retention]
keep_last = 50
keep_hourly = 48
keep_daily = 30
```

Forgetting deletes the `snapshots` row and rewires each kept child's `log_parent` to its nearest kept ancestor, so `@-1` walks straight over the gaps. Snapshot objects stay in their packs until a sweep removes them. Side refs are deleted only by `tidepack refs delete <name>`, never by gc. `--dry-run` prints what would be forgotten and changes nothing.

## Marking and candidates

- **Live set** = everything reachable from every remaining snapshot row: the snapshot object, its root tree, its sessions tree, all sub-trees and all chunks. The live set is a `HashSet<ObjectId>` in memory (about 64 bytes per object: fine up to several million objects; past roughly ten million objects, switch to a temporary table).
- For each pack, compare live entry bytes with total entry bytes:
  - **0% live.** Candidate. A `gc_candidates (pack_id, marked_ms)` row is inserted with the current time if none is there yet.
  - **Some live, and (live under half the pack's bytes or the pack under 4 MiB).** Repack (below).
  - Otherwise, leave it.
- A candidate whose objects became live again (a new snapshot used them) loses its `gc_candidates` row. The pack is live again.

Local gc runs the mark, repacks, then marks again before sweeping, so the sweep always decides from a fresh view taken in the same run.

## Sweeping

A candidate pack is deleted only if **all** of these hold, checked at sweep time:

1. `now - marked_ms ≥ grace` (default 24 h; `--grace` accepts values like `24h`, `7d`, `90m`, `1h30m` and refuses anything under 1 h outside tests).
2. **A fresh mark still finds none of its objects live.**
3. **No upload lease is active.** Any active upload lease blocks the sweep: a push in flight may already have seen a candidate pack as present and skipped uploading its objects, whether it started before or after the mark. The check runs under the store lock, so lease creation and the sweep cannot interleave; once the push ends it either committed, which makes its objects live in check 2, or died. SSH and file remotes enforce the same rule themselves under their store lock. On S3 layout 2, the conditional control-record write validates leases and refs together when it records a tombstone or retires a pack. See [ADR 0021](../adr/0021-coordinated-remote-cleanup.md).

For remote cleanup the storage backend enforces `max(requested grace_ms,
3_600_000)` using its own clock for marks and sweeps. The same floor applies
to both S3 tombstone passes and to all marked packs during teardown. The
local CLI test setting cannot shorten a remote pack's grace. An empty
repository has no pack grace to wait for. The checks on leases, refs,
inventory and repository ownership still apply.

A background heartbeat renews a push's upload lease. Immediately before
publishing a ref, the push checks that its last acknowledged acquire or renewal
request started within half the lease TTL. A delayed reply cannot restart the
clock. Upgraded file and SSH servers and layout 2 S3 check the session's leases at publication. Older servers and layout 1 lack coordinated retirement.
The push also verifies its required packs and retries a bounded number of times
when it needs to repair an upload.

**Delete order (local).** In one writer transaction per batch of at most 1,000 `objects` rows: delete the pack's `objects` rows, then its `packs` row, then its `gc_candidates` row; COMMIT; **then** unlink the pack file. A crash between commit and unlink leaves an orphan file, which the next run removes. Never the reverse order. The removal transaction also empties the stat cache (a cached chunk list could name a deleted chunk; the next snap re-reads files once).

### Remote sweeps take two runs

A remote sweep needs care a local sweep doesn't: between the client's live computation and the sweep, a push can land that references a pack the client just found dead. So remote gc only sweeps packs an **earlier** run marked:

1. The client reads existing marks (`gc_marks`), computes liveness, then marks this run's candidates (`gc_mark`).
2. Only candidates that already had a mark before this run are swept, and only if no remote ref head moved while liveness was being computed. If a ref changed, the sweep keeps the candidates with reason `refs changed`. The next run recomputes reachability.
3. Packs marked by this very run wait for the next one.

File and SSH sweeps compare the exact ref versions used for the live walk
under the store lock before deleting any candidate. Lease acquisition and ref
publication take that lock too. A changed ref or active writer keeps the pack.
See the [wire contract](wire-protocol.md#coordinated-cleanup) for mixed peers.

Whole-repository deletion checks all observed refs and packs, all marks and
grace periods, and active upload leases together. It detaches the repository
before unlinking its contents. A retry can reap a detached directory. The
storage server recognizes only repository-owned contents. It refuses teardown
when the directory contains other files. An empty repository still requires
writer exclusion. A successful retry after losing the final acknowledgement
can find the repository already absent. In that case hello reports
`exists: false` and the CLI reports that the remote has no copy. A blocked
teardown may report one blocking reason and `repository retained` for the
remaining packs.

## Repacking (local only)

Copy the live entries' **stored bytes** (no decrypt, no recompress) into new packs through `WriteTxn::relocate`: at commit it runs `UPDATE objects SET pack_id = ?new, pack_offset = ?off WHERE id = ?id AND pack_id = ?old`. Small packs merge together. Work happens in rounds of at most 256 MiB of live data, releasing the store lock between rounds, so a hook snapshot never waits long. After a repack round commits, the old pack is 0% live and becomes a candidate for the next sweep. `--no-repack` skips this. Repacking on SSH and S3 remotes is left for later; remote gc deletes only fully dead packs.

## Orphans and leftovers

- **Local and SSH stores, while holding the store lock:** any pack file under `packs/` with no `packs` row is an orphan (no writer can be mid-commit while the lock is held). Delete it. Empty `tmp/`.
- **S3 layout 2:** a collector drains the durable retirement queue, including when its fresh walk finds no candidates. Only registered storage locations can be reclaimed. See the [S3 layout](s3-layout.md).
- **Stat cache:** cleared whenever any pack is deleted (above).

## SQLite housekeeping

`PRAGMA wal_checkpoint(TRUNCATE)`, then `PRAGMA incremental_vacuum` with every returned row consumed (the pragma returns one row per page freed; stopping after the first row would vacuum a single page), then `wal_checkpoint(TRUNCATE)` again so the vacuum lands in the main file. `tidepack gc` prints `meta.db` size before and after.

## Locking and timing

- Retention and marking run with read connections, no store lock.
- Sweeping, repacking rounds, orphan cleanup and vacuuming take the store lock per batch, never for the whole run.
- Deletes go through the writer in batches of at most 1,000 object rows.

One clock decides time-based things per store: the store's own machine clock locally and on SSH/file remotes, S3's timestamps on bucket remotes. A client never compares its clock with a remote's.

## gc on S3

Version 2 of the bucket layout stores marks, tombstones, leases and sealed refs
in one control record. GC uses S3 time and retries conditional writes after
a competing update. The first eligible sweep sets the tombstone. From then on
`has_packs` reports the pack absent for pushes, while its bytes remain readable.
A later fresh sweep past the tombstone grace retires that physical location.
A push that replaces a tombstoned pack publishes a new physical location.
Teardown fences the entire incarnation before reclaiming its registered data.

A version 1 bucket admits writers that bypass this coordination. Inspection
and ordinary sync work there. A destructive collector reports that it needs a
fresh coordinated prefix. See the [remotes guide](../guides/remotes.md#advanced-move-a-layout-1-bucket-remote).

## gc on SSH and file remotes

The [wire protocol](wire-protocol.md#coordinated-cleanup) defines checked
sweep, atomic teardown, and legacy requests. Pack deletion records a pending
unlink in the same SQLite transaction that removes the index row. A writable
open recovers interrupted unlinks under the store lock and checks whether the
pack was uploaded again. Teardown reserves the sibling name
`.retired-<repoid>` for recovery. A sibling `.retired-<repoid>.receipt` identifies the detached
directory by device and inode during recovery. Session directory locks keep a live SQLite
handle from crossing the retirement of its repository.

## Pulling after a gc

Remote retention can forget snapshots another machine still references, and a sweep can remove the packs between an ancestor snapshot object and its trees. Pull fetches each snapshot's closure head-first and keeps a snapshot only when its whole closure verifies: an ancestor whose trees or chunks are gone truncates the chain there instead of failing the pull, because the head and everything kept above it are complete. The head itself incomplete is still an error. A forgotten snapshot that another machine pushes again comes back.

## The command

```text
tidepack gc [--remote NAME | --all-remotes] [--dry-run] [--grace DURATION] [--no-repack] [--delete-repo ID]
```

Local gc prints: snapshots forgotten, packs deleted (and bytes freed), packs repacked, packs waiting for the grace period with the time the next gc could free them, and `meta.db` size before and after. `--json` carries the same as one object (`forgotten`, `packs_deleted`, `packs_repacked`, `bytes_freed`, `waiting`, `dry_run`, `meta_db_before`, `meta_db_after`).

## Remote gc doesn't get forgotten

A remote holds no key, so it can't clean itself. Nothing is lost if gc never runs, but the remote keeps growing.

- After a successful `gc --remote R`, `remote_gc_ms:<R>` in the local `meta` table holds the time (see [meta.db](meta-db.md)). Dry runs don't record it.
- `tidepack gc --all-remotes` runs remote gc on every remote in `.tidepack.toml`, one after another. A remote it can't reach is skipped with a warning naming it; after the others finish, the command exits 1.
- `tidepack doctor` warns about any remote that holds packs and has had no gc in the last 30 days (or never), and prints the `tidepack gc --remote <name>` command to run.

On an SSH storage box, run gc from a machine holding a key for the repository against the remote's URL. The box itself never needs one. See the [remotes guide](../guides/remotes.md).

## `tidepack rekey`

Removing a key file doesn't revoke anyone who already knew the master key. `rekey` does:

1. Make a new repository: new `repo_id`, new master key, key files for the recipients the user keeps (listed and confirmed first; this machine's own key is always kept).
2. Forget by retention, then for every kept snapshot, oldest first: read its trees and chunks with the old keys, re-chunk big files with the new chunk keys, and write everything with the new keys (no workspace files touched). Refs, owners and fences are recreated in the new repository.
3. Push the verified repository to each remote before switching the checkout. For S3 use a disjoint sibling prefix, or `--destination NAME=s3://bucket/prefix` to select an empty accessible location. An old bucket-root repository needs a different bucket. If a destination cannot be accessed, the checkout retains its old binding.
4. Switch the checkout's repository ID, recipient list and migrated URLs in one durable config edit. Rewritten snapshots carry the new binding. The old store stays available until cleanup. The printed cleanup command names the exact old S3 URL. Layout 2 S3 and upgraded file/SSH storage support coordinated retirement after grace. Layout 1 S3 refuses destructive cleanup. Keep the historical prefix or have its bucket administrator retire repository-owned objects independently after quiescing old clients and verifying the new backup.

What it can't do: anyone who copied the old data before the rekey keeps it. `rekey` protects what is written after it.

## Names for kept packs

Remote sweep reasons, as printed by `tidepack gc --remote` and carried in `--json` `kept` rows (`pack`, `reason`): `grace` (marked too recently, or marked by this run), `lease` (an upload lease is active), `tombstoned` (S3 only: tombstone written; a later sweep deletes), `refs changed`, `not marked`, `not found`.
