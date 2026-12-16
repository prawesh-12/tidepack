//! What this machine knows about its remotes, kept in its own `meta.db`:
//! which packs each remote holds, the objects inside them (from footers
//! only this machine can open), and the last ref state it saw there.
//!
//! Also the index catch-up for packs a remote side received without a key.

use std::collections::HashMap;

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter};
use tidepack_core::{Decode, ObjectId, ObjectKind, RefName, Snapshot};

use crate::db::{MetaDb, ObjectLocation, blob_id};
use crate::error::{Result, StoreError};
use crate::lock::{LOCK_TIMEOUT, StoreLock};
use crate::pack::{PackEntry, PackId, PackReader};
use crate::refs::hidden_ref_name;
use crate::storage::PackInfo;
use crate::store::Store;
use crate::writer::MetaChange;

/// Ids per `IN (…)` lookup.
const LOOKUP_BATCH: usize = 500;
/// Catch-up commits once per this many packs.
const CATCH_UP_BATCH: usize = 64;

/// The last state of one ref this machine saw on one remote, and the
/// fence it holds there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeenRef {
    pub snapshot: ObjectId,
    pub version: u64,
    /// The fence this machine holds for the ref on that remote: set when
    /// it claims the ref, 0 if it never did. Not the ref's own fence.
    pub fence: u64,
}

/// An authenticated listing is independent of successful synchronization and ownership.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ObservedRef {
    pub version: u64,
    pub fence: u64,
    pub snapshot: String,
    /// When this observation was recorded (0 on rows written before
    /// timestamps were kept).
    #[serde(default)]
    pub observed_at_ms: u64,
}

fn check_same_version(
    tx: &Transaction<'_>,
    remote: &str,
    name: &RefName,
    snapshot: ObjectId,
    version: u64,
) -> Result<()> {
    let clashes:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM remote_refs WHERE remote=?1 AND ref_name=?2 AND version=?3 AND snapshot != ?4)",
        params![remote,name.as_str(),version as i64,snapshot.as_bytes().as_slice()],|r|r.get(0))?;
    if clashes {
        return Err(StoreError::corrupt(
            None,
            None,
            "same remote ref version has different snapshots",
        ));
    }
    Ok(())
}

fn observation_key(remote: &str, name: &RefName) -> String {
    format!("observed_ref:{}:{}:{}", remote.len(), remote, name)
}

fn decode_observed(bytes: &[u8]) -> Result<ObservedRef> {
    serde_json::from_slice(bytes)
        .map_err(|_| StoreError::corrupt(None, None, "invalid saved remote observation"))
}

/// One pack newly found on a remote, with its opened footer.
#[derive(Debug, Clone)]
pub struct IndexedPack {
    pub info: PackInfo,
    pub entries: Vec<PackEntry>,
}

