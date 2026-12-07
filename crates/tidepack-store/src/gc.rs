//! Garbage collection: forget snapshots by retention, mark what the
//! remaining snapshots reach, wait out a grace period, re-check, and
//! only then delete. The full rules are in `docs/formats/gc.md`.

use std::collections::{HashMap, HashSet};
use std::fs;

use rusqlite::params;
use tidepack_core::{Entry, ObjectId};

use crate::db::{SnapshotRow, blob_id};
use crate::error::{Result, StoreError};
use crate::lock::{LOCK_TIMEOUT, StoreLock};
use crate::pack::{PackId, PackReader};
use crate::storage::PackInfo;
use crate::store::{Store, now_ms};
use crate::writer::StoredEntry;

const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 86_400_000;
/// Repack rounds move at most this much live data between lock holds.
const REPACK_ROUND_BYTES: u64 = 256 * 1024 * 1024;
/// Sweep batches delete at most this many object rows per transaction.
const SWEEP_BATCH_OBJECTS: u64 = 1_000;
/// A local sweep's outcome: deleted pack ids, bytes freed, and the
/// candidates still waiting (pack id and its mark time).
type LocalSweepOutcome = (Vec<PackId>, u64, Vec<(PackId, i64)>);

/// Packs smaller than this are repacked when partly dead.
const SMALL_PACK: u64 = 4 * 1024 * 1024;

/// One retention prune's work list: rows to forget, and kept rows
/// whose `log_parent` must be rewired past a forgotten ancestor.
type PrunePlan = (Vec<ObjectId>, Vec<(ObjectId, Option<ObjectId>)>);

/// How many snapshots to keep per ref, and the time buckets they span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub keep_last: u32,
    pub keep_hourly: u32,
    pub keep_daily: u32,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            keep_last: 50,
            keep_hourly: 48,
            keep_daily: 30,
        }
    }
}

/// The snapshots to keep: every ref head, the newest `keep_last` on each
/// ref's log chain, the newest in each of the last `keep_hourly` hours
/// and `keep_daily` days on each chain, and everything in `remote_kept`
/// (snapshots remotes are known to hold). Pure: rows in, keep set out.
pub fn retention_keep(
    rows: &[SnapshotRow],
    heads: &HashSet<ObjectId>,
    remote_kept: &HashSet<ObjectId>,
    policy: &RetentionPolicy,
    now_ms: u64,
) -> HashSet<ObjectId> {
    let by_id: HashMap<ObjectId, &SnapshotRow> = rows.iter().map(|row| (row.id, row)).collect();
    let mut keep: HashSet<ObjectId> = HashSet::new();
    for id in remote_kept {
        if by_id.contains_key(id) {
            keep.insert(*id);
        }
    }
    for head in heads {
        if !by_id.contains_key(head) {
            continue;
        }
        keep.insert(*head);
        // This ref's log chain, newest first.
        let mut chain: Vec<ObjectId> = Vec::new();
        let mut seen: HashSet<ObjectId> = HashSet::new();
        let mut current = Some(*head);
        while let Some(id) = current {
            if !seen.insert(id) || !by_id.contains_key(&id) {
                break;
            }
            chain.push(id);
            current = by_id.get(&id).and_then(|row| row.log_parent);
        }
        for id in chain.iter().take(policy.keep_last as usize) {
            keep.insert(*id);
        }
        if policy.keep_hourly > 0 {
            let window_start = now_ms.saturating_sub(u64::from(policy.keep_hourly) * HOUR_MS);
            let mut newest: HashMap<u64, (u64, ObjectId)> = HashMap::new();
            for id in &chain {
                let created = by_id[id].created_at_ms;
                if created < window_start {
                    continue;
                }
                let bucket = newest.entry(created / HOUR_MS).or_insert((0, *id));
                if created >= bucket.0 {
                    *bucket = (created, *id);
                }
            }
            keep.extend(newest.into_values().map(|(_, id)| id));
        }
        if policy.keep_daily > 0 {
            let window_start = now_ms.saturating_sub(u64::from(policy.keep_daily) * DAY_MS);
            let mut newest: HashMap<u64, (u64, ObjectId)> = HashMap::new();
            for id in &chain {
                let created = by_id[id].created_at_ms;
                if created < window_start {
                    continue;
                }
                let bucket = newest.entry(created / DAY_MS).or_insert((0, *id));
                if created >= bucket.0 {
                    *bucket = (created, *id);
                }
            }
            keep.extend(newest.into_values().map(|(_, id)| id));
        }
    }
    keep
}

