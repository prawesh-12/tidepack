//! `meta.db`: every fact about the bytes in packs. Schema and pragmas are
//! pinned in `docs/formats/meta-db.md`.

use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params, params_from_iter};
use tidepack_core::{CaptureMethod, ObjectId, ObjectKind, RefName};

use crate::crypto::RepoCrypto;
use crate::dirs::FILE_MODE;
use crate::error::{Result, StoreError};
use crate::keys::RepoId;
use crate::pack::PackId;
use crate::refs::{RefState, hidden_ref_name, open_ref_record};

/// The schema version this binary writes.
pub const SCHEMA_VERSION: i64 = 1;

/// `migrations[i]` takes a database from version `i` to `i + 1`.
const MIGRATIONS: &[&str] = &[SCHEMA_V1];

const SCHEMA_V1: &str = "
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
";

/// `lookup_many` asks SQLite for at most this many ids per statement.
const LOOKUP_BATCH: usize = 500;

/// Applied on every open, in this order.
const CONNECTION_PRAGMAS: &[(&str, &str)] = &[
    ("journal_mode", "WAL"),
    ("synchronous", "FULL"),
    ("foreign_keys", "ON"),
    ("busy_timeout", "30000"),
    ("cache_size", "-65536"),
    ("mmap_size", "268435456"),
    ("temp_store", "MEMORY"),
];

/// The plaintext rows of the `meta` table, loaded once per open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoMeta {
    pub schema_version: i64,
    pub repo_id: RepoId,
    pub sealed_config: Vec<u8>,
    pub created_at_ms: u64,
    pub created_by_version: String,
}

/// What `MetaDb::create` writes into `meta`.
#[derive(Debug, Clone)]
pub struct DbInit {
    pub repo_id: RepoId,
    pub sealed_config: Vec<u8>,
    pub created_at_ms: u64,
    pub created_by_version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectLocation {
    pub pack_id: PackId,
    pub kind: ObjectKind,
    pub pack_offset: u64,
    pub stored_len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRow {
    pub id: ObjectId,
    pub root: ObjectId,
    pub first_parent: Option<ObjectId>,
    pub log_parent: Option<ObjectId>,
    pub created_at_ms: u64,
    pub machine_name: String,
    pub message: String,
    pub method: CaptureMethod,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutRow {
    pub path: Vec<u8>,
    pub ref_name: RefName,
    pub created_at: u64,
}

/// One upload lease row: when it was taken and when it runs out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRow {
    pub id: String,
    pub created_ms: u64,
    pub expires_ms: u64,
}

/// One file's stat-cache row: the stat result a file's chunks were computed from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatRow {
    pub checkout: Vec<u8>,
    pub path: Vec<u8>,
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub ino: u64,
    pub dev: u64,
    pub perm: u32,
    pub chunks: Vec<ObjectId>,
    pub cached_at_ns: i64,
}

/// One connection to `meta.db`. Not `Sync`: each thread opens its own.
#[derive(Debug)]
pub struct MetaDb {
    conn: Connection,
    meta: RepoMeta,
    read_only: bool,
}

impl MetaDb {
    /// Create a new `meta.db` (mode `0600`) with the current schema.
    pub fn create(path: &Path, init: &DbInit) -> Result<Self> {
        // Create the file first so SQLite (and its -wal / -shm, which copy the
        // main file's mode) never get a umask-derived mode.
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(path)?;
        let mut conn = Connection::open(path)?;
        // Must precede the first CREATE TABLE, or SQLite ignores it.
        conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        apply_pragmas(&conn)?;
        migrate(&mut conn, 0)?;

        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut insert = tx.prepare("INSERT INTO meta(key, value) VALUES (?1, ?2)")?;
            insert.execute(params!["schema_version", SCHEMA_VERSION])?;
            insert.execute(params!["repo_id", init.repo_id.as_bytes().as_slice()])?;
            insert.execute(params!["sealed_config", init.sealed_config])?;
            insert.execute(params!["created_at_ms", init.created_at_ms as i64])?;
            insert.execute(params!["created_by_version", init.created_by_version])?;
        }
        tx.commit()?;
        Self::from_conn(conn, false)
    }

