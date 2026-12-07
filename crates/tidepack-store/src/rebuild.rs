//! `verify --rebuild-index`: rebuild `meta.db` from the packs alone. The
//! index is a cache; the packs are the truth.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use tidepack_chunk::ChunkParams;
use tidepack_core::{Decode, ObjectId, ObjectKind, RefName, Snapshot};

use crate::config::RepoConfig;
use crate::crypto::RepoCrypto;
use crate::db::{DbInit, MetaDb};
use crate::dirs::{StoreDirs, fsync_dir};
use crate::error::{Result, StoreError};
use crate::keys::{RepoId, unlock};
use crate::lock::{LOCK_TIMEOUT, StoreLock};
use crate::pack::PackReader;
use crate::refs::{RefState, open_ref_record, seal_ref_record};
use crate::store::{now_ms, tool_version};
use crate::verify::pack_files;

/// Where the rebuilt refs came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefsSource {
    /// Copied from the old `meta.db`, which still opened.
    Copied { refs: usize },
    /// The old `meta.db` was unreadable: the newest head became `main`,
    /// every other head `recovered/<12 hex>`.
    Heads {
        main: Option<ObjectId>,
        recovered: Vec<(RefName, ObjectId)>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuildReport {
    /// The old database, moved aside and never deleted.
    pub backup: Option<PathBuf>,
    pub packs: u64,
    pub objects: u64,
    pub snapshots: u64,
    /// Packs left out, with the reason.
    pub skipped_packs: Vec<(String, String)>,
    /// Old ref rows whose sealed record didn't open; dropped.
    pub dropped_refs: usize,
    /// The repository config couldn't be recovered; defaults were used.
    pub config_defaulted: bool,
    pub refs: RefsSource,
}

/// What survives from the old database, if it still opens.
#[derive(Default)]
struct OldDb {
    meta: Option<OldMeta>,
    refs: Vec<OldRef>,
    operational_meta: Vec<(String, Vec<u8>)>,
    checkouts: Vec<(Vec<u8>, String, i64)>,
    remote_refs: Vec<(String, String, Vec<u8>, i64, i64)>,
}

struct OldMeta {
    sealed_config: Vec<u8>,
    created_at_ms: i64,
    created_by_version: String,
}

struct OldRef {
    hidden: Vec<u8>,
    version: i64,
    owner: Option<String>,
    fence: i64,
    lease_expires_ms: Option<i64>,
    sealed: Vec<u8>,
}

/// Rebuild `meta.db` under the store lock. `identities` must open a key
/// file: pack footers are sealed.
pub fn rebuild_index(
    dirs: &StoreDirs,
    repo_id: RepoId,
    identities: &[Box<dyn age::Identity>],
) -> Result<RebuildReport> {
    if !dirs.root().is_dir() {
        return Err(StoreError::NoStore(dirs.root().display().to_string()));
    }
    let _lock = StoreLock::acquire(&dirs.lock_file(), LOCK_TIMEOUT)?;
    let keys = unlock(&dirs.keys(), repo_id, identities)?;
    let crypto = Arc::new(RepoCrypto { repo_id, keys });

    // A completed staging database survives an interruption while the old
    // SQLite main file and sidecars are being moved aside.
    for entry in fs::read_dir(dirs.root())? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(stamp) = name
            .to_str()
            .and_then(|s| s.strip_prefix("meta.db.rebuild-ready-"))
            .and_then(|s| s.parse::<u64>().ok())
        {
            let pending = MetaDb::open_readonly(&entry.path())?;
            if pending.meta().repo_id != repo_id {
                return Err(StoreError::RepoMismatch {
                    expected: repo_id,
                    found: pending.meta().repo_id,
                });
            }
            RepoConfig::open(&crypto, &pending.meta().sealed_config)?;
            drop(pending);
            install_rebuild(dirs, &entry.path(), stamp)?;
        }
    }
    let old = if dirs.meta_db().try_exists()? {
        // Even an explicitly requested rebuild cannot downgrade newer metadata.
        if let Ok(db) = MetaDb::open_readonly(&dirs.meta_db())
            && db.meta().schema_version > crate::db::SCHEMA_VERSION
        {
            return Err(StoreError::ReadOnly {
                found: db.meta().schema_version,
            });
        }
        match read_old(&dirs.meta_db(), repo_id) {
            Ok(old) => old,
            Err(error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(
                        rusqlite::ErrorCode::SystemIoFailure
                            | rusqlite::ErrorCode::CannotOpen
                            | rusqlite::ErrorCode::DatabaseBusy
                            | rusqlite::ErrorCode::DatabaseLocked
                            | rusqlite::ErrorCode::PermissionDenied
                            | rusqlite::ErrorCode::OutOfMemory
                    )
                ) =>
            {
                return Err(error.into());
            }
            Err(_) => OldDb::default(),
        }
    } else {
        OldDb::default()
    };
    crate::dirs::create_private_dir(&dirs.tmp())?;
    empty_tmp(&dirs.tmp())?;
    let staged = dirs.tmp().join("rebuilt.db");

    // Meta rows: from the old db when its config still opens.
    let mut config_defaulted = false;
    let (sealed_config, created_at_ms, created_by_version) = match old.meta {
        Some(meta) if RepoConfig::open(&crypto, &meta.sealed_config).is_ok() => (
            meta.sealed_config,
            meta.created_at_ms as u64,
            meta.created_by_version,
        ),
        _ => {
            tracing::warn!("repository config lost; using default chunk parameters");
            config_defaulted = true;
            let config = RepoConfig {
                workspace_name: String::new(),
                chunk: ChunkParams::default(),
            };
            (config.seal(&crypto)?, now_ms(), tool_version())
        }
    };
    let mut db = MetaDb::create(
        &staged,
        &DbInit {
            repo_id,
            sealed_config,
            created_at_ms,
            created_by_version,
        },
    )?;

    let mut report = RebuildReport {
        backup: None,
        packs: 0,
        objects: 0,
        snapshots: 0,
        skipped_packs: Vec::new(),
        dropped_refs: 0,
        config_defaulted,
        refs: RefsSource::Copied { refs: 0 },
    };

    let tx = db
        .conn_mut()
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

    // Packs and objects from the footers.
    let mut snapshots: BTreeMap<ObjectId, Snapshot> = BTreeMap::new();
    for (name, path) in pack_files(&dirs.packs())? {
        let reader = match checked_reader(&name, &path, &crypto) {
            Ok(reader) => reader,
            Err(StoreError::Corrupt { reason, .. }) => {
                tracing::warn!(pack = %name, %reason, "pack left out of the rebuilt index");
                tx.execute(
                    "INSERT INTO meta(key,value) VALUES (?1,?2)",
                    params![format!("quarantined_pack:{name}"), reason.as_bytes()],
                )?;
                report.skipped_packs.push((name, reason));
                continue;
            }
            Err(error) => return Err(error),
        };
        let size = fs::metadata(&path)?.len();
        let pack_id = hex::decode(&name)
            .map_err(|_| StoreError::corrupt(Some(name.clone()), None, "pack name is not hex"))?;
        tx.execute(
            "INSERT INTO packs(pack_id, is_tree, size, created_at, indexed) VALUES (?1, ?2, ?3, ?4, 1)",
            params![pack_id, reader.is_tree_pack(), size as i64, modified_ms(&path) as i64],
        )?;
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO objects(id, pack_id, kind, pack_offset, stored_len)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for entry in reader.entries() {
            let added = insert.execute(params![
                entry.id.as_bytes().as_slice(),
                pack_id,
                entry.kind as u8,
                entry.offset as i64,
                entry.stored_len
            ])?;
            report.objects += added as u64;
            // A protected chunk can have an older compressed copy with the same id.
            if added == 0
                && entry.kind == ObjectKind::Chunk
                && reader.read_with_compression(entry)?.0 == tidepack_chunk::Compression::None
            {
                tx.execute(
                    "UPDATE objects SET pack_id=?1, pack_offset=?2, stored_len=?3 WHERE id=?4 AND kind=?5",
                    params![
                        pack_id,
                        entry.offset as i64,
                        entry.stored_len,
                        entry.id.as_bytes().as_slice(), entry.kind as u8
                    ],
                )?;
            }
            if added == 1 && entry.kind == ObjectKind::Snapshot {
                match reader
                    .read(entry)
                    .and_then(|bytes| Ok(Snapshot::decode(&bytes)?))
                {
                    Ok(snapshot) => {
                        snapshots.insert(entry.id, snapshot);
                    }
                    Err(error @ StoreError::Io(_)) => return Err(error),
                    Err(error) => tracing::warn!(id = %entry.id, %error, "snapshot left out"),
                }
            }
        }
        report.packs += 1;
    }
    {
        let mut insert = tx.prepare_cached(
            "INSERT INTO snapshots(id, root, first_parent, log_parent, created_at_ms,
               machine_name, message, method)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for (id, snapshot) in &snapshots {
            let first_parent = snapshot.parents.first().copied();
            let log_parent = first_parent.filter(|parent| snapshots.contains_key(parent));
            insert.execute(params![
                id.as_bytes().as_slice(),
                snapshot.root.as_bytes().as_slice(),
                first_parent.map(|parent| parent.as_bytes().to_vec()),
                log_parent.map(|parent| parent.as_bytes().to_vec()),
                snapshot.created_at_ms as i64,
                snapshot.machine_name,
                snapshot.message,
                snapshot.method as u8
            ])?;
        }
    }
    report.snapshots = snapshots.len() as u64;

    // Refs: copied when the old db opened and has any that still open;
    // otherwise rebuilt from the heads.
    let mut kept = Vec::new();
    for old_ref in old.refs {
        let opens = <[u8; 32]>::try_from(old_ref.hidden.as_slice()).is_ok_and(|hidden| {
            open_ref_record(
                &crypto,
                &hidden,
                None,
                old_ref.version as u64,
                old_ref.fence as u64,
                old_ref.owner.as_deref(),
                &old_ref.sealed,
            )
            .is_ok()
        });
        if opens {
            kept.push(old_ref);
        } else {
            report.dropped_refs += 1;
        }
    }
    if kept.is_empty() {
        report.refs = heads_rule(&tx, &crypto, &snapshots)?;
    } else {
        for row in &kept {
            tx.execute(
                "INSERT INTO refs(hidden, version, owner, fence, lease_expires_ms, sealed)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    row.hidden,
                    row.version,
                    row.owner,
                    row.fence,
                    row.lease_expires_ms,
                    row.sealed
                ],
            )?;
        }
        report.refs = RefsSource::Copied { refs: kept.len() };
    }
    for (path, ref_name, created_at) in &old.checkouts {
        tx.execute(
            "INSERT INTO checkouts(path, ref_name, created_at) VALUES (?1, ?2, ?3)",
            params![path, ref_name, created_at],
        )?;
    }
    for (key, value) in &old.operational_meta {
        if let Some(base) = key.strip_prefix("active_side_ref:") {
            let Some(side) = std::str::from_utf8(value)
                .ok()
                .and_then(|name| RefName::parse(name).ok())
            else {
                continue;
            };
            let hidden = crate::refs::hidden_ref_name(&crypto.keys, &side);
            if !side.is_side()
                || side.base() != base
                || !kept.iter().any(|row| row.hidden == hidden)
            {
                continue;
            }
        }
        tx.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
    }
    for (remote, ref_name, snapshot, version, fence) in &old.remote_refs {
        tx.execute(
            "INSERT INTO remote_refs(remote, ref_name, snapshot, version, fence)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![remote, ref_name, snapshot, version, fence],
        )?;
    }
    tx.commit()?;
    drop(db);

    let mut stamp = now_ms();
    while dirs
        .meta_db()
        .with_added_extension(format!("bak-{stamp}"))
        .try_exists()?
    {
        stamp += 1;
    }
    let ready = dirs.root().join(format!("meta.db.rebuild-ready-{stamp}"));
    fs::File::open(&staged)?.sync_all()?;
    fs::rename(&staged, &ready)?;
    fsync_dir(dirs.root())?;
    report.backup = install_rebuild(dirs, &ready, stamp)?;
    empty_tmp(&dirs.tmp())?;
    Ok(report)
}

