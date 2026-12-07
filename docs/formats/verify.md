# Verify, rebuild and crash points

What `tidepack verify` checks and reports, how `--rebuild-index` rebuilds `meta.db` from the packs, and the crash points the crash tests use. Scripts rely on the report's problem types and on the exit code.

## Modes

| Command | Checks | Reads |
|---|---|---|
| `tidepack verify` | Every pack opens (header, trailer and sealed footer). The `objects` rows match the pack footers both ways. Every row in `packs` has its file. Every ref's sealed record opens, belongs to its hidden name and carries the same version, fence and owner as its row. Every snapshot in `snapshots` decodes. Every tree reachable from a ref or snapshot decodes, and every id it references is in `objects`. | Footers and all trees |
| `tidepack verify --read-data` | All of the above, plus: each pack's BLAKE3 equals its file name, and every object decrypts, decompresses and hashes to its id. | Everything |
| `tidepack verify --rebuild-index` | Rebuilds `meta.db` from the packs (below), then the default checks. Combine with `--read-data` to re-read everything afterwards. | Footers, trees, snapshots |

An object listed in two packs counts once; the first location in the index wins.

## Report

The human report starts with counts: `checked <n> packs, <n> objects, <n> snapshots, <n> trees, <n> refs`. Each problem is then one line: its type, then what and where. `--json` prints one object:

```json
{
  "packs": 3, "objects": 120, "snapshots": 5, "trees": 40, "refs": 2,
  "ok": false,
  "problems": [
    { "type": "corrupt_object", "informational": false,
      "pack": "9f2c…", "id": "41ab…", "reason": "content does not match its id" }
  ],
  "rebuild": { … }
}
```

| `type` | Fields | Means | Fails `verify` |
|---|---|---|---|
| `corrupt_pack` | `pack`, `reason` | The pack doesn't open, or (with `--read-data`) its bytes don't hash to its name | yes |
| `corrupt_object` | `pack` (or `null`), `id`, `reason` | An object doesn't decrypt, decompress or match its id | yes |
| `missing_object` | `id`, `needed_by` (snapshot ids) | A tree references an object the index doesn't have | yes |
| `index_mismatch` | `pack`, `detail` | `meta.db` and a pack's footer disagree, or an indexed pack file is missing | yes |
| `tampered_ref` | `hidden` (hex), `reason` | A ref's sealed record doesn't open, names another ref, or its numbers differ from its row (a rollback) | yes |
| `orphan_pack` | `pack` | A sealed pack the index doesn't list: a write was interrupted before its commit. Harmless; `gc` removes it | no |
| `stale_tmp` | `path` | A file left in the store's `tmp/` by an interrupted write | no |

`rebuild` is present only with `--rebuild-index`. Its fields are `backup` (path or `null`), `packs`, `objects`, `snapshots`, `skipped_packs` (`[{pack, reason}]`), `dropped_refs`, `config_defaulted`, and `refs`. `refs` is either `{"source": "copied", "count": n}` or `{"source": "heads", "main": id, "recovered": [{"name", "snapshot"}]}`.

**Exit code.** 0 means there are no problems, or only informational ones. 4 means otherwise. See [exit codes](cli-exit-codes.md).

## Rebuilding the index

The index is a cache; the packs are the truth ([ADR 0002](../adr/0002-packs-for-bytes-sqlite-for-metadata.md)).

1. Take `store.lock`. The key files must open with this machine's identity, because pack footers are sealed.
2. Rename `meta.db`, `meta.db-wal` and `meta.db-shm` to `meta.db.bak-<unix ms>` (and `-wal`, `-shm`), then fsync the folder. The old database is never deleted. The WAL moves with it, so SQLite can never replay it into the new file.
3. Create a new `meta.db` ([schema](meta-db.md)). Copy the `meta` rows from the old database if it opens read-only, belongs to this repository and its sealed config opens. Otherwise seal a config with default chunk parameters and say so (only dedupe against older snapshots is affected).
4. For each `packs/**/*.pack`, in name order: skip it, and report why, if its bytes don't hash to its name or it doesn't open. Otherwise insert its `packs` row and `INSERT OR IGNORE` an `objects` row for each footer entry.
5. Read every snapshot object through its pack (decrypted and checked against its id) and insert its `snapshots` row. `log_parent` is the first parent only if that snapshot is present, otherwise `NULL`.
6. Refs:
   - If the old database opened, copy its `refs`, `checkouts` and `remote_refs` rows. Ref rows whose sealed record doesn't open, or no longer matches its row, are dropped and counted.
   - If no ref survives that, use the **heads rule**: the heads are the snapshots no other snapshot names as its first parent. The newest head (by creation time, then id) becomes `main`; every other head becomes `recovered/<first 12 hex of its id>`. Each gets a sealed record with version 1 and fence 0.
7. The stat cache stays empty: the next `snap` reads every file once.
8. Commit, then empty the store's `tmp/`.

## Crash points

Built only with the cargo feature `failpoints`, which release builds never enable. With it, the process aborts (`abort()`: no destructors run, as with `kill -9`) when the environment variable `TIDEPACK_FAILPOINT` is a point's name, or on that point's N-th hit when it is `name:N`.

| Name | Where |
|---|---|
| `pack.after_append` | an object was appended to an open pack |
| `pack.after_fsync_before_rename` | the pack is synced, still in `tmp/` |
| `pack.after_rename_before_dirsync` | the pack is renamed into place, its folder not yet synced |
| `commit.after_seal_before_begin` | all packs durable, no transaction yet |
| `commit.after_inserts_before_commit` | rows inserted, `COMMIT` not run |
| `commit.after_commit_before_reply` | committed, the caller not yet told |
| `restore.after_some_files` | half of a restore's files written |

A crash at any point before `COMMIT` leaves the previous state; at `commit.after_commit_before_reply` the new snapshot exists. Either way `verify` passes, with any orphan packs reported as informational.
