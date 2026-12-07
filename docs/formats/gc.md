# Garbage collection and retention

`tidepack gc` deletes what nothing needs, without ever deleting what something needs (promise 5). It forgets old snapshots by a retention policy, marks packs no remaining snapshot uses, waits out a grace period, re-checks liveness, and only then deletes. A push or hook snapshot running at the same moment can never end up pointing at deleted data. The decision behind the grace period, the fresh re-check and the upload leases is [ADR 0015](../adr/0015-gc-grace-leases-fresh-mark.md).

## Who runs gc where

| Store | Who runs it | Why |
|---|---|---|
| Local store | `tidepack gc` on this machine | has the key, can read trees |
| SSH / file remote | `tidepack gc --remote <name>` from any machine with the key | `serve` never holds a key (see [wire protocol](wire-protocol.md)), so the client marks; the remote supplies the clock and enforces the grace period and upload leases itself |
| S3 remote | `tidepack gc --remote <name>` from any machine with the key | there is no server; the client does the work, using S3's timestamps as the clock |

A remote has no `snapshots` table. For a remote, the client lists the snapshots the remote holds by opening the snapshot objects in its pack footers, applies the same retention rules to those rows, and marks from the kept snapshots plus every remote ref head. If this machine lacks a remote ref's head snapshot, gc pulls that ref first so the live walk can read its trees. Packs holding snapshot objects this machine still lacks (ancestors an earlier gc already made unfetchable) are treated as live, conservatively.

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
3. **No upload lease is active.** Any active upload lease blocks the sweep: a push in flight may already have seen a candidate pack as present and skipped uploading its objects, whether it started before or after the mark. The check runs under the store lock, so lease creation and the sweep cannot interleave; once the push ends it either committed, which makes its objects live in check 2, or died. SSH and file remotes enforce the same rule themselves under their store lock. On S3 there is no lock, so the sweep deletes in two passes behind a tombstone instead ([ADR 0020](../adr/0020-s3-two-pass-gc-tombstones.md)).

Pushes hold up their side of this contract: a background heartbeat renews the upload lease independently of upload progress, a push whose renewal has failed for over half the lease TTL aborts uncommitted, and before moving a ref a push re-lists the remote's packs and re-uploads anything that vanished underneath it (bounded re-plans, then an error — never a commit a dangling reference).

**Delete order (local).** In one writer transaction per batch of at most 1,000 `objects` rows: delete the pack's `objects` rows, then its `packs` row, then its `gc_candidates` row; COMMIT; **then** unlink the pack file. A crash between commit and unlink leaves an orphan file, which the next run removes. Never the reverse order. If any pack was deleted, the stat cache is emptied (a cached chunk list could name a deleted chunk; the next snap re-reads files once).

### Remote sweeps take two runs

A remote sweep needs care a local sweep doesn't: between the client's live computation and the sweep, a push can land that references a pack the client just found dead. So remote gc only sweeps packs an **earlier** run marked:

1. The client reads existing marks (`gc_marks`), computes liveness, then marks this run's candidates (`gc_mark`).
2. Only candidates that already had a mark before this run are swept (`gc_sweep`), and only if no remote ref head moved while liveness was being computed. If a head moved, the sweep is skipped and reported as kept for `grace`; the next run re-decides.
3. Packs marked by this very run wait for the next one.

A push in flight during the run either holds an active upload lease (the remote keeps everything) or committed before the live computation (its objects are live in it). The grace check still applies on top of both.

On S3 the sweep is two-pass within these runs ([ADR 0020](../adr/0020-s3-two-pass-gc-tombstones.md)): a pack that passes every check is tombstoned (`gc/tombstones/<pack>.json`, create-only) instead of deleted, `has_packs` reports tombstoned packs absent so a push that counted on one uploads its objects again, and a later sweep deletes the pack and tombstone once the tombstone has stood out the grace period. An S3 gc therefore frees space on its third run, not its second.

## Repacking (local only)

Copy the live entries' **stored bytes** (no decrypt, no recompress) into new packs through `WriteTxn::relocate`: at commit it runs `UPDATE objects SET pack_id = ?new, pack_offset = ?off WHERE id = ?id AND pack_id = ?old`. Small packs merge together. Work happens in rounds of at most 256 MiB of live data, releasing the store lock between rounds, so a hook snapshot never waits long. After a repack round commits, the old pack is 0% live and becomes a candidate for the next sweep. `--no-repack` skips this. Repacking on SSH and S3 remotes is left for later; remote gc deletes only fully dead packs.

