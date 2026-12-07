//! `Engine::snap`: scan, read changed files in parallel, build trees,
//! commit the snapshot and its ref.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rayon::prelude::*;
use tidepack_chunk::chunk_reader;
use tidepack_core::{CaptureMethod, Encode, ObjectId, ObjectKind, RefName, Snapshot};
use tidepack_scan::{
    Consistency, EntryKind, FileStat, ReadOutcome, ScanEntry, ScanError, cache_reusable,
    read_stable, scan, settle,
};
use tidepack_store::store::{now_ms, tool_version};
use tidepack_store::{
    CheckoutRow, CommitOutcome, CommitRequest, MetaChange, RefState, RefUpdate, SnapshotRow,
    StatRow, StoreError, WriteTxn,
};

use crate::trees::build_trees;
use crate::{
    Checkout, Engine, EngineError, Progress, Result, SideRef, SnapMethod, SnapOptions, SnapOutcome,
    SnapStats, Stage,
};

/// Builds the stat-cache row for one file that was read.
type MakeRow<'a> = dyn Fn(&[u8], &FileStat, &[ObjectId]) -> StatRow + 'a;

/// A file's chunk list as read in this snap.
struct FileRead {
    path: Vec<u8>,
    outcome: ReadOutcome<Vec<ObjectId>>,
}

/// Counters shared by the reading threads.
#[derive(Default)]
struct Counters {
    files_read: AtomicU64,
    bytes_read: AtomicU64,
    new_chunks: AtomicU64,
    new_bytes: AtomicU64,
}

/// Tracks the encoding chosen for each new chunk while a snapshot with
/// compression exclusions is in flight, including its settle rounds.
struct ChunkPolicy {
    paths: tidepack_scan::Matchers,
    pending: std::sync::Mutex<HashMap<ObjectId, bool>>,
}

impl ChunkPolicy {
    fn put(
        &self,
        engine: &Engine,
        txn: &WriteTxn,
        chunk: &tidepack_chunk::RawChunk,
        raw: bool,
    ) -> Result<usize> {
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(&was_raw) = pending.get(&chunk.id) {
                if raw && !was_raw {
                    return Err(std::io::Error::other(
                        "a protected file changed during capture; retry the snapshot",
                    )
                    .into());
                }
                return Ok(0);
            }
            pending.insert(chunk.id, raw);
        }
        if raw {
            return Ok(engine.store.put_raw_chunk(txn, chunk.id, &chunk.data)?);
        }
        if engine.store.has(&chunk.id)? {
            return Ok(0);
        }
        Ok(txn.put_with_id(chunk.id, ObjectKind::Chunk, &chunk.data)?)
    }
}

/// Everything learned about files during one snap.
struct Capture {
    entries: Vec<ScanEntry>,
    chunks: HashMap<Vec<u8>, Vec<ObjectId>>,
    stat_rows: HashMap<Vec<u8>, StatRow>,
    unstable: Vec<Vec<u8>>,
}

/// The ref a snapshot moves, and what it starts from.
struct Destination {
    name: RefName,
    expect_version: Option<u64>,
    /// The snapshot's first parent.
    parent: Option<RefState>,
    side_ref: Option<SideRef>,
    /// Set when a new side ref starts: remember it for the next snapshot.
    remember: Option<MetaChange>,
}

impl Engine {
    /// Take a snapshot of `checkout` and move its ref to it.
    pub fn snap(
        &self,
        checkout: &Checkout,
        options: SnapOptions,
        progress: &dyn Progress,
    ) -> Result<SnapOutcome> {
        self.snap_with_lock_timeout(
            checkout,
            options,
            progress,
            tidepack_store::lock::LOCK_TIMEOUT,
        )
    }

    /// Like [`Engine::snap`], but a busy store lock is only waited on
    /// for `lock_timeout` (agent hooks use a short wait and skip the
    /// turn rather than block the agent).
    pub fn snap_with_lock_timeout(
        &self,
        checkout: &Checkout,
        options: SnapOptions,
        progress: &dyn Progress,
        lock_timeout: Duration,
    ) -> Result<SnapOutcome> {
        self.capture_snapshot(checkout, options, progress, lock_timeout, false)
    }