impl Store {
    /// The packs this machine last saw on `remote`.
    pub fn remote_packs(&self, remote: &str) -> Result<HashMap<PackId, PackInfo>> {
        let db = self.db();
        let mut stmt = db
            .conn()
            .prepare_cached("SELECT pack_id, size, is_tree FROM remote_packs WHERE remote = ?1")?;
        let rows = stmt.query_map([remote], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })?;
        let mut packs = HashMap::new();
        for row in rows {
            let (id, size, is_tree) = row?;
            let id = PackId(
                id.try_into()
                    .map_err(|_| StoreError::corrupt(None, None, "remote_packs has a bad id"))?,
            );
            packs.insert(
                id,
                PackInfo {
                    id,
                    size: size as u64,
                    is_tree,
                },
            );
        }
        Ok(packs)
    }

    /// Record packs newly found on `remote`. An object keeps the first
    /// location recorded for it.
    pub fn add_to_remote_index(&self, remote: &str, added: &[IndexedPack]) -> Result<()> {
        self.write_db(|tx| insert_remote_packs(tx, remote, added))
    }

    /// Replace everything known about `remote` with `packs`. Used when
    /// packs left the remote: the index keeps one location per object, so
    /// an object whose recorded pack left may still be in another one.
    pub fn replace_remote_index(&self, remote: &str, packs: &[IndexedPack]) -> Result<()> {
        self.write_db(|tx| {
            tx.execute("DELETE FROM remote_index WHERE remote = ?1", [remote])?;
            tx.execute("DELETE FROM remote_packs WHERE remote = ?1", [remote])?;
            insert_remote_packs(tx, remote, packs)
        })
    }

    /// Where each id sits on `remote`, by this machine's index of it.
    pub fn remote_lookup_many(
        &self,
        remote: &str,
        ids: &[ObjectId],
    ) -> Result<Vec<Option<ObjectLocation>>> {
        let db = self.db();
        let mut found = HashMap::with_capacity(ids.len());
        for batch in ids.chunks(LOOKUP_BATCH) {
            let marks = vec!["?"; batch.len()].join(",");
            let sql = format!(
                "SELECT id, pack_id, kind, pack_offset, stored_len FROM remote_index
                 WHERE remote = ? AND id IN ({marks})"
            );
            let mut stmt = db.conn().prepare_cached(&sql)?;
            // `remote` is TEXT: bound as a blob it would never match.
            let values = std::iter::once(&remote as &dyn rusqlite::ToSql)
                .chain(batch.iter().map(|id| id.as_bytes() as &dyn rusqlite::ToSql));
            let rows = stmt.query_map(params_from_iter(values), |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, u8>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?;
            for row in rows {
                let (id, pack, kind, offset, stored_len) = row?;
                let bad = || StoreError::corrupt(None, None, "remote_index has a bad row");
                found.insert(
                    blob_id(&id)?,
                    ObjectLocation {
                        pack_id: PackId(pack.try_into().map_err(|_| bad())?),
                        kind: ObjectKind::try_from(kind)?,
                        pack_offset: offset as u64,
                        stored_len: u32::try_from(stored_len).map_err(|_| bad())?,
                    },
                );
            }
        }
        Ok(ids.iter().map(|id| found.get(id).copied()).collect())
    }

    /// The ref state this machine last saw on `remote`.
    pub fn seen_remote_ref(&self, remote: &str, name: &RefName) -> Result<Option<SeenRef>> {
        let db = self.db();
        let mut stmt = db.conn().prepare_cached(
            "SELECT snapshot, version, fence FROM remote_refs WHERE remote = ?1 AND ref_name = ?2",
        )?;
        let row = stmt
            .query_row(params![remote, name.as_str()], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })
            .optional()?;
        row.map(|(snapshot, version, fence)| {
            Ok(SeenRef {
                snapshot: blob_id(&snapshot)?,
                version: version as u64,
                fence: fence as u64,
            })
        })
        .transpose()
    }

    pub fn observed_ref(&self, remote: &str, name: &RefName) -> Result<Option<ObservedRef>> {
        self.db()
            .meta_get(&observation_key(remote, name))?
            .as_deref()
            .map(decode_observed)
            .transpose()
    }

    /// Names authenticated by a sync or previous complete listing.
    pub fn known_remote_names(
        &self,
        canonical: &str,
        matches: impl Fn(&str) -> bool,
    ) -> Result<Vec<RefName>> {
        let db = self.db();
        let conn = db.conn();
        let mut names = std::collections::BTreeSet::new();
        let mut synced = conn.prepare("SELECT remote,ref_name FROM remote_refs")?;
        let mut rows = synced.query([])?;
        while let Some(row) = rows.next()? {
            if matches(&row.get::<_, String>(0)?) {
                names.insert(
                    RefName::parse(&row.get::<_, String>(1)?).map_err(|_| {
                        StoreError::corrupt(None, None, "invalid remembered ref name")
                    })?,
                );
            }
        }
        let prefix = format!("observed_ref:{}:{}:", canonical.len(), canonical);
        let mut observed = conn.prepare(
            "SELECT substr(key,length(?1)+1) FROM meta WHERE substr(key,1,length(?1))=?1",
        )?;
        for row in observed.query_map([prefix], |r| r.get::<_, String>(0))? {
            names.insert(
                RefName::parse(&row?)
                    .map_err(|_| StoreError::corrupt(None, None, "invalid observed ref name"))?,
            );
        }
        Ok(names.into_iter().collect())
    }

    pub fn record_observations(&self, remote: &str, refs: &[crate::RefState]) -> Result<()> {
        self.write_db(|tx| {
            let prefix = format!("observed_ref:{}:{}:", remote.len(), remote);
            let names: std::collections::HashSet<_> =
                refs.iter().map(|state| state.name.as_str()).collect();
            let mut prior_names = tx.prepare(
                "SELECT substr(key,length(?1)+1) FROM meta WHERE substr(key,1,length(?1))=?1",
            )?;
            for row in prior_names.query_map([prefix], |r| r.get::<_, String>(0))? {
                if !names.contains(row?.as_str()) {
                    return Err(StoreError::corrupt(
                        None,
                        None,
                        "ref listing omitted a previously observed ref",
                    ));
                }
            }
            for state in refs {
                record_observation_tx(tx, remote, state)?;
            }
            Ok(())
        })
    }

    /// Record one authenticated ref observation monotonically, without
    /// the full-listing completeness check. Returns whether the stored
    /// observation changed. Never touches `remote_refs`, so an
    /// inspection cannot advance the secret-scan baseline.
    pub fn record_observation(&self, remote: &str, state: &crate::RefState) -> Result<bool> {
        self.write_db(|tx| record_observation_tx(tx, remote, state))
    }

    /// Record one observation through a narrowly scoped writer for
    /// inspection on a read-only-opened store: opens the existing
    /// compatible schema without migrating, rechecks the repository
    /// identity, and rechecks prior evidence inside the write
    /// transaction. An incompatible schema or a persistence failure
    /// is reported, never silently skipped.
    pub fn record_observation_checked(
        &self,
        remote: &str,
        state: &crate::RefState,
    ) -> Result<bool> {
        let _lock = StoreLock::acquire(&self.dirs().lock_file(), LOCK_TIMEOUT)?;
        let mut db = MetaDb::open_existing(&self.dirs().meta_db())?;
        if db.meta().repo_id != self.repo_id() {
            return Err(crate::StoreError::corrupt(
                None,
                None,
                "meta.db belongs to another repository",
            ));
        }
        let tx = db
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = record_observation_tx(&tx, remote, state)?;
        tx.commit()?;
        Ok(changed)
    }

    pub fn seen_ref_aliases(
        &self,
        name: &RefName,
        matches: impl Fn(&str) -> bool,
    ) -> Result<Vec<SeenRef>> {
        let db = self.db();
        let mut stmt = db.conn().prepare_cached(
            "SELECT remote, snapshot, version, fence FROM remote_refs WHERE ref_name = ?1 ORDER BY version DESC"
        )?;
        let mut rows = stmt.query([name.as_str()])?;
        let mut seen = Vec::new();
        while let Some(row) = rows.next()? {
            if matches(&row.get::<_, String>(0)?) {
                seen.push(SeenRef {
                    snapshot: blob_id(&row.get::<_, Vec<u8>>(1)?)?,
                    version: row.get::<_, i64>(2)? as u64,
                    fence: row.get::<_, i64>(3)? as u64,
                });
            }
        }
        Ok(seen)
    }

    /// Remember a ref state seen on `remote`. Never moves backwards: a
    /// lower version than the one recorded is ignored. The held fence is
    /// left as it is (0 for a ref first seen now).
    pub fn record_remote_ref(
        &self,
        remote: &str,
        name: &RefName,
        snapshot: ObjectId,
        version: u64,
    ) -> Result<()> {
        self.write_db(|tx| {
            check_same_version(tx, remote, name, snapshot, version)?;
            tx.execute(
                "INSERT INTO remote_refs(remote, ref_name, snapshot, version, fence)
                 VALUES (?1, ?2, ?3, ?4, 0)
                 ON CONFLICT(remote, ref_name) DO UPDATE
                   SET snapshot = ?3, version = ?4 WHERE version <= ?4",
                params![
                    remote,
                    name.as_str(),
                    snapshot.as_bytes().as_slice(),
                    version as i64
                ],
            )?;
            Ok(())
        })
    }

    /// Set the fence this machine holds for `name` on `remote`, with the
    /// ref state that came with it (a claim, or giving the ref up).
    pub fn hold_fence(&self, remote: &str, name: &RefName, seen: SeenRef) -> Result<()> {
        self.write_db(|tx| {
            check_same_version(tx, remote, name, seen.snapshot, seen.version)?;
            tx.execute(
                "INSERT INTO remote_refs(remote, ref_name, snapshot, version, fence)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(remote, ref_name) DO UPDATE
                   SET snapshot = ?3, version = ?4, fence = MAX(fence,?5) WHERE version <= ?4",
                params![
                    remote,
                    name.as_str(),
                    seen.snapshot.as_bytes().as_slice(),
                    seen.version as i64,
                    seen.fence as i64
                ],
            )?;
            Ok(())
        })
    }

    /// Set one `meta` row (for example `remote_gc_ms:<remote>`), under
    /// the store lock like the other index writes.
    pub fn set_meta(&self, key: &str, value: &[u8]) -> Result<()> {
        self.write_db(|tx| {
            tx.execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                params![key, value],
            )?;
            Ok(())
        })
    }

    /// The side ref this machine's snapshots of `name` go to while another
    /// machine owns it, if one was started.
    pub fn active_side_ref(&self, name: &RefName) -> Result<Option<RefName>> {
        let db = self.db();
        let mut stmt = db
            .conn()
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?;
        let value: Option<Vec<u8>> = stmt
            .query_row([MetaChange::key(name)], |row| row.get(0))
            .optional()?;
        value
            .map(|bytes| {
                std::str::from_utf8(&bytes)
                    .ok()
                    .and_then(|text| RefName::parse(text).ok())
                    .ok_or_else(|| {
                        StoreError::corrupt(None, None, "meta active_side_ref is not a ref name")
                    })
            })
            .transpose()
    }

    /// Delete one local ref. Returns whether it existed. Any
    /// `active_side_ref` bookkeeping naming it (or naming a side ref
    /// for it) goes with it. Snapshot rows the ref headed stay until
    /// retention forgets them; nothing here deletes objects.
    pub fn delete_ref(&self, name: &RefName) -> Result<bool> {
        let hidden = hidden_ref_name(&self.crypto().keys, name);
        self.write_db(|tx| {
            let deleted = tx.execute(
                "DELETE FROM refs WHERE hidden = ?1",
                params![hidden.as_slice()],
            )? > 0;
            if deleted {
                // Bookkeeping that pointed at the deleted ref: another
                // ref's active side ref, and the deleted ref's own.
                tx.execute(
                    "DELETE FROM meta WHERE key LIKE 'active_side_ref:%' AND value = ?1",
                    params![name.as_str().as_bytes()],
                )?;
                tx.execute(
                    "DELETE FROM meta WHERE key = ?1",
                    params![MetaChange::key(name)],
                )?;
            }
            Ok(deleted)
        })
    }

    /// `<ref>@<machine>-<n>` with the smallest `n` not taken here and
    /// for which `taken` says no.
    pub fn free_side_ref(
        &self,
        name: &RefName,
        machine_name: &str,
        mut taken: impl FnMut(&RefName) -> Result<bool>,
    ) -> Result<RefName> {
        for n in 1..=u32::MAX {
            let side = name.side(machine_name, n);
            let here = self.db().read_ref(&side, self.crypto())?;
            if here.is_none() && !taken(&side)? {
                return Ok(side);
            }
        }
        Err(StoreError::Limit("no free side ref name".to_owned()))
    }

    /// Run `write` in one immediate transaction on a fresh connection,
    /// under the store lock. Never call it while a [`crate::WriteTxn`] of
    /// this store is open: both take the lock.
    pub(crate) fn write_db<T>(
        &self,
        write: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.db().check_writable()?;
        let lock = StoreLock::acquire(&self.dirs().lock_file(), LOCK_TIMEOUT)?;
        self.write_under_lock(&lock, write)
    }

    pub(crate) fn write_under_lock<T>(
        &self,
        _lock: &StoreLock,
        write: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut db = MetaDb::open(&self.dirs().meta_db())?;
        db.check_writable()?;
        let tx = db
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = write(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    /// Index packs that arrived without a key (`indexed = 0`): open each
    /// footer, record its objects, and a row for each snapshot in it.
    /// Returns how many packs were indexed. Packs that don't open are left
    /// as they are, for `verify` to report.
    pub(crate) fn catch_up(&self) -> Result<usize> {
        if self.db().is_read_only() || pending_packs(&self.db())?.is_empty() {
            return Ok(0);
        }
        let _lock = StoreLock::acquire(&self.dirs().lock_file(), LOCK_TIMEOUT)?;
        let mut db = MetaDb::open(&self.dirs().meta_db())?;
        let pending = pending_packs(&db)?;
        let mut indexed = 0;
        for batch in pending.chunks(CATCH_UP_BATCH) {
            let tx = db
                .conn_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for pack in batch {
                let reader =
                    match PackReader::open(&self.dirs().pack_path(pack), self.crypto().clone()) {
                        Ok(reader) => reader,
                        Err(error) => {
                            tracing::warn!(%pack, %error, "received pack left unindexed");
                            continue;
                        }
                    };
                index_pack(&tx, pack, &reader)?;
                indexed += 1;
            }
            tx.commit()?;
        }
        Ok(indexed)
    }
}

fn pending_packs(db: &MetaDb) -> Result<Vec<PackId>> {
    let mut stmt = db
        .conn()
        .prepare_cached("SELECT pack_id FROM packs WHERE indexed = 0 ORDER BY pack_id")?;
    let rows = stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))?;
    rows.map(|row| {
        Ok(PackId(row?.try_into().map_err(|_| {
            StoreError::corrupt(None, None, "packs row has a bad pack id")
        })?))
    })
    .collect()
}