    /// Open an existing `meta.db`, migrating it forward if it is older. A
    /// database from a newer Tidepack is opened read-only and never migrated.
    pub fn open(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Err(StoreError::NoStore(path.display().to_string()));
        }
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        apply_pragmas(&conn)?;
        let version = schema_version(&conn)?;
        if version > SCHEMA_VERSION {
            tracing::warn!(
                found = version,
                "store made by a newer Tidepack; opening read-only"
            );
            drop(conn);
            let conn = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.pragma_update(None, "busy_timeout", "30000")?;
            return Self::from_conn(conn, true);
        }
        if version < SCHEMA_VERSION {
            migrate(&mut conn, version)?;
        }
        Self::from_conn(conn, false)
    }

    /// Open an existing `meta.db` strictly read-only: no journal
    /// mode changes, no migrations, no writes of any kind. For
    /// `serve --read-only`, whose reads must work on a read-only
    /// filesystem and never modify the store.
    pub fn open_readonly(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Err(StoreError::NoStore(path.display().to_string()));
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.pragma_update(None, "busy_timeout", "30000")?;
        let db = Self::from_conn(conn, true)?;
        // Inspection never migrates and never guesses at a newer
        // schema: anything but this build's version is refused.
        if db.meta.schema_version != SCHEMA_VERSION {
            return Err(StoreError::corrupt(
                None,
                None,
                format!(
                    "store schema version {} is not supported by this build",
                    db.meta.schema_version
                ),
            ));
        }
        Ok(db)
    }

    /// Open an existing database for one narrowly scoped write
    /// (inspection-time observation recording): writable, but never
    /// migrated — an incompatible schema is refused outright.
    pub(crate) fn open_existing(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Err(StoreError::NoStore(path.display().to_string()));
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        apply_pragmas(&conn)?;
        let version = schema_version(&conn)?;
        if version != SCHEMA_VERSION {
            return Err(StoreError::corrupt(
                None,
                None,
                format!("store schema version {version} is not supported by this build"),
            ));
        }
        Self::from_conn(conn, false)
    }

    fn from_conn(conn: Connection, read_only: bool) -> Result<Self> {
        let meta = load_meta(&conn)?;
        Ok(Self {
            conn,
            meta,
            read_only,
        })
    }

    pub fn meta(&self) -> &RepoMeta {
        &self.meta
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Fail unless this connection may write.
    pub fn check_writable(&self) -> Result<()> {
        if self.read_only {
            Err(StoreError::ReadOnly {
                found: self.meta.schema_version,
            })
        } else {
            Ok(())
        }
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub fn lookup(&self, id: &ObjectId) -> Result<Option<ObjectLocation>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT pack_id, kind, pack_offset, stored_len FROM objects WHERE id = ?1",
        )?;
        stmt.query_row([id.as_bytes().as_slice()], location_from_row)
            .optional()?
            .transpose()
    }

    /// Look up many ids at once, in batches of 500. The result is in the
    /// order of `ids`.
    pub fn lookup_many(&self, ids: &[ObjectId]) -> Result<Vec<Option<ObjectLocation>>> {
        let mut found = std::collections::HashMap::with_capacity(ids.len());
        for batch in ids.chunks(LOOKUP_BATCH) {
            let marks = vec!["?"; batch.len()].join(",");
            let sql = format!(
                "SELECT id, pack_id, kind, pack_offset, stored_len FROM objects WHERE id IN ({marks})"
            );
            let mut stmt = self.conn.prepare_cached(&sql)?;
            let rows = stmt.query_map(
                params_from_iter(batch.iter().map(|id| id.as_bytes().as_slice())),
                |row| {
                    let id: Vec<u8> = row.get(0)?;
                    Ok((id, location_from_row_at(row, 1)?))
                },
            )?;
            for row in rows {
                let (id, location) = row?;
                found.insert(blob_id(&id)?, location?);
            }
        }
        Ok(ids.iter().map(|id| found.get(id).copied()).collect())
    }

    /// Open the ref's sealed record and check it against its row.
    pub fn read_ref(&self, name: &RefName, crypto: &RepoCrypto) -> Result<Option<RefState>> {
        let hidden = hidden_ref_name(&crypto.keys, name);
        let mut stmt = self
            .conn
            .prepare_cached("SELECT version, fence, owner, sealed FROM refs WHERE hidden = ?1")?;
        let row = stmt
            .query_row([hidden.as_slice()], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                ))
            })
            .optional()?;
        row.map(|(version, fence, owner, sealed)| {
            open_ref_record(
                crypto,
                &hidden,
                Some(name),
                version as u64,
                fence as u64,
                owner.as_deref(),
                &sealed,
            )
        })
        .transpose()
    }

    /// Every ref, opened and checked, sorted by name.
    pub fn list_refs(&self, crypto: &RepoCrypto) -> Result<Vec<RefState>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT hidden, version, fence, owner, sealed FROM refs")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Vec<u8>>(4)?,
            ))
        })?;
        let mut refs = Vec::new();
        for row in rows {
            let (hidden, version, fence, owner, sealed) = row?;
            let hidden: [u8; 32] = hidden
                .try_into()
                .map_err(|_| StoreError::corrupt(None, None, "ref row has a bad hidden name"))?;
            refs.push(open_ref_record(
                crypto,
                &hidden,
                None,
                version as u64,
                fence as u64,
                owner.as_deref(),
                &sealed,
            )?);
        }
        refs.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(refs)
    }

    pub fn snapshot_row(&self, id: &ObjectId) -> Result<Option<SnapshotRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, root, first_parent, log_parent, created_at_ms, machine_name, message, method
             FROM snapshots WHERE id = ?1",
        )?;
        stmt.query_row([id.as_bytes().as_slice()], snapshot_from_row)
            .optional()?
            .transpose()
    }

    /// Snapshot ids starting with `hex_prefix` (a range query on the key).
    pub fn resolve_prefix(&self, hex_prefix: &str) -> Result<Vec<ObjectId>> {
        let prefix = hex_prefix.to_ascii_lowercase();
        if prefix.is_empty() || prefix.len() > 64 || !prefix.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Ok(Vec::new());
        }
        let bound = |fill: char| -> Result<[u8; 32]> {
            let text: String = prefix
                .chars()
                .chain(std::iter::repeat(fill))
                .take(64)
                .collect();
            let mut bytes = [0u8; 32];
            hex::decode_to_slice(text, &mut bytes)
                .map_err(|_| StoreError::corrupt(None, None, "bad id prefix"))?;
            Ok(bytes)
        };
        let (lo, hi) = (bound('0')?, bound('f')?);
        let mut stmt = self.conn.prepare_cached(
            "SELECT id FROM snapshots WHERE id >= ?1 AND id <= ?2 ORDER BY id LIMIT 16",
        )?;
        let rows = stmt.query_map([lo.as_slice(), hi.as_slice()], |row| {
            row.get::<_, Vec<u8>>(0)
        })?;
        rows.map(|row| blob_id(&row?)).collect()
    }

    /// Every checkout row, sorted by path.
    pub fn list_checkouts(&self) -> Result<Vec<CheckoutRow>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT path, ref_name, created_at FROM checkouts ORDER BY path")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (path, ref_name, created_at) = row?;
            out.push(CheckoutRow {
                path,
                ref_name: RefName::parse(&ref_name)
                    .map_err(|_| StoreError::corrupt(None, None, "checkout has a bad ref name"))?,
                created_at: created_at as u64,
            });
        }
        Ok(out)
    }

    /// Remote names with recorded refs or cached packs, in sorted order.
    pub fn seen_remotes(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT remote FROM remote_refs UNION SELECT remote FROM remote_packs ORDER BY remote",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()
            .map_err(StoreError::from)
    }

    /// The plaintext lease expiry of a ref on this (local) store: the
    /// outer `None` when the ref does not exist, the inner `None` when it
    /// has no owner lease.
    pub fn ref_lease_expires_ms(
        &self,
        name: &RefName,
        crypto: &RepoCrypto,
    ) -> Result<Option<Option<u64>>> {
        let hidden = hidden_ref_name(&crypto.keys, name);
        let mut stmt = self
            .conn
            .prepare_cached("SELECT lease_expires_ms FROM refs WHERE hidden = ?1")?;
        let row = stmt
            .query_row([hidden.as_slice()], |row| row.get::<_, Option<i64>>(0))
            .optional()?;
        Ok(row.map(|expiry| expiry.map(|ms| ms as u64)))
    }

    /// Every snapshot row, in no particular order.
    pub fn snapshot_rows_all(&self) -> Result<Vec<SnapshotRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, root, first_parent, log_parent, created_at_ms, machine_name, message, method
             FROM snapshots",
        )?;
        let rows = stmt.query_map([], snapshot_from_row)?;
        rows.map(|row| row?).collect()
    }

    /// Every pack row: id, whether it is a tree pack, and its file size.
    pub fn pack_rows(&self) -> Result<Vec<crate::storage::PackInfo>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT pack_id, size, is_tree FROM packs ORDER BY pack_id")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, size, is_tree) = row?;
            out.push(crate::storage::PackInfo {
                id: PackId(
                    id.try_into()
                        .map_err(|_| StoreError::corrupt(None, None, "packs row has a bad id"))?,
                ),
                size: size as u64,
                is_tree,
            });
        }
        Ok(out)
    }

    /// Every object row as (id, pack, stored length).
    pub fn all_objects(&self) -> Result<Vec<(ObjectId, PackId, u32)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id, pack_id, stored_len FROM objects")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, pack, len) = row?;
            out.push((
                blob_id(&id)?,
                PackId(
                    pack.try_into().map_err(|_| {
                        StoreError::corrupt(None, None, "objects row has a bad pack")
                    })?,
                ),
                u32::try_from(len)
                    .map_err(|_| StoreError::corrupt(None, None, "objects row has a bad length"))?,
            ));
        }
        Ok(out)
    }

    /// The gc candidates: pack id and when it was marked.
    pub fn gc_candidates(&self) -> Result<Vec<(PackId, i64)>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT pack_id, marked_ms FROM gc_candidates ORDER BY pack_id")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, marked) = row?;
            out.push((
                PackId(id.try_into().map_err(|_| {
                    StoreError::corrupt(None, None, "gc_candidates has a bad pack id")
                })?),
                marked,
            ));
        }
        Ok(out)
    }

    /// Upload leases recorded in this store.
    pub fn leases(&self) -> Result<Vec<LeaseRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT lease_id, created_ms, expires_ms FROM leases ORDER BY lease_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(LeaseRow {
                id: row.get(0)?,
                created_ms: row.get::<_, i64>(1)? as u64,
                expires_ms: row.get::<_, i64>(2)? as u64,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()
            .map_err(StoreError::from)
    }

    /// Distinct snapshots named in `remote_refs` (what remotes are known
    /// to hold).
    pub fn remote_ref_snapshots(&self) -> Result<Vec<ObjectId>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT snapshot FROM remote_refs")?;
        let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
        rows.map(|row| blob_id(&row?)).collect()
    }

    /// One `meta` value by key.
    pub fn meta_get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?;
        stmt.query_row([key], |row| row.get::<_, Vec<u8>>(0))
            .optional()
            .map_err(StoreError::from)
    }

    /// How many packs this machine believes one remote holds.
    pub fn remote_pack_count(&self, remote: &str) -> Result<usize> {
        let count: i64 = self.conn.query_row(
            "SELECT count(*) FROM remote_packs WHERE remote = ?1",
            [remote],
            |row| row.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    pub fn checkout(&self, path: &[u8]) -> Result<Option<CheckoutRow>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT path, ref_name, created_at FROM checkouts WHERE path = ?1")?;
        let row = stmt
            .query_row([path], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .optional()?;
        row.map(|(path, ref_name, created_at)| {
            Ok(CheckoutRow {
                path,
                ref_name: RefName::parse(&ref_name)
                    .map_err(|_| StoreError::corrupt(None, None, "checkout has a bad ref name"))?,
                created_at: created_at as u64,
            })
        })
        .transpose()
    }

    /// Every stat-cache row of one checkout, keyed by path.
    pub fn stat_cache_for(
        &self,
        checkout: &[u8],
    ) -> Result<std::collections::HashMap<Vec<u8>, StatRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT path, size, mtime_ns, ctime_ns, ino, dev, perm, chunks, cached_at_ns
             FROM stat_cache WHERE checkout = ?1",
        )?;
        let rows = stmt.query_map([checkout], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                [
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                ],
                row.get::<_, Vec<u8>>(7)?,
                row.get::<_, i64>(8)?,
            ))
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (path, [size, mtime_ns, ctime_ns, ino, dev, perm], chunks, cached_at_ns) = row?;
            out.insert(
                path.clone(),
                StatRow {
                    checkout: checkout.to_vec(),
                    path,
                    size: size as u64,
                    mtime_ns,
                    ctime_ns,
                    ino: ino as u64,
                    dev: dev as u64,
                    perm: perm as u32,
                    chunks: split_ids(&chunks)?,
                    cached_at_ns,
                },
            );
        }
        Ok(out)
    }

    pub fn stat_cache_get(&self, checkout: &[u8], path: &[u8]) -> Result<Option<StatRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT size, mtime_ns, ctime_ns, ino, dev, perm, chunks, cached_at_ns
             FROM stat_cache WHERE checkout = ?1 AND path = ?2",
        )?;
        let row = stmt
            .query_row(params![checkout, path], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, Vec<u8>>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            })
            .optional()?;
        row.map(
            |(size, mtime_ns, ctime_ns, ino, dev, perm, chunks, cached_at_ns)| {
                Ok(StatRow {
                    checkout: checkout.to_vec(),
                    path: path.to_vec(),
                    size: size as u64,
                    mtime_ns,
                    ctime_ns,
                    ino: ino as u64,
                    dev: dev as u64,
                    perm: perm as u32,
                    chunks: split_ids(&chunks)?,
                    cached_at_ns,
                })
            },
        )
        .transpose()
    }
}