    /// Keep uncommitted checkout contents on a fresh side ref before materializing another head.
    pub fn save_checkout(&self, checkout: &Checkout, options: SnapOptions) -> Result<SnapOutcome> {
        self.capture_snapshot(
            checkout,
            options,
            &crate::NoProgress,
            tidepack_store::lock::LOCK_TIMEOUT,
            true,
        )
    }

    fn capture_snapshot(
        &self,
        checkout: &Checkout,
        options: SnapOptions,
        progress: &dyn Progress,
        lock_timeout: Duration,
        save: bool,
    ) -> Result<SnapOutcome> {
        let started = Instant::now();
        let rules = self.scan_rules(checkout)?;

        progress.stage(Stage::Scanning);
        let scanned = scan(&checkout.path, &rules)?;
        if !scanned.warnings.is_empty() {
            tracing::warn!(
                warnings = scanned.warnings.len(),
                "snapshot scan skipped some paths; see the command output"
            );
        }
        progress.scanned(scanned.entries.len() as u64);
        let root_perm = fs::metadata(&checkout.path)?.mode() & 0o777;
        let checkout_key = Self::checkout_key(checkout);

        // The store lock is taken only now, after the walk.
        let mut txn = self.store.begin_write_with(tidepack_store::WriteOptions {
            lock_timeout,
            ..tidepack_store::WriteOptions::default()
        })?;
        // A command opened before rekey can wait on the old store lock.
        // Check the checkout binding after acquiring it, before any publication.
        match fs::read(checkout.path.join(crate::binding::WORKSPACE_FILE)) {
            Ok(bytes)
                if crate::binding::rebind(&bytes, self.store.repo_id(), &Default::default())?
                    .is_some() =>
            {
                return Err(std::io::Error::other(
                    "the checkout changed repository; reopen it and retry",
                )
                .into());
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
            _ => {}
        }
        let mut dest = if save {
            let name = self
                .store
                .free_side_ref(&checkout.ref_name, &self.machine.name, |_| Ok(false))?;
            let parent = self
                .store
                .db()
                .read_ref(&checkout.ref_name, self.store.crypto())?;
            Destination {
                side_ref: Some(SideRef {
                    name: name.clone(),
                    owner_name: None,
                }),
                name,
                expect_version: None,
                parent,
                remember: None,
            }
        } else {
            self.destination(&checkout.ref_name)?
        };
        let cache = self.store.db().stat_cache_for(&checkout_key)?;
        let policy = (!rules.never_compress.is_empty())
            .then(|| tidepack_scan::Matchers::new(&rules))
            .transpose()?
            .map(|paths| ChunkPolicy {
                paths,
                pending: Default::default(),
            });
        let counters = Counters::default();
        let mut capture = Capture {
            entries: scanned.entries,
            chunks: HashMap::new(),
            stat_rows: HashMap::new(),
            unstable: Vec::new(),
        };
        let mut to_read = Vec::new();
        for entry in &capture.entries {
            if entry.kind != EntryKind::File {
                continue;
            }
            match cache.get(&entry.path) {
                Some(row)
                    if cache_reusable(row, &entry.stat)
                        && !policy
                            .as_ref()
                            .is_some_and(|p| p.paths.never_compress(&entry.path)) =>
                {
                    capture
                        .chunks
                        .insert(entry.path.clone(), row.chunks.clone());
                }
                _ => to_read.push(entry.clone()),
            }
        }

        progress.stage(Stage::Reading);
        let reads = self.read_files(
            &checkout.path,
            &to_read,
            &txn,
            &counters,
            progress,
            policy.as_ref(),
        )?;
        let make_row = |path: &[u8], stat: &FileStat, chunks: &[ObjectId]| StatRow {
            checkout: checkout_key.clone(),
            path: path.to_vec(),
            size: stat.size,
            mtime_ns: stat.mtime_ns,
            ctime_ns: stat.ctime_ns,
            ino: stat.ino,
            dev: stat.dev,
            perm: stat.perm,
            chunks: chunks.to_vec(),
            cached_at_ns: scanned.started_at_ns,
        };
        capture.apply(reads, &make_row);

        let method = match options.method {
            SnapMethod::Hook => CaptureMethod::Hook,
            SnapMethod::Manual => {
                progress.stage(Stage::Settling);
                let mut recorded = std::mem::take(&mut capture.entries);
                let settled = settle(&checkout.path, &rules, &mut recorded, |changed, removed| {
                    for path in removed {
                        capture.forget(path);
                    }
                    let files: Vec<ScanEntry> = changed
                        .iter()
                        .filter(|entry| entry.kind == EntryKind::File)
                        .cloned()
                        .collect();
                    let reads = self
                        .read_files(
                            &checkout.path,
                            &files,
                            &txn,
                            &counters,
                            progress,
                            policy.as_ref(),
                        )
                        .map_err(|error| ScanError::Io(std::io::Error::other(error)))?;
                    let fresh = capture.apply_settle(changed, reads, &make_row);
                    Ok(fresh)
                })?;
                capture.entries = recorded;
                match settled {
                    Consistency::Settled { .. } => CaptureMethod::DoubleScan,
                    Consistency::Fuzzy { changing } => {
                        tracing::warn!(
                            paths = changing.len(),
                            "files kept changing during the snapshot; recorded as fuzzy"
                        );
                        CaptureMethod::Fuzzy
                    }
                }
            }
        };

        progress.stage(Stage::BuildingTrees);
        let store = self.store.clone();
        let exists = move |id: &ObjectId| store.has(id).unwrap_or(false);
        let (root, counts) =
            build_trees(&capture.entries, &capture.chunks, root_perm, &txn, &exists)?;

        let mut stats = SnapStats {
            files: capture
                .entries
                .iter()
                .filter(|entry| entry.kind == EntryKind::File)
                .count() as u64,
            files_read: counters.files_read.load(Ordering::Relaxed),
            bytes_read: counters.bytes_read.load(Ordering::Relaxed),
            new_chunks: counters.new_chunks.load(Ordering::Relaxed),
            new_bytes_stored: counters.new_bytes.load(Ordering::Relaxed),
            trees: counts.trees,
            new_trees: counts.new_trees,
            method: Some(method),
            unstable: capture.unstable.clone(),
            elapsed: started.elapsed(),
        };

        progress.stage(Stage::Committing);
        let stat_cache: Vec<StatRow> = capture.stat_rows.into_values().collect();
        let checkout_row = match self.store.db().checkout(&checkout_key)? {
            Some(_) => None,
            None => Some(CheckoutRow {
                path: checkout_key.clone(),
                ref_name: checkout.ref_name.clone(),
                created_at: now_ms(),
            }),
        };

        // At most two commits: if the ref moves once, commit again on top of
        // it with the same root; if it moves again, report it.
        for attempt in 0..2 {
            let head = &dest.parent;
            if self.unchanged(head.as_ref(), root, &options)?
                && let Some(head) = head
            {
                if stat_cache.is_empty() && checkout_row.is_none() {
                    txn.abort()?;
                } else {
                    txn.commit(CommitRequest {
                        stat_cache,
                        checkout: checkout_row,
                        ..CommitRequest::default()
                    })?;
                }
                return Ok(SnapOutcome::NoChanges {
                    head: head.snapshot,
                });
            }
            let snapshot = Snapshot {
                root,
                parents: head.iter().map(|head| head.snapshot).collect(),
                created_at_ms: now_ms(),
                method,
                machine_id: self.machine.id.clone(),
                machine_name: self.machine.name.clone(),
                message: options.message.clone(),
                workspace_path: checkout_key.clone(),
                sessions: options.sessions,
                tool_version: tool_version(),
            };
            let bytes = snapshot.encode();
            let id = txn.put(ObjectKind::Snapshot, &bytes)?;
            let request = CommitRequest {
                snapshot: Some(SnapshotRow {
                    id,
                    root,
                    first_parent: snapshot.parents.first().copied(),
                    log_parent: snapshot.parents.first().copied(),
                    created_at_ms: snapshot.created_at_ms,
                    machine_name: snapshot.machine_name.clone(),
                    message: snapshot.message.clone(),
                    method,
                }),
                ref_update: Some(RefUpdate {
                    name: dest.name.clone(),
                    expect_version: dest.expect_version,
                    new_snapshot: id,
                    ownership: None,
                }),
                stat_cache: stat_cache.clone(),
                checkout: checkout_row.clone(),
                meta: dest.remember.iter().cloned().collect(),
                ..CommitRequest::default()
            };
            match txn.commit_or_retry(request)? {
                CommitOutcome::Committed { .. } => {
                    stats.elapsed = started.elapsed();
                    return Ok(SnapOutcome::Created {
                        id,
                        stats,
                        side_ref: dest.side_ref,
                        warnings: scanned.warnings,
                    });
                }
                CommitOutcome::RefConflict { current } => {
                    if save || attempt == 1 {
                        txn.abort()?;
                        return Ok(SnapOutcome::RefMoved { current });
                    }
                    tracing::debug!("ref moved during the snapshot; committing on top of it");
                    dest = self.destination(&checkout.ref_name)?;
                }
            }
        }
        Err(EngineError::Store(StoreError::WriterGone))
    }

    /// Where a snapshot of `ref_name` goes. The ref itself if it was never
    /// handed off or this machine owns it; otherwise this machine's
    /// active side ref, started from the ref's head when there is none.
    fn destination(&self, ref_name: &RefName) -> Result<Destination> {
        let crypto = self.store.crypto();
        // `db()` is a lock: take it per read, never across a call that
        // takes it again.
        let main = self.store.db().read_ref(ref_name, crypto)?;
        let Some(owned) = main
            .as_ref()
            .filter(|main| !main.writable_by(&self.machine.id))
        else {
            return Ok(Destination {
                name: ref_name.clone(),
                expect_version: main.as_ref().map(|main| main.version),
                parent: main,
                side_ref: None,
                remember: None,
            });
        };
        let owner_name = owned.owner.as_ref().and(owned.owner_name.clone());
        let active = self.store.active_side_ref(ref_name)?;
        let active_state = match &active {
            Some(active) => self.store.db().read_ref(active, crypto)?,
            None => None,
        };
        if let (Some(active), Some(state)) = (active, active_state) {
            return Ok(Destination {
                side_ref: Some(SideRef {
                    name: active.clone(),
                    owner_name,
                }),
                name: active,
                expect_version: Some(state.version),
                parent: Some(state),
                remember: None,
            });
        }
        let side = self
            .store
            .free_side_ref(ref_name, &self.machine.name, |_| Ok(false))?;
        Ok(Destination {
            side_ref: Some(SideRef {
                name: side.clone(),
                owner_name,
            }),
            remember: Some(MetaChange::ActiveSideRef {
                of: ref_name.clone(),
                side: Some(side.clone()),
            }),
            name: side,
            expect_version: None,
            parent: main,
        })
    }

    /// The new root and sessions equal the head's, and an empty snapshot
    /// wasn't asked for.
    fn unchanged(
        &self,
        head: Option<&RefState>,
        root: ObjectId,
        options: &SnapOptions,
    ) -> Result<bool> {
        let Some(head) = head else {
            return Ok(false);
        };
        if options.allow_empty {
            return Ok(false);
        }
        let snapshot = self.store.get_snapshot(&head.snapshot)?;
        Ok(snapshot.root == root && snapshot.sessions == options.sessions)
    }

    /// Read, chunk and put files on every core. Each file streams into
    /// chunks; the writer's bounded queue limits memory.
    fn read_files(
        &self,
        root: &Path,
        files: &[ScanEntry],
        txn: &WriteTxn,
        counters: &Counters,
        progress: &dyn Progress,
        policy: Option<&ChunkPolicy>,
    ) -> Result<Vec<FileRead>> {
        let params = &self.store.config().chunk;
        let crypto = self.store.crypto();
        let keys = &crypto.keys;
        let read = |entry: &ScanEntry| {
            let raw = policy.is_some_and(|p| p.paths.never_compress(&entry.path));
            let outcome = read_stable(root, &entry.path, &entry.stat, |file, stat| {
                let mut ids = Vec::new();
                for chunk in chunk_reader(file, stat.size, params, keys.chunk_keys(), keys.id_key())
                {
                    let chunk = chunk?;
                    let len = chunk.data.len() as u64;
                    counters.bytes_read.fetch_add(len, Ordering::Relaxed);
                    progress.read_bytes(len);
                    // Skipping known chunks saves compressing and sealing
                    // them; the writer's own dedupe is the one that counts.
                    let stored = if let Some(policy) = policy {
                        policy.put(self, txn, &chunk, raw)?
                    } else if self.store.has(&chunk.id)? {
                        0
                    } else {
                        txn.put_with_id(chunk.id, ObjectKind::Chunk, &chunk.data)?
                    };
                    if stored != 0 {
                        counters.new_chunks.fetch_add(1, Ordering::Relaxed);
                        counters
                            .new_bytes
                            .fetch_add(stored as u64, Ordering::Relaxed);
                        progress.stored_bytes(stored as u64);
                    }
                    ids.push(chunk.id);
                }
                Ok::<_, EngineError>(ids)
            })?;
            counters.files_read.fetch_add(1, Ordering::Relaxed);
            Ok(FileRead {
                path: entry.path.clone(),
                outcome,
            })
        };
        let Some(policy) = policy else {
            return files.par_iter().map(read).collect();
        };
        let (protected, ordinary): (Vec<_>, Vec<_>) = files
            .iter()
            .partition(|e| policy.paths.never_compress(&e.path));
        let mut results = protected
            .into_par_iter()
            .map(read)
            .collect::<Result<Vec<_>>>()?;
        results.extend(
            ordinary
                .into_par_iter()
                .map(read)
                .collect::<Result<Vec<_>>>()?,
        );
        Ok(results)
    }
}

impl Capture {
    /// Record what reading produced; update each entry to the stat that was
    /// actually read.
    fn apply(&mut self, reads: Vec<FileRead>, make_row: &MakeRow<'_>) {
        let mut fresh: HashMap<Vec<u8>, Option<FileStat>> = HashMap::new();
        for read in reads {
            match read.outcome {
                ReadOutcome::Read { value, stat } => {
                    self.stat_rows
                        .insert(read.path.clone(), make_row(&read.path, &stat, &value));
                    self.chunks.insert(read.path.clone(), value);
                    fresh.insert(read.path, Some(stat));
                }
                ReadOutcome::Unstable => {
                    self.unstable.push(read.path.clone());
                    fresh.insert(read.path, None);
                }
                ReadOutcome::Vanished => {
                    fresh.insert(read.path, None);
                }
            }
        }
        self.entries
            .retain_mut(|entry| match fresh.get(&entry.path) {
                Some(Some(stat)) => {
                    entry.stat = *stat;
                    true
                }
                Some(None) => false,
                None => true,
            });
    }