/// Forget snapshots retention does not keep: delete their rows and
/// rewire each kept child's `log_parent` to its nearest kept ancestor.
/// Snapshot objects stay until a sweep removes their packs. Returns how
/// many rows were forgotten (or would be, for a dry run).
pub fn prune_retention(
    store: &Store,
    policy: &RetentionPolicy,
    now_ms: u64,
    dry_run: bool,
) -> Result<usize> {
    // The keep-set is computed from heads/rows read here; for a real
    // (non-dry) run it is recomputed again inside the write
    // transaction below, under the store lock, so a ref that moved
    // to an old snapshot meanwhile cannot lose its row to a stale
    // forgotten list.
    let compute_forgotten = |store: &Store| -> Result<PrunePlan> {
        let rows = store.db().snapshot_rows_all()?;
        let remote_kept: HashSet<ObjectId> =
            store.db().remote_ref_snapshots()?.into_iter().collect();
        let heads: HashSet<ObjectId> = {
            let db = store.db();
            let refs = db.list_refs(store.crypto())?;
            refs.into_iter().map(|state| state.snapshot).collect()
        };
        let keep = retention_keep(&rows, &heads, &remote_kept, policy, now_ms);
        let forgotten: Vec<ObjectId> = rows
            .iter()
            .map(|row| row.id)
            .filter(|id| !keep.contains(id))
            .collect();
        let by_id: HashMap<ObjectId, &SnapshotRow> = rows.iter().map(|row| (row.id, row)).collect();
        // Kept rows whose log_parent pointed at a forgotten snapshot
        // get their nearest kept ancestor instead.
        let mut rewires: Vec<(ObjectId, Option<ObjectId>)> = Vec::new();
        for row in &rows {
            if !keep.contains(&row.id) {
                continue;
            }
            let mut ancestor = row.log_parent;
            let mut guard = 0usize;
            while let Some(id) = ancestor {
                if keep.contains(&id) {
                    break;
                }
                guard += 1;
                if guard > rows.len() {
                    ancestor = None;
                    break;
                }
                ancestor = by_id.get(&id).and_then(|parent| parent.log_parent);
            }
            if ancestor != row.log_parent {
                rewires.push((row.id, ancestor));
            }
        }
        Ok((forgotten, rewires))
    };
    if dry_run {
        let (forgotten, _) = compute_forgotten(store)?;
        return Ok(forgotten.len());
    }
    store.write_db(|tx| {
        let (forgotten, rewires) = compute_forgotten(store)?;
        let mut delete = tx.prepare_cached("DELETE FROM snapshots WHERE id = ?1")?;
        for id in &forgotten {
            delete.execute(params![id.as_bytes().as_slice()])?;
        }
        let mut update = tx.prepare_cached("UPDATE snapshots SET log_parent = ?1 WHERE id = ?2")?;
        for (id, parent) in &rewires {
            update.execute(params![
                parent.map(|p| p.as_bytes().to_vec()),
                id.as_bytes().as_slice()
            ])?;
        }
        Ok(forgotten.len())
    })
}

/// Everything reachable from every snapshot row: the snapshot objects,
/// their root and sessions trees, and every chunk under them.
pub fn mark_live(store: &Store) -> Result<HashSet<ObjectId>> {
    let rows = store.db().snapshot_rows_all()?;
    let mut live: HashSet<ObjectId> = HashSet::new();
    let mut stack: Vec<ObjectId> = Vec::new();
    for row in &rows {
        live.insert(row.id);

        // Propagate: a snapshot that cannot be read here might carry a
        // sessions tree whose packs would otherwise mark as dead and
        // be swept while still recoverable.
        let snapshot = store.get_snapshot(&row.id)?;
        if snapshot.root != row.root {
            return Err(StoreError::corrupt(
                None,
                Some(row.id),
                "snapshot index root mismatch; rebuild the index",
            ));
        }
        stack.push(snapshot.root);
        if let Some(sessions) = snapshot.sessions {
            stack.push(sessions);
        }
    }
    let mut seen_trees: HashSet<ObjectId> = HashSet::new();
    while let Some(tree_id) = stack.pop() {
        if !seen_trees.insert(tree_id) {
            continue;
        }
        live.insert(tree_id);
        let tree = store.get_tree(&tree_id)?;
        for entry in tree.entries() {
            match entry {
                Entry::Dir { tree, .. } => stack.push(*tree),
                Entry::File { chunks, .. } => {
                    live.extend(chunks.iter().copied());
                }
                Entry::Symlink { .. } => {}
            }
        }
    }
    Ok(live)
}

/// One pack's live and total entry bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackGcStat {
    pub info: PackInfo,
    pub total_bytes: u64,
    pub live_bytes: u64,
    pub objects: usize,
}

/// Per-pack live/total bytes for the current index.
pub fn pack_stats(store: &Store, live: &HashSet<ObjectId>) -> Result<Vec<PackGcStat>> {
    let packs = store.db().pack_rows()?;
    let objects = store.db().all_objects()?;
    let mut by_pack: HashMap<PackId, (u64, u64, usize)> = HashMap::new();
    for (id, pack, len) in &objects {
        let entry = by_pack.entry(*pack).or_default();
        entry.0 += u64::from(*len);
        entry.2 += 1;
        if live.contains(id) {
            entry.1 += u64::from(*len);
        }
    }
    Ok(packs
        .into_iter()
        .map(|info| {
            let (total, live_bytes, objects) = by_pack.get(&info.id).copied().unwrap_or_default();
            PackGcStat {
                info,
                total_bytes: total,
                live_bytes,
                objects,
            }
        })
        .collect())
}

/// Refresh `gc_candidates` from a mark: insert packs that are fully
/// dead, remove packs that are live again (or gone). Returns the
/// candidate list afterwards, unless `dry_run`, when nothing is written
/// and the existing candidates are returned.
fn update_candidates(
    store: &Store,
    stats: &[PackGcStat],
    now_ms: u64,
    dry_run: bool,
) -> Result<Vec<(PackId, i64)>> {
    if dry_run {
        return store.db().gc_candidates();
    }
    let known: HashSet<PackId> = stats.iter().map(|stat| stat.info.id).collect();
    let dead: Vec<PackId> = stats
        .iter()
        .filter(|stat| stat.live_bytes == 0)
        .map(|stat| stat.info.id)
        .collect();
    let live_or_gone: Vec<PackId> = store
        .db()
        .gc_candidates()?
        .into_iter()
        .map(|(pack, _)| pack)
        .filter(|pack| {
            !known.contains(pack)
                || stats
                    .iter()
                    .find(|stat| stat.info.id == *pack)
                    .is_some_and(|stat| stat.live_bytes > 0)
        })
        .collect();
    store.write_db(|tx| {
        let mut insert = tx.prepare_cached(
            "INSERT OR IGNORE INTO gc_candidates(pack_id, marked_ms) VALUES (?1, ?2)",
        )?;
        for pack in &dead {
            insert.execute(params![pack.0.as_slice(), now_ms as i64])?;
        }
        let mut delete = tx.prepare_cached("DELETE FROM gc_candidates WHERE pack_id = ?1")?;
        for pack in &live_or_gone {
            delete.execute(params![pack.0.as_slice()])?;
        }
        Ok(())
    })?;
    store.db().gc_candidates()
}