/// Open a pack and check that its name is the BLAKE3 of its bytes.
fn checked_reader(name: &str, path: &Path, crypto: &Arc<RepoCrypto>) -> Result<PackReader> {
    let mut hasher = blake3::Hasher::new();
    let mut file = fs::File::open(path)?;
    io::copy(&mut file, &mut hasher)?;
    if hasher.finalize().to_hex().as_str() != name {
        return Err(StoreError::corrupt(
            Some(name.to_owned()),
            None,
            "content does not match its name",
        ));
    }
    PackReader::open(path, crypto.clone())
}

/// Snapshots nobody names as first parent; the newest becomes `main`.
fn heads_rule(
    tx: &rusqlite::Transaction<'_>,
    crypto: &RepoCrypto,
    snapshots: &BTreeMap<ObjectId, Snapshot>,
) -> Result<RefsSource> {
    let parents: HashSet<ObjectId> = snapshots
        .values()
        .filter_map(|snapshot| snapshot.parents.first().copied())
        .collect();
    let mut heads: Vec<(u64, ObjectId)> = snapshots
        .iter()
        .filter(|(id, _)| !parents.contains(id))
        .map(|(id, snapshot)| (snapshot.created_at_ms, *id))
        .collect();
    // Newest first; ties broken by id so the choice is stable.
    heads.sort_by(|a, b| b.cmp(a));

    let mut main = None;
    let mut recovered = Vec::new();
    for (index, (_, id)) in heads.into_iter().enumerate() {
        let text = if index == 0 {
            "main".to_owned()
        } else {
            format!("recovered/{}", &id.to_string()[..12])
        };
        let name = RefName::parse(&text)
            .map_err(|error| StoreError::corrupt(None, None, format!("ref name: {error}")))?;
        let state = RefState {
            name: name.clone(),
            snapshot: id,
            version: 1,
            fence: 0,
            owner: None,
            owner_name: None,
            lease_ms: 0,
        };
        let hidden = crate::refs::hidden_ref_name(&crypto.keys, &name);
        tx.execute(
            "INSERT INTO refs(hidden, version, owner, fence, sealed) VALUES (?1, 1, NULL, 0, ?2)",
            params![hidden.as_slice(), seal_ref_record(crypto, &state)?],
        )?;
        if index == 0 {
            main = Some(id);
        } else {
            recovered.push((name, id));
        }
    }
    Ok(RefsSource::Heads { main, recovered })
}