    /// Like `apply`, for a settle round: returns the changed entries as
    /// they are now recorded.
    fn apply_settle(
        &mut self,
        changed: &[ScanEntry],
        reads: Vec<FileRead>,
        make_row: &MakeRow<'_>,
    ) -> Vec<ScanEntry> {
        let mut outcomes: HashMap<Vec<u8>, ReadOutcome<Vec<ObjectId>>> = reads
            .into_iter()
            .map(|read| (read.path, read.outcome))
            .collect();
        let mut recorded = Vec::with_capacity(changed.len());
        for entry in changed {
            let mut entry = entry.clone();
            if entry.kind == EntryKind::File {
                match outcomes.remove(&entry.path) {
                    Some(ReadOutcome::Read { value, stat }) => {
                        self.stat_rows
                            .insert(entry.path.clone(), make_row(&entry.path, &stat, &value));
                        self.chunks.insert(entry.path.clone(), value);
                        self.unstable.retain(|path| *path != entry.path);
                        entry.stat = stat;
                    }
                    Some(ReadOutcome::Unstable) => {
                        self.forget(&entry.path);
                        self.unstable.push(entry.path.clone());
                    }
                    Some(ReadOutcome::Vanished) | None => {
                        self.forget(&entry.path);
                        continue;
                    }
                }
            }
            recorded.push(entry);
        }
        recorded
    }

    fn forget(&mut self, path: &[u8]) {
        self.chunks.remove(path);
        self.stat_rows.remove(path);
    }
}