/// Copy the live entries of partly-dead packs into new packs (stored
/// bytes move as they are; nothing is decrypted). Returns packs moved.
fn repack_packs(store: &Store, stats: &[PackGcStat], live: &HashSet<ObjectId>) -> Result<usize> {
    let mut selected: Vec<&PackGcStat> = stats
        .iter()
        .filter(|stat| {
            stat.live_bytes > 0
                && (stat.live_bytes * 2 < stat.total_bytes || stat.info.size < SMALL_PACK)
        })
        .collect();
    selected.sort_by_key(|stat| stat.info.id);
    let mut repacked = 0usize;
    let mut round: Vec<&PackGcStat> = Vec::new();
    let mut round_bytes: u64 = 0;
    let flush = |round: &Vec<&PackGcStat>| -> Result<usize> {
        if round.is_empty() {
            return Ok(0);
        }
        let txn = store.begin_write()?;
        for stat in round {
            let reader = PackReader::open(
                &store.dirs().pack_path(&stat.info.id),
                store.crypto().clone(),
            )?;
            for entry in reader.entries() {
                if live.contains(&entry.id) {
                    // Verify before relocating: stored bytes move
                    // as-is, so a corrupt object must fail the repack
                    // here rather than be propagated unchecked.
                    reader.read(entry)?;
                    let stored = reader.read_stored(entry)?;
                    txn.relocate(
                        StoredEntry {
                            id: entry.id,
                            kind: entry.kind,
                            stored,
                        },
                        stat.info.id,
                    )?;
                }
            }
        }
        txn.commit(crate::writer::CommitRequest::default())?;
        Ok(round.len())
    };
    for stat in selected {
        if !round.is_empty() && round_bytes + stat.live_bytes > REPACK_ROUND_BYTES {
            repacked += flush(&round)?;
            round.clear();
            round_bytes = 0;
        }
        round_bytes += stat.live_bytes;
        round.push(stat);
    }
    repacked += flush(&round)?;
    Ok(repacked)
}

/// Delete eligible candidate packs: rows first (one transaction per
/// batch of at most [`SWEEP_BATCH_OBJECTS`] object rows), then files.
/// Returns (deleted pack ids, bytes freed, still-waiting candidates).
fn sweep_packs(
    store: &Store,
    candidates: &[(PackId, i64)],
    stats: &[PackGcStat],
    grace_ms: u64,
    now_ms: u64,
    dry_run: bool,
) -> Result<LocalSweepOutcome> {
    let leases = store.db().leases()?;
    // Any active upload lease blocks: a push that started after the
    // mark may already have seen this pack as present and skipped
    // uploading its objects. Re-checked under the store lock below.
    let active_lease = leases.iter().any(|lease| lease.expires_ms > now_ms);
    let by_pack: HashMap<PackId, &PackGcStat> =
        stats.iter().map(|stat| (stat.info.id, stat)).collect();
    let mut eligible: Vec<PackId> = Vec::new();
    let mut waiting: Vec<(PackId, i64)> = Vec::new();
    for (pack, marked) in candidates {
        let Some(stat) = by_pack.get(pack) else {
            continue;
        };
        if stat.live_bytes > 0 {
            continue;
        }
        if active_lease {
            waiting.push((*pack, *marked));
            continue;
        }
        if now_ms.saturating_sub(*marked as u64) < grace_ms {
            waiting.push((*pack, *marked));
            continue;
        }
        eligible.push(*pack);
    }
    if dry_run || eligible.is_empty() {
        return Ok((Vec::new(), 0, waiting));
    }
    // Group into batches of at most SWEEP_BATCH_OBJECTS object rows.
    let mut batches: Vec<Vec<PackId>> = Vec::new();
    let mut batch: Vec<PackId> = Vec::new();
    let mut batch_objects: u64 = 0;
    for pack in &eligible {
        let count = by_pack.get(pack).map_or(0, |stat| stat.objects) as u64;
        if !batch.is_empty() && batch_objects + count > SWEEP_BATCH_OBJECTS {
            batches.push(std::mem::take(&mut batch));
            batch_objects = 0;
        }
        batch_objects += count;
        batch.push(*pack);
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    let marked_by_pack: HashMap<PackId, i64> = candidates.iter().copied().collect();
    let mut deleted: Vec<PackId> = Vec::new();
    let mut freed: u64 = 0;
    for batch in &batches {
        let batch = batch.clone();
        // Re-check under the lock: write_db holds the store lock, so
        // no snap can commit (and dedupe-revive a chunk in a candidate
        // pack) and no push can acquire an upload lease between these
        // checks and the row deletes. The eligibility stats above are
        // only a prefilter; packs found live again or blocked by a
        // lease stay candidates for the next run.
        let lock = StoreLock::acquire(&store.dirs().lock_file(), LOCK_TIMEOUT)?;
        let (to_delete, kept): (Vec<PackId>, Vec<PackId>) = store.write_under_lock(&lock, |tx| {
            // A push holds its lease while it decides what is missing.
            // If it saw a candidate pack as present it will not upload
            // those objects again, so any active lease keeps the batch.
            let active_lease: bool = tx.query_row(
                "SELECT count(*) > 0 FROM leases WHERE expires_ms > ?1",
                [now_ms as i64],
                |row| row.get(0),
            )?;
            if active_lease {
                return Ok((Vec::new(), batch.clone()));
            }
            let live = mark_live(store)?;
            let mut to_delete = Vec::new();
            let mut kept = Vec::new();
            for pack in &batch {
                let eligible: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM gc_candidates WHERE pack_id=?1 AND marked_ms<=?2)",
                    params![pack.0.as_slice(), now_ms.saturating_sub(grace_ms) as i64], |row| row.get(0))?;
                if !eligible { kept.push(*pack); continue; }
                let mut stmt = tx.prepare_cached("SELECT id FROM objects WHERE pack_id = ?1")?;
                let ids: Vec<ObjectId> = stmt
                    .query_map(params![pack.0.as_slice()], |row| row.get::<_, Vec<u8>>(0))?
                    .map(|row| blob_id(&row?))
                    .collect::<Result<Vec<_>>>()?;
                drop(stmt);
                if ids.iter().any(|id| live.contains(id)) {
                    kept.push(*pack);
                    continue;
                }
                tx.execute(
                    "DELETE FROM objects WHERE pack_id = ?1",
                    params![pack.0.as_slice()],
                )?;
                tx.execute(
                    "DELETE FROM packs WHERE pack_id = ?1",
                    params![pack.0.as_slice()],
                )?;
                tx.execute(
                    "DELETE FROM gc_candidates WHERE pack_id = ?1",
                    params![pack.0.as_slice()],
                )?;
                to_delete.push(*pack);
            }
            if !to_delete.is_empty() {
                tx.execute("DELETE FROM stat_cache", [])?;
            }
            Ok((to_delete, kept))
        })?;
        for pack in kept {
            if let Some(marked) = marked_by_pack.get(&pack) {
                waiting.push((pack, *marked));
            }
        }
        // Rows are gone and committed; now the files may go. A crash
        // here leaves orphan files the next run removes. An unlink
        // failure likewise only leaks the file (the next run's orphan
        // sweep retries it) — keeping too much data cannot cause data
        // loss, so the sweep continues instead of aborting mid-batch.
        for pack in to_delete {
            let path = store.dirs().pack_path(&pack);
            let size = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            match fs::remove_file(&path) {
                Ok(()) => freed += size,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => freed += size,
                Err(error) => {
                    tracing::warn!(%error, pack = %pack, "could not unlink swept pack; the next gc removes it as an orphan");
                }
            }
            if let Ok(dir) = fs::File::open(store.dirs().pack_dir(&pack)) {
                let _ = dir.sync_all();
            }
            deleted.push(pack);
        }
    }
    Ok((deleted, freed, waiting))
}