/// Object rows for every entry, snapshot rows for every snapshot (read
/// and checked against its id), then mark the pack indexed.
fn index_pack(tx: &Transaction<'_>, pack: &PackId, reader: &PackReader) -> Result<()> {
    let mut object_row = tx.prepare_cached(
        "INSERT OR IGNORE INTO objects(id, pack_id, kind, pack_offset, stored_len)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    let mut snapshot_row = tx.prepare_cached(
        "INSERT OR IGNORE INTO snapshots(id, root, first_parent, log_parent, created_at_ms,
           machine_name, message, method)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    for entry in reader.entries() {
        object_row.execute(params![
            entry.id.as_bytes().as_slice(),
            pack.0.as_slice(),
            entry.kind as u8,
            entry.offset as i64,
            entry.stored_len
        ])?;
        if entry.kind == ObjectKind::Snapshot {
            let snapshot = Snapshot::decode(&reader.read(entry)?)?;
            snapshot_row.execute(params![
                entry.id.as_bytes().as_slice(),
                snapshot.root.as_bytes().as_slice(),
                snapshot.parents.first().map(|id| id.as_bytes().to_vec()),
                snapshot.parents.first().map(|id| id.as_bytes().to_vec()),
                snapshot.created_at_ms as i64,
                snapshot.machine_name,
                snapshot.message,
                snapshot.method as u8
            ])?;
        }
    }
    tx.execute(
        "UPDATE packs SET indexed = 1 WHERE pack_id = ?1",
        [pack.0.as_slice()],
    )?;
    Ok(())
}