## Orphans and leftovers

- **Local and SSH stores, while holding the store lock:** any pack file under `packs/` with no `packs` row is an orphan (no writer can be mid-commit while the lock is held). Delete it. Empty `tmp/`.
- **S3:** a pack with no `.idx`, or not in any downloaded index, reads as absent already; the pack object is removed by the sweep that deletes its `.idx` first, then the pack (an object without `.idx` already counts as absent. See [S3 bucket layout](s3-layout.md)).
- **Stat cache:** cleared whenever any pack is deleted (above).

## SQLite housekeeping

`PRAGMA wal_checkpoint(TRUNCATE)`, then `PRAGMA incremental_vacuum` with every returned row consumed (the pragma returns one row per page freed; stopping after the first row would vacuum a single page), then `wal_checkpoint(TRUNCATE)` again so the vacuum lands in the main file. `tidepack gc` prints `meta.db` size before and after.

## Locking and timing

- Retention and marking run with read connections, no store lock.
- Sweeping, repacking rounds, orphan cleanup and vacuuming take the store lock per batch, never for the whole run.
- Deletes go through the writer in batches of at most 1,000 object rows.

One clock decides time-based things per store: the store's own machine clock locally and on SSH/file remotes, S3's timestamps on bucket remotes. A client never compares its clock with a remote's.

## gc on S3

- Mark time is S3's clock: `gc_mark` writes one `gc/marks/<random run id>.json` object per call, holding a JSON list of candidate pack ids; its `last_modified` is `marked_ms` for those packs. Only packs whose `.idx` exists are marked. A pack's mark is the earliest `last_modified` across every marks object naming it. Marks objects are kept; the earliest mark wins.
- `gc_marks` reads those objects back without marking anything.
- Leases: list `leases/`; a lease is active when `last_modified + ttl_ms` is after "now", where now is the `last_modified` of a probe object this run just wrote. If the probe fails, every lease reads as active and every grace period as unpassed (the safe direction). Expired lease objects (left by crashed pushes) are deleted opportunistically during this listing.
- Sweep tombstones first (`gc/tombstones/<pack>.json`, create-only), and deletes only on a later sweep once the tombstone has stood out the grace period: `.idx` first, then the pack object, then the tombstone. A tombstoned pack counts as absent in `has_packs` from the moment its tombstone lands.
- v1 deletes fully dead packs only; repacking on S3 is left for later.

## gc on SSH and file remotes

Four extra wire messages (see [wire protocol](wire-protocol.md#messages)). `gc_marks` is a read and works on a `--read-only` remote; `gc_mark`, `gc_sweep` and `gc_delete_repo` are refused there:

| Request | Fields | Remote does |
|---|---|---|
| `gc_marks` | `pack_ids` | replies with the marks recorded so far, `[pack_id, marked_ms]` rows; marks nothing |
| `gc_mark` | `pack_ids` | records `marked_ms = now` (its own clock) for each pack not already marked; replies with all the marks |
| `gc_sweep` | `pack_ids`, `grace_ms` | deletes a pack only if it was marked at least `grace_ms` ago **and** no upload lease is active; replies with what it deleted and what it kept, with a reason each: `grace`, `lease`, `not marked`, `not found` |
| `gc_delete_repo` | none | deletes the whole repository this session said hello to; used after a sweep emptied it |

The client runs retention and marking with its key, reads marks, marks, and sweeps only packs an earlier run marked (above). The remote enforces grace and leases itself, so a buggy or malicious client with write access can't skip them. A stolen key with write access can still delete after the grace period; versioned buckets or backups of the storage box are the defence (see [S3 hardening](s3-layout.md#hardening-the-bucket)).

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
3. Switch the checkout to the new repository in one config edit. The old store stays in place until it is deleted after the grace period.
4. For each remote: push the new repository, then print the exact command to delete the old one, `tidepack gc --remote R --delete-repo <old id>`, which respects the same grace period and leases.

What it can't do: anyone who copied the old data before the rekey keeps it. `rekey` protects what is written after it.

## Names for kept packs

Remote sweep reasons, as printed by `tidepack gc --remote` and carried in `--json` `kept` rows (`pack`, `reason`): `grace` (marked too recently, or marked by this run), `lease` (an upload lease is active), `tombstoned` (S3 only: tombstone written; a later sweep deletes), `not marked`, `not found`.