/// Rename `meta.db` and its `-wal` / `-shm` to `meta.db.bak-<ms>`; the
/// WAL must move with it or SQLite could apply it to the new file.
fn install_rebuild(dirs: &StoreDirs, ready: &Path, stamp: u64) -> Result<Option<PathBuf>> {
    let meta_db = dirs.meta_db();
    let backup = meta_db.with_added_extension(format!("bak-{stamp}"));
    let mut moved = false;
    for suffix in ["", "-wal", "-shm"] {
        let mut from = meta_db.as_os_str().to_owned();
        from.push(suffix);
        let mut to = backup.as_os_str().to_owned();
        to.push(suffix);
        match fs::rename(&from, &to) {
            Ok(()) => moved |= suffix.is_empty(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(parent) = meta_db.parent() {
        fsync_dir(parent)?;
    }
    fs::rename(ready, &meta_db)?;
    fsync_dir(dirs.root())?;
    Ok(moved.then_some(backup))
}

/// Read what can be kept from the old database, read-only.
fn read_old(path: &Path, repo_id: RepoId) -> rusqlite::Result<OldDb> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let meta_value = |key: &str| -> rusqlite::Result<Option<rusqlite::types::Value>> {
        conn.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| {
            row.get(0)
        })
        .optional()
    };
    use rusqlite::types::Value;
    let same_repo =
        matches!(meta_value("repo_id")?, Some(Value::Blob(bytes)) if bytes == repo_id.as_bytes());
    if !same_repo {
        return Ok(OldDb::default());
    }
    let meta = match (
        meta_value("sealed_config")?,
        meta_value("created_at_ms")?,
        meta_value("created_by_version")?,
    ) {
        (
            Some(Value::Blob(sealed_config)),
            Some(Value::Integer(created)),
            Some(Value::Text(version)),
        ) => Some(OldMeta {
            sealed_config,
            created_at_ms: created,
            created_by_version: version,
        }),
        _ => None,
    };

    let mut refs = Vec::new();
    let mut statement =
        conn.prepare("SELECT hidden, version, owner, fence, lease_expires_ms, sealed FROM refs")?;
    for row in statement.query_map([], |row| {
        Ok(OldRef {
            hidden: row.get(0)?,
            version: row.get(1)?,
            owner: row.get(2)?,
            fence: row.get(3)?,
            lease_expires_ms: row.get(4)?,
            sealed: row.get(5)?,
        })
    })? {
        refs.push(row?);
    }
    let mut checkouts = Vec::new();
    let mut statement = conn.prepare("SELECT path, ref_name, created_at FROM checkouts")?;
    for row in statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))? {
        checkouts.push(row?);
    }
    let mut remote_refs = Vec::new();
    let mut statement =
        conn.prepare("SELECT remote, ref_name, snapshot, version, fence FROM remote_refs")?;
    for row in statement.query_map([], |row| {
        Ok((
            row.get(0)?,
            row.get(1)?,
            row.get(2)?,
            row.get(3)?,
            row.get(4)?,
        ))
    })? {
        remote_refs.push(row?);
    }
    let operational_meta = conn.prepare("SELECT key, value FROM meta WHERE typeof(value) = 'blob' AND (key GLOB 'active_side_ref:*' OR key GLOB 'observed_ref:*' OR key GLOB 'remote_gc_ms:*')")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(OldDb {
        operational_meta,
        meta,
        refs,
        checkouts,
        remote_refs,
    })
}

fn modified_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or_else(now_ms, |elapsed| elapsed.as_millis() as u64)
}

/// Remove everything in `tmp/`: no writer can be running (we hold the lock).
fn empty_tmp(tmp: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(tmp) else {
        return Ok(());
    };
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    fsync_dir(tmp)?;
    Ok(())
}