fn record_observation_tx(
    tx: &Transaction<'_>,
    remote: &str,
    state: &crate::RefState,
) -> Result<bool> {
    let key = observation_key(remote, &state.name);
    let prior: Option<Vec<u8>> = tx
        .query_row("SELECT value FROM meta WHERE key=?1", [&key], |r| r.get(0))
        .optional()?;
    let observed = ObservedRef {
        version: state.version,
        fence: state.fence,
        snapshot: state.snapshot.to_string(),
        observed_at_ms: crate::store::now_ms(),
    };
    if let Some(bytes) = prior {
        let prior = decode_observed(&bytes)?;
        if observed.version == prior.version
            && observed.fence == prior.fence
            && observed.snapshot == prior.snapshot
        {
            return Ok(false);
        }
        if observed.version <= prior.version || observed.fence < prior.fence {
            return Err(StoreError::corrupt(
                None,
                None,
                "remote ref disagrees with an authenticated observation",
            ));
        }
    }
    let bytes = serde_json::to_vec(&observed).map_err(std::io::Error::other)?;
    tx.execute(
        "INSERT INTO meta(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        params![key, bytes],
    )?;
    Ok(true)
}

fn insert_remote_packs(tx: &Transaction<'_>, remote: &str, packs: &[IndexedPack]) -> Result<()> {
    let mut pack_row = tx.prepare_cached(
        "INSERT OR REPLACE INTO remote_packs(remote, pack_id, size, is_tree) VALUES (?1, ?2, ?3, ?4)",
    )?;
    let mut object_row = tx.prepare_cached(
        "INSERT OR IGNORE INTO remote_index(remote, id, pack_id, kind, pack_offset, stored_len)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for pack in packs {
        pack_row.execute(params![
            remote,
            pack.info.id.0.as_slice(),
            pack.info.size as i64,
            pack.info.is_tree
        ])?;
        for entry in &pack.entries {
            object_row.execute(params![
                remote,
                entry.id.as_bytes().as_slice(),
                pack.info.id.0.as_slice(),
                entry.kind as u8,
                entry.offset as i64,
                entry.stored_len
            ])?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tidepack_chunk::ChunkParams;
    use tidepack_testkit::TestEnv;

    fn test_store() -> (TestEnv, Store) {
        let env = TestEnv::new();
        let identity = age::pq::Identity::generate();
        let store = Store::init(
            &env.paths(),
            crate::store::InitParams {
                workspace_name: "shop-api".to_owned(),
                chunk: ChunkParams::default(),
                recipients: vec![Box::new(identity.to_public())],
            },
        )
        .unwrap();
        (env, store)
    }

    fn state(name: &str, version: u64, fence: u64, seed: u8) -> crate::RefState {
        crate::RefState {
            name: RefName::parse(name).unwrap(),
            snapshot: ObjectId::from_bytes([seed; 32]),
            version,
            fence,
            owner: None,
            owner_name: None,
            lease_ms: 0,
        }
    }

    #[test]
    fn record_observation_is_monotonic_per_ref() {
        let (_env, store) = test_store();
        let main = state("main", 2, 1, 7);
        // A later observation arriving first is recorded; replaying it
        // changes nothing, and an older or same-version-different one
        // is refused. Refs are independent.
        assert!(store.record_observation("remote", &main).unwrap());
        assert!(!store.record_observation("remote", &main).unwrap());
        assert!(
            store
                .record_observation("remote", &state("main", 1, 1, 7))
                .is_err()
        );
        assert!(
            store
                .record_observation("remote", &state("main", 2, 1, 9))
                .is_err()
        );
        assert!(
            store
                .record_observation("remote", &state("fork/x", 1, 0, 3))
                .unwrap()
        );

        // Observations never advance the sync knowledge the secret
        // scan and held fences read.
        let observed = store
            .observed_ref("remote", &RefName::parse("main").unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(observed.version, 2);
        assert!(
            observed.observed_at_ms > 0,
            "observation carries no timestamp"
        );
        assert!(
            store
                .seen_remote_ref("remote", &RefName::parse("main").unwrap())
                .unwrap()
                .is_none()
        );

        // The full-listing writer still refuses an omitted ref.
        assert!(
            store
                .record_observations("remote", &[state("main", 3, 2, 8)])
                .is_err()
        );
        assert!(
            store
                .record_observations(
                    "remote",
                    &[state("main", 3, 2, 8), state("fork/x", 2, 1, 4)],
                )
                .is_ok()
        );
    }
}