/// Under the store lock: delete pack files with no index row, and empty
/// `tmp/`. No writer can be mid-commit while the lock is held.
fn sweep_orphans(store: &Store) -> Result<usize> {
    let _lock = StoreLock::acquire(&store.dirs().lock_file(), LOCK_TIMEOUT)?;
    let known: HashSet<PackId> = store
        .db()
        .pack_rows()?
        .into_iter()
        .map(|info| info.id)
        .collect();
    let mut removed = 0usize;
    for (name, path) in crate::verify::pack_files(&store.dirs().packs())? {
        let is_known = name.parse::<PackId>().is_ok_and(|id| known.contains(&id));
        if !is_known
            && store
                .db()
                .meta_get(&format!("quarantined_pack:{name}"))?
                .is_none()
        {
            fs::remove_file(&path)?;
            removed += 1;
            if let Some(dir) = path.parent()
                && let Ok(fd) = fs::File::open(dir)
            {
                let _ = fd.sync_all();
            }
        }
    }
    if let Ok(entries) = fs::read_dir(store.dirs().tmp()) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                fs::remove_dir_all(&path)?;
            } else {
                fs::remove_file(&path)?;
            }
            removed += 1;
        }
    }
    Ok(removed)
}

fn meta_db_size(store: &Store) -> u64 {
    fs::metadata(store.dirs().meta_db())
        .map(|m| m.len())
        .unwrap_or(0)
}

fn vacuum(store: &Store) -> Result<()> {
    let _lock = StoreLock::acquire(&store.dirs().lock_file(), LOCK_TIMEOUT)?;
    // On this connection, not a fresh one: incremental vacuum needs the
    // file to itself to truncate it.
    let mut db = store.db();
    // Checkpoint first so the main file holds the deletions, vacuum
    // the freelist away, then checkpoint again so the vacuum itself
    // (which writes through the WAL) lands in the main file.
    db.conn_mut()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    {
        // Consume every row: the pragma advances once per page freed, and
        // stopping after the first row would vacuum a single page.
        let mut stmt = db.conn_mut().prepare("PRAGMA incremental_vacuum;")?;
        let mut rows = stmt.query([])?;
        while rows.next()?.is_some() {}
    }
    db.conn_mut()
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")?;
    Ok(())
}

/// Options for one local gc run.
#[derive(Debug, Clone)]
pub struct GcOptions {
    pub retention: RetentionPolicy,
    pub grace_ms: u64,
    pub dry_run: bool,
    pub no_repack: bool,
    pub now_ms: u64,
}

impl Default for GcOptions {
    fn default() -> Self {
        Self {
            retention: RetentionPolicy::default(),
            grace_ms: 24 * HOUR_MS,
            dry_run: false,
            no_repack: false,
            now_ms: now_ms(),
        }
    }
}

/// What a local gc run did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcReport {
    pub forgotten: usize,
    pub packs_deleted: usize,
    pub packs_repacked: usize,
    pub bytes_freed: u64,
    /// Candidates still waiting (grace or a lease), with their mark times.
    pub waiting: Vec<(PackId, i64)>,
    pub meta_db_before: u64,
    pub meta_db_after: u64,
}

