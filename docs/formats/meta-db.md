# `meta.db`

`meta.db` is the SQLite file holding every fact *about* the bytes in packs: where each object is, the snapshots, the refs, the stat cache, the checkouts and gc bookkeeping. The bytes themselves live only in [packs](pack.md); the object index can be rebuilt from the packs alone.

Status: **implemented**. The schema, pragmas and folder layout on this page are part of the format.

## Store folder

```text
$TIDEPACK_HOME/<repo-id>/
├── meta.db, meta.db-wal, meta.db-shm
├── store.lock          exclusive lock held by the one writing process
├── keys/<key-id>.age   age-wrapped master key, one file per recipient
├── packs/<ab>/<id>.pack
└── tmp/                unsealed packs; safe to empty while holding store.lock
```

- Every folder is created `0700` and every file `0600`, whatever the umask. Opening a store whose folder is group- or world-writable fails: another local user could plant packs or swap `meta.db`.
- `init` builds a new store in `$TIDEPACK_HOME/.init-<repo-id>.tmp/` and renames it into place last, so a failed `init` never leaves a half-made store.
- **Two halves of one store.** The *storage half* (`packs`, `refs`, `leases`, `gc_candidates` and the sealed config in `meta`) is all a remote holds. The *index half* (`objects`, `snapshots`, `checkouts`, `stat_cache`, `remote_*`) is built only by a process holding the keys.

## Connection settings

Applied on every open, in this order:

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = FULL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 30000;
PRAGMA cache_size = -65536;
PRAGMA mmap_size = 268435456;
PRAGMA temp_store = MEMORY;
```

`synchronous = FULL` makes every commit fsync the WAL; with `NORMAL`, a power cut could lose the last commits. Only when creating a new `meta.db`, before any table exists: `PRAGMA auto_vacuum = INCREMENTAL;` (SQLite ignores it once tables exist).

Every write transaction is `BEGIN IMMEDIATE`, so a second writer waits on `busy_timeout` instead of failing on a lock upgrade.

## Schema version 1

```sql
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value BLOB NOT NULL
) WITHOUT ROWID;