fn apply_pragmas(conn: &Connection) -> Result<()> {
    for (name, value) in CONNECTION_PRAGMAS {
        conn.pragma_update(None, name, value)?;
    }
    Ok(())
}

fn schema_version(conn: &Connection) -> Result<i64> {
    let has_meta: bool = conn.query_row(
        "SELECT count(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
        [],
        |row| row.get(0),
    )?;
    if !has_meta {
        return Ok(0);
    }
    Ok(conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Run every migration above `from`, in one immediate transaction.
fn migrate(conn: &mut Connection, from: i64) -> Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(from as usize) {
        tx.execute_batch(sql)?;
        if index > 0 {
            tx.execute(
                "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
                [index as i64 + 1],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn load_meta(conn: &Connection) -> Result<RepoMeta> {
    let get = |key: &str| -> Result<rusqlite::types::Value> {
        conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()?
        .ok_or_else(|| StoreError::corrupt(None, None, format!("meta.db has no `{key}` row")))
    };
    use rusqlite::types::Value;
    let bad = |key: &str| StoreError::corrupt(None, None, format!("meta.db `{key}` is malformed"));
    let repo_id = match get("repo_id")? {
        Value::Blob(bytes) => RepoId::from_bytes(bytes.try_into().map_err(|_| bad("repo_id"))?),
        _ => return Err(bad("repo_id")),
    };
    let Value::Integer(schema_version) = get("schema_version")? else {
        return Err(bad("schema_version"));
    };
    let Value::Blob(sealed_config) = get("sealed_config")? else {
        return Err(bad("sealed_config"));
    };
    let Value::Integer(created_at_ms) = get("created_at_ms")? else {
        return Err(bad("created_at_ms"));
    };
    let Value::Text(created_by_version) = get("created_by_version")? else {
        return Err(bad("created_by_version"));
    };
    Ok(RepoMeta {
        schema_version,
        repo_id,
        sealed_config,
        created_at_ms: created_at_ms as u64,
        created_by_version,
    })
}

pub(crate) fn blob_id(bytes: &[u8]) -> Result<ObjectId> {
    let array: [u8; 32] = bytes
        .try_into()
        .map_err(|_| StoreError::corrupt(None, None, "meta.db holds an id that is not 32 bytes"))?;
    Ok(ObjectId::from_bytes(array))
}

pub(crate) fn split_ids(bytes: &[u8]) -> Result<Vec<ObjectId>> {
    let (ids, rest) = bytes.as_chunks::<32>();
    if !rest.is_empty() {
        return Err(StoreError::corrupt(
            None,
            None,
            "meta.db holds a chunk list that is not a multiple of 32 bytes",
        ));
    }
    Ok(ids.iter().map(|id| ObjectId::from_bytes(*id)).collect())
}

pub(crate) fn join_ids(ids: &[ObjectId]) -> Vec<u8> {
    ids.iter()
        .flat_map(|id| id.as_bytes().iter().copied())
        .collect()
}

type RowResult<T> = rusqlite::Result<Result<T>>;

fn location_from_row(row: &rusqlite::Row<'_>) -> RowResult<ObjectLocation> {
    location_from_row_at(row, 0)
}

fn location_from_row_at(row: &rusqlite::Row<'_>, at: usize) -> RowResult<ObjectLocation> {
    let pack: Vec<u8> = row.get(at)?;
    let kind: u8 = row.get(at + 1)?;
    let pack_offset: i64 = row.get(at + 2)?;
    let stored_len: i64 = row.get(at + 3)?;
    Ok((|| {
        let pack_id = PackId(
            pack.try_into()
                .map_err(|_| StoreError::corrupt(None, None, "objects row has a bad pack id"))?,
        );
        let kind = ObjectKind::try_from(kind)?;
        Ok(ObjectLocation {
            pack_id,
            kind,
            pack_offset: pack_offset as u64,
            stored_len: u32::try_from(stored_len)
                .map_err(|_| StoreError::corrupt(None, None, "objects row has a bad length"))?,
        })
    })())
}

fn snapshot_from_row(row: &rusqlite::Row<'_>) -> RowResult<SnapshotRow> {
    let id: Vec<u8> = row.get(0)?;
    let root: Vec<u8> = row.get(1)?;
    let first_parent: Option<Vec<u8>> = row.get(2)?;
    let log_parent: Option<Vec<u8>> = row.get(3)?;
    let created_at_ms: i64 = row.get(4)?;
    let machine_name: String = row.get(5)?;
    let message: String = row.get(6)?;
    let method: u8 = row.get(7)?;
    Ok((|| {
        Ok(SnapshotRow {
            id: blob_id(&id)?,
            root: blob_id(&root)?,
            first_parent: first_parent.as_deref().map(blob_id).transpose()?,
            log_parent: log_parent.as_deref().map(blob_id).transpose()?,
            created_at_ms: created_at_ms as u64,
            machine_name,
            message,
            method: CaptureMethod::try_from(method)?,
        })
    })())
}

#[cfg(test)]
mod tests;