/// Run local garbage collection: retention, mark, repack, a fresh mark,
/// sweep under grace and lease checks, orphan cleanup, and SQLite
/// housekeeping. Ordering is the safety story: a pack is deleted only
/// when this run's fresh mark still finds it dead, its grace has
/// passed, and no upload lease is active.
pub fn run_gc(store: &Store, options: &GcOptions) -> Result<GcReport> {
    let now = options.now_ms;
    let meta_db_before = meta_db_size(store);
    let forgotten = prune_retention(store, &options.retention, now, options.dry_run)?;
    let live = mark_live(store)?;
    let stats = pack_stats(store, &live)?;
    let _ = update_candidates(store, &stats, now, options.dry_run)?;
    if options.dry_run {
        let waiting = store.db().gc_candidates()?;
        return Ok(GcReport {
            forgotten,
            packs_deleted: 0,
            packs_repacked: 0,
            bytes_freed: 0,
            waiting,
            meta_db_before,
            meta_db_after: meta_db_before,
        });
    }
    let repacked = if options.no_repack {
        0
    } else {
        repack_packs(store, &stats, &live)?
    };
    // Fresh mark after repacking: relocated packs are dead now, and a
    // snapshot taken meanwhile may have revived a candidate.
    let live = mark_live(store)?;
    let stats = pack_stats(store, &live)?;
    let _ = update_candidates(store, &stats, now, false)?;
    let candidates = store.db().gc_candidates()?;
    let (deleted, freed, waiting) =
        sweep_packs(store, &candidates, &stats, options.grace_ms, now, false)?;
    let _ = sweep_orphans(store)?;
    vacuum(store)?;
    Ok(GcReport {
        forgotten,
        packs_deleted: deleted.len(),
        packs_repacked: repacked,
        bytes_freed: freed,
        waiting,
        meta_db_before,
        meta_db_after: meta_db_size(store),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use tidepack_core::{
        CaptureMethod, Encode, Entry, ObjectId, ObjectKind, RefName, Snapshot, TreeBuilder,
    };
    use tidepack_testkit::TestEnv;

    use super::*;
    use crate::store::InitParams;
    use crate::writer::CommitRequest;

    const T0: u64 = 1_728_000_000_000;

    fn test_store(env: &TestEnv) -> Store {
        let identity = age::pq::Identity::generate();
        Store::init(
            &env.paths(),
            InitParams {
                workspace_name: "shop-api".to_owned(),
                chunk: tidepack_chunk::ChunkParams::default(),
                recipients: vec![Box::new(identity.to_public())],
            },
        )
        .unwrap()
    }

    fn main_ref() -> RefName {
        RefName::parse("main").unwrap()
    }

    /// Build and put the tree for `prefix` from (parts, content) files.
    fn build_tree(
        txn: &crate::writer::WriteTxn,
        files: &[(Vec<String>, Vec<u8>)],
        prefix: &[String],
        reachable: &mut HashSet<ObjectId>,
    ) -> ObjectId {
        let mut builder = TreeBuilder::new();
        type Files = Vec<(Vec<String>, Vec<u8>)>;
        let mut dirs: BTreeMap<String, Files> = BTreeMap::new();
        for (parts, content) in files {
            if !parts.starts_with(prefix) || parts.len() <= prefix.len() {
                continue;
            }
            let name = &parts[prefix.len()];
            if parts.len() == prefix.len() + 1 {
                let chunk = txn.put(ObjectKind::Chunk, content).unwrap();
                reachable.insert(chunk);
                builder
                    .add(Entry::File {
                        name: name.as_bytes().to_vec(),
                        perm: 0o644,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                        size: content.len() as u64,
                        chunks: vec![chunk],
                    })
                    .unwrap();
            } else {
                dirs.entry(name.clone())
                    .or_default()
                    .push((parts.clone(), content.clone()));
            }
        }
        for (name, inside) in dirs {
            let mut deeper = prefix.to_vec();
            deeper.push(name.clone());
            let tree = build_tree(txn, &inside, &deeper, reachable);
            builder
                .add(Entry::Dir {
                    name: name.as_bytes().to_vec(),
                    perm: 0o755,
                    tree,
                })
                .unwrap();
        }
        let bytes = builder.build().unwrap().encode();
        let id = txn.put(ObjectKind::Tree, &bytes).unwrap();
        reachable.insert(id);
        id
    }

    /// Commit one snapshot of `files` (path, content) on main. Returns
    /// the snapshot id and every object reachable from it.
    fn put_snapshot(
        store: &Store,
        files: &[(&str, Vec<u8>)],
        parent: Option<(ObjectId, u64)>,
        created_ms: u64,
        pack_target: u64,
    ) -> (ObjectId, HashSet<ObjectId>) {
        let owned: Vec<(Vec<String>, Vec<u8>)> = files
            .iter()
            .map(|(path, content)| {
                (
                    path.split('/').map(str::to_owned).collect(),
                    content.clone(),
                )
            })
            .collect();
        let txn = store
            .begin_write_with(crate::writer::WriteOptions {
                pack_target,
                ..crate::writer::WriteOptions::default()
            })
            .unwrap();
        let mut reachable: HashSet<ObjectId> = HashSet::new();
        let root = build_tree(&txn, &owned, &[], &mut reachable);
        let parents: Vec<ObjectId> = parent.map(|(id, _)| vec![id]).unwrap_or_default();
        let snapshot = Snapshot {
            root,
            parents: parents.clone(),
            created_at_ms: created_ms,
            method: CaptureMethod::Hook,
            machine_id: "machine-1".to_owned(),
            machine_name: "test".to_owned(),
            message: "test".to_owned(),
            workspace_path: b"/ws".to_vec(),
            sessions: None,
            tool_version: "test".to_owned(),
        };
        let bytes = snapshot.encode();
        let id = txn.put(ObjectKind::Snapshot, &bytes).unwrap();
        reachable.insert(id);
        let outcome = txn
            .commit(CommitRequest {
                snapshot: Some(SnapshotRow {
                    id,
                    root,
                    first_parent: parents.first().copied(),
                    log_parent: parents.first().copied(),
                    created_at_ms: created_ms,
                    machine_name: "test".to_owned(),
                    message: "test".to_owned(),
                    method: CaptureMethod::Hook,
                }),
                ref_update: Some(crate::writer::RefUpdate {
                    name: main_ref(),
                    expect_version: parent.map(|(_, version)| version),
                    new_snapshot: id,
                    ownership: None,
                }),
                ..CommitRequest::default()
            })
            .unwrap();
        assert!(matches!(
            outcome,
            crate::writer::CommitOutcome::Committed { .. }
        ));
        (id, reachable)
    }

    fn row(byte: u8, created_ms: u64, log_parent: Option<ObjectId>) -> SnapshotRow {
        let id = ObjectId::from_bytes([byte; 32]);
        SnapshotRow {
            id,
            root: id,
            first_parent: log_parent,
            log_parent,
            created_at_ms: created_ms,
            machine_name: "test".to_owned(),
            message: String::new(),
            method: CaptureMethod::Hook,
        }
    }

    #[test]
    fn retention_table() {
        let id = |byte: u8| ObjectId::from_bytes([byte; 32]);
        // Hourly buckets: newest per bucket inside the window wins.
        let heads: HashSet<ObjectId> = [id(1)].into_iter().collect();
        // Chain order is head-first via log_parent, so reverse the list:
        // Chain links: newest is id 1 at T0.
        let now = T0 + HOUR_MS / 2;
        let rows = vec![
            row(5, now - 100 * HOUR_MS, None),
            row(4, now - 5 * HOUR_MS / 2, Some(id(5))),
            row(3, now - 3 * HOUR_MS / 2, Some(id(4))),
            row(2, now - HOUR_MS / 2, Some(id(3))),
            row(1, now, Some(id(2))),
        ];
        let policy = RetentionPolicy {
            keep_last: 0,
            keep_hourly: 48,
            keep_daily: 0,
        };
        let keep = retention_keep(&rows, &heads, &HashSet::new(), &policy, now);
        // The newest hour bucket holds ids 1 and 2 -> newest (1) wins; id 3 alone in its
        // bucket; id 4 alone; id 5 is outside the 48h window.
        assert_eq!(keep, HashSet::from([id(1), id(3), id(4)]));

        // keep_last and the head rule.
        let policy = RetentionPolicy {
            keep_last: 2,
            keep_hourly: 0,
            keep_daily: 0,
        };
        let keep = retention_keep(&rows, &heads, &HashSet::new(), &policy, T0);
        assert_eq!(keep, HashSet::from([id(1), id(2)]));

        // Daily buckets inside a 2-day window, plus a remote-held row.
        let policy = RetentionPolicy {
            keep_last: 0,
            keep_hourly: 0,
            keep_daily: 2,
        };
        let mut remote_kept = HashSet::new();
        remote_kept.insert(id(5));
        let keep = retention_keep(&rows, &heads, &remote_kept, &policy, T0);
        assert!(keep.contains(&id(1)) && keep.contains(&id(5)), "{keep:?}");
        assert!(
            keep.contains(&id(3)),
            "previous day bucket newest: {keep:?}"
        );

        // A head is kept even with every budget at zero.
        let policy = RetentionPolicy {
            keep_last: 0,
            keep_hourly: 0,
            keep_daily: 0,
        };
        let keep = retention_keep(&rows, &heads, &HashSet::new(), &policy, T0);
        assert_eq!(keep, HashSet::from([id(1)]));
    }

    fn chain_of(env: &TestEnv, count: u64) -> (Store, Vec<ObjectId>) {
        let store = test_store(env);
        let mut ids = Vec::new();
        let mut parent: Option<(ObjectId, u64)> = None;
        for n in 0..count {
            let (id, _) = put_snapshot(
                &store,
                &[("a.txt", format!("version {n}\n").into_bytes())],
                parent,
                T0 + n * 1000,
                crate::pack::PACK_TARGET,
            );
            parent = Some((id, n + 1));
            ids.push(id);
        }
        (store, ids)
    }

    #[test]
    fn log_after_forget_is_continuous() {
        let env = TestEnv::new();
        let (store, ids) = chain_of(&env, 5);
        let policy = RetentionPolicy {
            keep_last: 2,
            keep_hourly: 0,
            keep_daily: 0,
        };
        let forgotten = prune_retention(&store, &policy, T0 + 10_000, false).unwrap();
        assert_eq!(forgotten, 3);
        let rows = store.db().snapshot_rows_all().unwrap();
        assert_eq!(rows.len(), 2);
        let by_id: HashMap<ObjectId, &SnapshotRow> = rows.iter().map(|row| (row.id, row)).collect();
        assert_eq!(by_id[&ids[4]].log_parent, Some(ids[3]));
        assert_eq!(by_id[&ids[3]].log_parent, None);
    }

    #[test]
    fn mark_finds_all_reachable() {
        let env = TestEnv::new();
        let store = test_store(&env);
        let mut parent: Option<(ObjectId, u64)> = None;
        let mut expected: Vec<HashSet<ObjectId>> = Vec::new();
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..5u64 {
            let files: Vec<(String, Vec<u8>)> = (0..3)
                .map(|f| {
                    let variant = next() % 3;
                    (
                        format!("dir/file{f}.txt"),
                        format!("round {round} variant {variant}\n").into_bytes(),
                    )
                })
                .collect();
            let refs: Vec<(&str, Vec<u8>)> =
                files.iter().map(|(p, c)| (p.as_str(), c.clone())).collect();
            let (id, reachable) = put_snapshot(
                &store,
                &refs,
                parent,
                T0 + round * 1000,
                crate::pack::PACK_TARGET,
            );
            parent = Some((id, round + 1));
            expected.push(reachable);
        }
        // Oracle: union of the reachable sets of the snapshots that
        // remain after forgetting down to the newest two.
        let policy = RetentionPolicy {
            keep_last: 2,
            keep_hourly: 0,
            keep_daily: 0,
        };
        prune_retention(&store, &policy, T0 + 100_000, false).unwrap();
        let want: HashSet<ObjectId> = expected[3..].iter().flatten().copied().collect();
        assert_eq!(mark_live(&store).unwrap(), want);
    }

    /// A snapshot object that cannot be read aborts the mark instead
    /// of silently dropping its sessions tree from the live set.
    #[test]
    fn mark_live_errors_when_a_snapshot_object_is_missing() {
        let env = TestEnv::new();
        let store = test_store(&env);
        let txn = store.begin_write().unwrap();
        let mut reachable: HashSet<ObjectId> = HashSet::new();
        let sessions_files: Vec<(Vec<String>, Vec<u8>)> =
            vec![(vec!["s1.jsonl".to_owned()], b"transcript\n".to_vec())];
        let sessions = build_tree(&txn, &sessions_files, &[], &mut reachable);
        let root_files: Vec<(Vec<String>, Vec<u8>)> =
            vec![(vec!["a.txt".to_owned()], b"hello\n".to_vec())];
        let root = build_tree(&txn, &root_files, &[], &mut reachable);
        let snapshot = Snapshot {
            root,
            parents: vec![],
            created_at_ms: T0,
            method: CaptureMethod::Hook,
            machine_id: "machine-1".to_owned(),
            machine_name: "test".to_owned(),
            message: "test".to_owned(),
            workspace_path: b"/ws".to_vec(),
            sessions: Some(sessions),
            tool_version: "test".to_owned(),
        };
        let bytes = snapshot.encode();
        let id = txn.put(ObjectKind::Snapshot, &bytes).unwrap();
        txn.commit(CommitRequest {
            snapshot: Some(SnapshotRow {
                id,
                root,
                first_parent: None,
                log_parent: None,
                created_at_ms: T0,
                machine_name: "test".to_owned(),
                message: "test".to_owned(),
                method: CaptureMethod::Hook,
            }),
            ref_update: Some(crate::writer::RefUpdate {
                name: main_ref(),
                expect_version: None,
                new_snapshot: id,
                ownership: None,
            }),
            ..CommitRequest::default()
        })
        .unwrap();
        // The snapshot object vanishes from the index (damaged store):
        // marking must fail rather than mark the sessions tree dead.
        store
            .write_db(|tx| {
                tx.execute(
                    "DELETE FROM objects WHERE id = ?1",
                    rusqlite::params![id.as_bytes().as_slice()],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(mark_live(&store).is_err());
    }

    /// Two snapshots where the first's unique chunk is dead after the
    /// second; returns (store, dead chunk id, dead pack id).
    fn dead_pack_setup(env: &TestEnv) -> (Store, ObjectId, PackId) {
        let store = test_store(env);
        let dead_content = b"only in the first snapshot\n".to_vec();
        let (first, _) = put_snapshot(
            &store,
            &[("a.txt", dead_content.clone())],
            None,
            T0,
            crate::pack::PACK_TARGET,
        );
        let _ = first;
        put_snapshot(
            &store,
            &[("a.txt", b"replacement\n".to_vec())],
            Some((first, 1)),
            T0 + 1000,
            crate::pack::PACK_TARGET,
        );
        let chunk = store.crypto().keys.id_key().for_chunk(&dead_content);
        let pack = store.db().lookup(&chunk).unwrap().unwrap().pack_id;
        (store, chunk, pack)
    }

    fn gc_options(grace_ms: u64, now: u64) -> GcOptions {
        GcOptions {
            retention: RetentionPolicy {
                keep_last: 1,
                keep_hourly: 0,
                keep_daily: 0,
            },
            grace_ms,
            dry_run: false,
            no_repack: false,
            now_ms: now,
        }
    }

    fn insert_lease(store: &Store, id: &str, created_ms: u64, expires_ms: u64) {
        let db = store.db();
        db.conn()
            .execute(
                "INSERT INTO leases(lease_id, holder, created_ms, expires_ms) VALUES (?1, 'test', ?2, ?3)",
                params![id, created_ms as i64, expires_ms as i64],
            )
            .unwrap();
    }

    #[test]
    fn sweep_waits_for_grace() {
        let env = TestEnv::new();
        let (store, _chunk, pack) = dead_pack_setup(&env);
        let report = run_gc(&store, &gc_options(HOUR_MS, T0 + 2000)).unwrap();
        assert_eq!(report.packs_deleted, 0);
        assert!(store.dirs().pack_path(&pack).exists());
        let candidates = store.db().gc_candidates().unwrap();
        assert!(
            candidates.iter().any(|(id, _)| *id == pack),
            "{candidates:?}"
        );
    }

    #[test]
    fn sweep_blocked_by_old_lease() {
        let env = TestEnv::new();
        let (store, _chunk, pack) = dead_pack_setup(&env);
        // Mark first (grace blocks deletion), then take a lease that
        // started before the mark.
        run_gc(&store, &gc_options(HOUR_MS, T0 + 2000)).unwrap();
        let marked = store
            .db()
            .gc_candidates()
            .unwrap()
            .into_iter()
            .find(|(id, _)| *id == pack)
            .map(|(_, at)| at)
            .unwrap();
        insert_lease(&store, "lease-old", (marked - 100) as u64, T0 + 10_000_000);
        let report = run_gc(&store, &gc_options(0, T0 + 3000)).unwrap();
        assert_eq!(report.packs_deleted, 0);
        assert!(store.dirs().pack_path(&pack).exists());
    }

    #[test]
    fn sweep_blocked_by_new_lease() {
        let env = TestEnv::new();
        let (store, _chunk, pack) = dead_pack_setup(&env);
        run_gc(&store, &gc_options(HOUR_MS, T0 + 2000)).unwrap();
        let marked = store
            .db()
            .gc_candidates()
            .unwrap()
            .into_iter()
            .find(|(id, _)| *id == pack)
            .map(|(_, at)| at)
            .unwrap();
        // A push that starts after the mark can still have seen this
        // pack as present and skipped uploading its objects.
        insert_lease(&store, "lease-new", (marked + 5) as u64, T0 + 10_000_000);
        let report = run_gc(&store, &gc_options(0, T0 + 3000)).unwrap();
        assert_eq!(report.packs_deleted, 0);
        assert!(report.waiting.iter().any(|(id, _)| *id == pack));
        assert!(store.dirs().pack_path(&pack).exists());
    }

    #[test]
    fn sweep_deletes_rows_then_file() {
        let env = TestEnv::new();
        let (store, chunk, pack) = dead_pack_setup(&env);
        run_gc(&store, &gc_options(0, T0 + 2000)).unwrap();
        assert!(store.db().lookup(&chunk).unwrap().is_none());
        assert!(
            store
                .db()
                .pack_rows()
                .unwrap()
                .iter()
                .all(|info| info.id != pack)
        );
        assert!(
            store
                .db()
                .gc_candidates()
                .unwrap()
                .iter()
                .all(|(id, _)| *id != pack)
        );
        assert!(!store.dirs().pack_path(&pack).exists());
    }

    #[test]
    fn candidate_revived_by_new_snapshot() {
        let env = TestEnv::new();
        let (store, chunk, pack) = dead_pack_setup(&env);
        run_gc(&store, &gc_options(HOUR_MS, T0 + 2000)).unwrap();
        // A new snapshot references the dead chunk again.
        let head = store
            .db()
            .read_ref(&main_ref(), store.crypto())
            .unwrap()
            .unwrap();
        put_snapshot(
            &store,
            &[("a.txt", b"only in the first snapshot\n".to_vec())],
            Some((head.snapshot, head.version)),
            T0 + 3000,
            crate::pack::PACK_TARGET,
        );
        let report = run_gc(&store, &gc_options(0, T0 + 4000)).unwrap();
        let _ = report;
        assert!(store.get(&chunk).is_ok());
        assert!(store.db().lookup(&chunk).unwrap().is_some());
        assert!(
            store
                .db()
                .gc_candidates()
                .unwrap()
                .iter()
                .all(|(id, _)| *id != pack)
        );
    }

    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    fn pack_bytes_on_disk(store: &Store) -> u64 {
        let mut total = 0u64;
        let mut stack = vec![store.dirs().packs()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    total += fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                }
            }
        }
        total
    }

    #[test]
    fn repack_keeps_every_live_object() {
        let env = TestEnv::new();
        let store = test_store(&env);
        let big_a = noise(1, 8192);
        let big_b = noise(2, 8192);
        let big_c = noise(3, 8192);
        let (first, _) = put_snapshot(
            &store,
            &[("a.bin", big_a.clone()), ("b.bin", big_b.clone())],
            None,
            T0,
            4096,
        );
        let (second, _) = put_snapshot(
            &store,
            &[("a.bin", big_a.clone()), ("b.bin", big_c.clone())],
            Some((first, 1)),
            T0 + 1000,
            4096,
        );
        let before = pack_bytes_on_disk(&store);
        let report = run_gc(&store, &gc_options(0, T0 + 2000)).unwrap();
        assert!(report.packs_repacked >= 1, "{report:?}");
        // Every live object still reads back and checks out.
        let snapshot = store.get_snapshot(&second).unwrap();
        let tree = store.get_tree(&snapshot.root).unwrap();
        let mut names: Vec<String> = Vec::new();
        for entry in tree.entries() {
            if let Entry::File { name, chunks, .. } = entry {
                names.push(String::from_utf8_lossy(name).into_owned());
                for chunk in chunks {
                    assert!(store.get(chunk).is_ok(), "live chunk {chunk} unreadable");
                }
            }
        }
        assert_eq!(names, ["a.bin", "b.bin"]);
        let verify =
            crate::verify::verify(&store, crate::verify::VerifyOptions::default()).unwrap();
        assert!(verify.is_ok(), "{verify:?}");
        assert!(
            pack_bytes_on_disk(&store) < before,
            "dead bytes should be gone"
        );
    }

    #[test]
    fn orphans_removed_under_lock() {
        let env = TestEnv::new();
        let store = test_store(&env);
        let fake = PackId([9u8; 32]);
        let pack_path = store.dirs().pack_path(&fake);
        fs::create_dir_all(pack_path.parent().unwrap()).unwrap();
        fs::write(&pack_path, b"not a real pack").unwrap();
        let tmp_file = store.dirs().tmp().join("leftover.tmp");
        fs::create_dir_all(store.dirs().tmp()).unwrap();
        fs::write(&tmp_file, b"stale").unwrap();
        run_gc(&store, &gc_options(0, T0)).unwrap();
        assert!(!pack_path.exists());
        assert!(!tmp_file.exists());
    }

    #[test]
    fn stat_cache_cleared_after_delete() {
        let env = TestEnv::new();
        let store = test_store(&env);
        let content = b"cached file\n".to_vec();
        let (first, _) = put_snapshot(
            &store,
            &[("a.txt", content.clone())],
            None,
            T0,
            crate::pack::PACK_TARGET,
        );
        // A stat-cache row naming the soon-dead chunk.
        let chunk = store.crypto().keys.id_key().for_chunk(&content);
        let txn = store.begin_write().unwrap();
        txn.commit(CommitRequest {
            stat_cache: vec![crate::db::StatRow {
                checkout: b"/ws".to_vec(),
                path: b"a.txt".to_vec(),
                size: content.len() as u64,
                mtime_ns: 1,
                ctime_ns: 1,
                ino: 1,
                dev: 1,
                perm: 0o644,
                chunks: vec![chunk],
                cached_at_ns: 1,
            }],
            ..CommitRequest::default()
        })
        .unwrap();
        put_snapshot(
            &store,
            &[("a.txt", b"other\n".to_vec())],
            Some((first, 1)),
            T0 + 1000,
            crate::pack::PACK_TARGET,
        );
        assert!(!store.db().stat_cache_for(b"/ws").unwrap().is_empty());
        run_gc(&store, &gc_options(0, T0 + 2000)).unwrap();
        assert!(store.db().stat_cache_for(b"/ws").unwrap().is_empty());
    }

    #[test]
    fn meta_db_shrinks_after_gc() {
        let env = TestEnv::new();
        let store = test_store(&env);
        for batch in 0..20u64 {
            let txn = store.begin_write().unwrap();
            for n in 0..1000u64 {
                let content = format!("object-{}-{n}", batch * 1000 + n).into_bytes();
                txn.put(ObjectKind::Chunk, &content).unwrap();
            }
            txn.commit(CommitRequest::default()).unwrap();
        }
        let before = meta_db_size(&store);
        let report = run_gc(&store, &gc_options(0, T0)).unwrap();
        assert_eq!(report.packs_deleted, 20, "{report:?}");
        assert!(
            report.meta_db_after < before / 2,
            "meta.db {} -> {}",
            report.meta_db_before,
            report.meta_db_after
        );
    }
}