CREATE TABLE packs (
  pack_id     BLOB PRIMARY KEY,
  is_tree     INTEGER NOT NULL,
  size        INTEGER NOT NULL,
  created_at  INTEGER NOT NULL,
  state       INTEGER NOT NULL DEFAULT 0,
  indexed     INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;

CREATE TABLE objects (
  id          BLOB PRIMARY KEY,
  pack_id     BLOB NOT NULL REFERENCES packs(pack_id),
  kind        INTEGER NOT NULL,
  pack_offset INTEGER NOT NULL,
  stored_len  INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX objects_by_pack ON objects(pack_id, pack_offset);

CREATE TABLE snapshots (
  id            BLOB PRIMARY KEY,
  root          BLOB NOT NULL,
  first_parent  BLOB,
  log_parent    BLOB,
  created_at_ms INTEGER NOT NULL,
  machine_name  TEXT NOT NULL,
  message       TEXT NOT NULL,
  method        INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX snapshots_by_time ON snapshots(created_at_ms);

CREATE TABLE refs (
  hidden           BLOB PRIMARY KEY,
  version          INTEGER NOT NULL,
  owner            TEXT,
  fence            INTEGER NOT NULL DEFAULT 0,
  lease_expires_ms INTEGER,
  sealed           BLOB NOT NULL
) WITHOUT ROWID;

CREATE TABLE checkouts (
  path       BLOB PRIMARY KEY,
  ref_name   TEXT NOT NULL,
  created_at INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE stat_cache (
  checkout     BLOB NOT NULL,
  path         BLOB NOT NULL,
  size         INTEGER NOT NULL,
  mtime_ns     INTEGER NOT NULL,
  ctime_ns     INTEGER NOT NULL,
  ino          INTEGER NOT NULL,
  dev          INTEGER NOT NULL,
  perm         INTEGER NOT NULL,
  chunks       BLOB NOT NULL,
  cached_at_ns INTEGER NOT NULL,
  PRIMARY KEY (checkout, path)
) WITHOUT ROWID;

CREATE TABLE remote_refs (
  remote   TEXT NOT NULL,
  ref_name TEXT NOT NULL,
  snapshot BLOB NOT NULL,
  version  INTEGER NOT NULL,
  fence    INTEGER NOT NULL,
  PRIMARY KEY (remote, ref_name)
) WITHOUT ROWID;

CREATE TABLE remote_packs (
  remote  TEXT NOT NULL,
  pack_id BLOB NOT NULL,
  size    INTEGER NOT NULL,
  is_tree INTEGER NOT NULL,
  PRIMARY KEY (remote, pack_id)
) WITHOUT ROWID;

CREATE TABLE remote_index (
  remote      TEXT NOT NULL,
  id          BLOB NOT NULL,
  pack_id     BLOB NOT NULL,
  kind        INTEGER NOT NULL,
  pack_offset INTEGER NOT NULL,
  stored_len  INTEGER NOT NULL,
  PRIMARY KEY (remote, id)
) WITHOUT ROWID;

CREATE TABLE leases (
  lease_id   TEXT PRIMARY KEY,
  holder     TEXT NOT NULL,
  created_ms INTEGER NOT NULL,
  expires_ms INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE gc_candidates (
  pack_id   BLOB PRIMARY KEY,
  marked_ms INTEGER NOT NULL
) WITHOUT ROWID;
```

Notes:
- Ids, pack ids and paths are BLOBs. Paths are raw bytes and may be invalid UTF-8.
- `pack_offset`, not `offset`: `OFFSET` is an SQL keyword.
- `stored_len` is the padded on-disk length; compression and raw length live inside each sealed object.
- `refs.hidden` is `BLAKE3-keyed(name_key, ref name)`; the real name and the snapshot are only inside `sealed`, a ref record (record type 1, see [encryption](encryption.md)) whose associated data binds it to its hidden name. A reader rejects a record whose name, version, fence or owner disagree with its row.
- `stat_cache.chunks` is the chunk ids concatenated, 32 bytes each; `cached_at_ns` is when the scan that wrote the row *started*.
- `snapshots.log_parent` equals `first_parent` until gc forgets snapshots; history walks follow it.
- `packs.indexed` is 1 for packs this store wrote, 0 for packs received while serving as a remote. Opening the store with the key indexes the latter first ([index catch-up](wire-protocol.md#index-catch-up)).
- `refs.owner`, `refs.fence` and `refs.lease_expires_ms` are the ownership numbers ([ownership](wire-protocol.md#ownership)). `owner` and `fence` are also inside the sealed record. `lease_expires_ms` is set by the clock of the machine that writes the row; only `serve` decides by it.
- `remote_refs.fence` is the fence this machine **holds** for that ref on that remote (set when it claims the ref, 0 if it never did), not the ref's own fence.
- `remote_packs` and `remote_index` are this machine's index of each remote, built from footers only it can open; `remote_index` keeps one location per object. `remote_refs` records successful sync and claim state and never moves to a lower version ([sync protocol](wire-protocol.md)).

### `meta` rows

| Key | Value |
|---|---|
| `schema_version` | integer, `1` |
| `repo_id` | 16 bytes |
| `sealed_config` | record type 2 (see [encryption](encryption.md)): JSON `{"v":2,"workspace_name":…,"chunk":{"algorithm":"phte-v1","small_file_max":…,"min_len":…,"max_len":…,"lambda_log2":…,"window":…}}`, associated-data context `config`. The version must match the authenticated key file (1 for legacy IDs or 2 for typed IDs). |
| `created_at_ms` | integer, Unix milliseconds |
| `created_by_version` | text, for example `tidepack 0.1.0` |
| `observed_ref:<URL byte count>:<canonical URL>:<ref>` | JSON bytes containing the version, snapshot ID and fence from an authenticated listing. This records no ownership or successful transfer. |
| `remote_gc_ms:<remote>` | integer, time of the last successful gc of that remote |
| `active_side_ref:<ref>` | text, the side ref this machine's snapshots of `<ref>` go to while another machine owns it ([ownership](wire-protocol.md#ownership)); removed when this machine claims `<ref>` |

The chunk parameters are read back from the store on every open, so a newer Tidepack with other defaults never moves cut points in an existing repository.

## Migrations

`meta.schema_version` holds the version. Opening runs every migration above the stored version in one `BEGIN IMMEDIATE` transaction. A store with a **newer** version than the binary knows is opened read-only (writes fail with "made by a newer Tidepack; upgrade to write") and is never migrated or downgraded.

## The store lock

Any process that writes (snapshots, restore's safety snapshot, gc, `serve` while receiving) holds an exclusive advisory lock on `store.lock`, and writes its pid into the file. A second writer retries every 100 ms for up to 30 s, then fails naming the holder's pid. Readers don't take the lock; WAL lets them read while a writer works.

The lock exists on top of SQLite's own locking because the writer creates pack files before its SQLite transaction: with one writer per store, gc can tell a crashed writer's orphan pack from a live writer's freshly sealed one.

A storage-side sweep records `gc_unlink:<pack-id>` in `meta` while the pack index is removed and the pack file still needs to be unlinked. A writable server can finish that work after a crash.

Public remote listings separately record authenticated version, fence and snapshot under `observed_ref:<URL byte length>:<canonical URL>:<ref>` in `meta`, with the observation time when recorded. Single-ref inspection (`ready`, `--prepare`, operation refresh) records the same observation monotonically, one ref at a time, without the listing's completeness rule and without touching `remote_refs`: an inspection never advances the secret-scan baseline or a held fence, never creates an identity or machine record, and never migrates or catch-up-indexes anything — its one permitted write goes through a checked writer on the existing compatible schema that re-verifies repository identity and prior evidence inside the transaction and refuses other schema versions outright. A repository that vanishes after any authenticated observation for its canonical endpoint (or an alias spelling) is a rollback everywhere a write could follow, checked before any repository creation, key upload or lease. Inspection during a GC preview reads these observations. Rebuild retains them, the remote-GC timestamps and authenticated active side refs. Rebuild assembles and syncs a complete replacement before moving the live index. Interrupted installation can resume from its ready file. An unreadable pack caused by an I/O or resource error stops rebuilding. A known corrupt pack stays quarantined, shows up in verify and survives GC for recovery.
