//! Pull: fetch what the local store lacks for a remote ref, verify every
//! object against its keyed id before storing it, and move the local ref
//! without ever discarding local snapshots.

use std::collections::{HashMap, HashSet};

use tidepack_core::{Decode, Entry, ObjectId, ObjectKind, RefName, Snapshot, Tree};
use tidepack_store::storage::{MAX_RANGE_BYTES, MAX_RANGES};
use tidepack_store::{
    CommitOutcome, CommitRequest, Ownership, PackId, PackInfo, RefState, RefUpdate, SnapshotRow,
    Store, StoredEntry, open_verified,
};

use crate::SyncTarget;
use crate::error::{Result, SyncError};
use crate::index::{by_pack, read_remote_ref, record_seen, refresh_index};
use crate::push::connect;
use crate::remote::Remote;
use crate::walk::{MAX_CHAIN, is_ancestor};

/// One `get_ranges` request asks for at most this many bytes.
const FETCH_BATCH: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullOutcome {
    /// The local ref already had the remote's snapshot.
    UpToDate,
    /// The local ref didn't exist; it does now.
    Created,
    /// The local ref moved forward to the remote's snapshot.
    FastForward { from: ObjectId },
    /// The local ref had snapshots the remote doesn't: its head is kept
    /// under `side_ref`, and the ref now points at the remote's snapshot.
    Diverged { side_ref: RefName, local: ObjectId },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullReport {
    pub snapshot: ObjectId,
    /// The remote ref exactly as this pull authenticated it, before any
    /// later read could see a newer writer. Selection and the follow-up
    /// claim use this tuple, never a refreshed one.
    pub state: RefState,
    pub outcome: PullOutcome,
    /// Snapshots fetched.
    pub snapshots: usize,
    pub objects_fetched: usize,
    pub bytes_fetched: u64,
}

/// Pull `target.ref_name` from the remote into the local store.
pub async fn pull(
    store: &Store,
    remote: &dyn Remote,
    target: &SyncTarget<'_>,
) -> Result<PullReport> {
    let name = target.ref_name;
    connect(store, remote, false).await?;
    let state = read_remote_ref(store, remote, target.remote_name, name)
        .await?
        .ok_or_else(|| SyncError::RefNotOnRemote {
            name: name.to_string(),
        })?;
    // Refresh the pack index only after reading the ref: packs are
    // uploaded before the CAS that publishes a ref to them, so a
    // listing taken after this read necessarily contains every pack
    // the snapshot we just read references. Indexing first left a
    // window where a concurrent pusher's ref was visible but its
    // packs were not yet in the local index (`RemoteIncomplete`).
    refresh_index(store, remote, target.remote_name).await?;
    let wanted = state.snapshot;
    let local = store.db().read_ref(name, store.crypto())?;
    let mut report = PullReport {
        snapshot: wanted,
        state: state.clone(),
        outcome: PullOutcome::UpToDate,
        snapshots: 0,
        objects_fetched: 0,
        bytes_fetched: 0,
    };
    let have_wanted = store.db().snapshot_row(&wanted)?.is_some();
    if let Some(local) = &local
        && have_wanted
        && is_ancestor(store, wanted, local.snapshot)?
    {
        // Nothing to fetch, but a handoff may have changed the owner.
        if let Some(ownership) = local.adopt_ownership(&state) {
            mirror_owner(store, local, ownership)?;
        }
        record_seen(store, target.remote_name, name, &state)?;
        return Ok(report);
    }
    let seen = crate::index::seen_remote_ref(store, target.remote_name, name)?;

    let mut fetcher = Fetcher {
        store,
        remote,
        remote_name: target.remote_name,
        sizes: store.remote_packs(target.remote_name)?,
        objects: 0,
        bytes: 0,
    };

    // The remote's snapshots back to one this store has.
    let mut chain: Vec<(ObjectId, Snapshot, Vec<u8>)> = Vec::new();
    let mut stop = None;
    let mut next = Some(wanted);
    while let Some(id) = next {
        if store.db().snapshot_row(&id)?.is_some() {
            stop = Some(id);
            break;
        }
        if chain.len() >= MAX_CHAIN {
            return Err(SyncError::ChainTooLong(MAX_CHAIN));
        }
        let mut fetched = None;
        match fetcher
            .fetch(&[id], ObjectKind::Snapshot, |id, stored, plain| {
                let snapshot = Snapshot::decode(&plain)
                    .map_err(|error| SyncError::corrupt(format!("snapshot {id}: {error}")))?;
                fetched = Some((snapshot, stored));
                Ok(())
            })
            .await
        {
            Ok(()) => {}
            // An ancestor the remote no longer holds (retention forgot
            // it there) ends the chain: the head and everything fetched
            // so far are verified and importable without it. The head
            // itself missing is still an error.
            Err(SyncError::RemoteIncomplete { .. }) if !chain.is_empty() => break,
            Err(error) => return Err(error),
        }
        let (snapshot, stored) =
            fetched.ok_or_else(|| SyncError::corrupt("snapshot fetch returned nothing"))?;
        next = snapshot.parents.first().copied();
        chain.push((id, snapshot, stored));
    }
    // `chain` is head-first here. Fetch each snapshot's closure (its
    // trees, then their chunks) head-first, keeping a snapshot only
    // when its whole closure verifies. A remote gc can leave an
    // ancestor snapshot object in a mixed pack while sweeping the
    // packs holding its trees or chunks; that ancestor (and everything
    // older) truncates the chain instead of failing the pull, because
    // the head and every snapshot kept above it are complete. The head
    // itself incomplete is still an error.
    //
    // Objects are written in short transactions as they verify, never
    // holding the store lock across network fetches (a pull would
    // otherwise stall every snap and hook turn for its whole
    // duration). Rows and the ref move only in the final transaction
    // below, so a crash mid-pull leaves at worst unreferenced
    // objects for gc. No snapshot ever points at missing bytes.
    // Trees fetched for a truncated snapshot likewise stay as
    // unreferenced objects; gc collects them.
    let mut seen_trees: HashSet<ObjectId> = HashSet::new();
    let mut seen_chunks: HashSet<ObjectId> = HashSet::new();
    let mut kept: Vec<(ObjectId, Snapshot, Vec<u8>)> = Vec::new();
    let mut pending: Vec<StoredEntry> = Vec::new();
    let mut pending_bytes: u64 = 0;
    let mut sink = |entry: StoredEntry| -> Result<()> {
        pending_bytes += entry.stored.len() as u64;
        pending.push(entry);
        if pending.len() >= 1024 || pending_bytes >= 64 * 1024 * 1024 {
            flush_pending(store, &mut pending)?;
            pending_bytes = 0;
        }
        Ok(())
    };
    for (id, snapshot, stored) in &chain {
        let closure = fetch_closure(
            store,
            &mut fetcher,
            &mut sink,
            snapshot,
            &mut seen_trees,
            &mut seen_chunks,
        )
        .await;
        match closure {
            Ok(()) => {
                sink(StoredEntry {
                    id: *id,
                    kind: ObjectKind::Snapshot,
                    stored: stored.clone(),
                })?;
                kept.push((*id, snapshot.clone(), stored.clone()));
            }
            Err(SyncError::RemoteIncomplete { .. }) if !kept.is_empty() => break,
            Err(error) => return Err(error),
        }
    }
    flush_pending(store, &mut pending)?;
    // Oldest first for the import below.
    kept.reverse();
    let chain = kept;

    // The local ref: forward when it has nothing the remote lacks;
    // otherwise its head is kept under a side ref first.
    let (ref_update, extra, outcome) = match &local {
        None => (
            RefUpdate {
                name: name.clone(),
                expect_version: None,
                new_snapshot: wanted,
                ownership: Some(state.ownership()),
            },
            Vec::new(),
            PullOutcome::Created,
        ),
        Some(local) => {
            let behind = chain.iter().any(|(id, ..)| *id == local.snapshot)
                || match stop {
                    Some(stop) => is_ancestor(store, local.snapshot, stop)?,
                    None => false,
                }
                || seen.is_some_and(|seen| seen.snapshot == local.snapshot);
            let update = RefUpdate {
                name: name.clone(),
                expect_version: Some(local.version),
                new_snapshot: wanted,
                ownership: local.adopt_ownership(&state),
            };
            if behind {
                (
                    update,
                    Vec::new(),
                    PullOutcome::FastForward {
                        from: local.snapshot,
                    },
                )
            } else if let Some(active) = holding_side_ref(store, name, local.snapshot)? {
                // A fenced push already keeps this line under a side ref.
                (
                    update,
                    Vec::new(),
                    PullOutcome::Diverged {
                        side_ref: active,
                        local: local.snapshot,
                    },
                )
            } else {
                let side_ref = store.free_side_ref(name, target.machine_name, |_| Ok(false))?;
                let keep = RefUpdate {
                    name: side_ref.clone(),
                    expect_version: None,
                    new_snapshot: local.snapshot,
                    ownership: None,
                };
                (
                    update,
                    vec![keep],
                    PullOutcome::Diverged {
                        side_ref,
                        local: local.snapshot,
                    },
                )
            }
        }
    };
    let imported = chain
        .iter()
        .map(|(id, snapshot, _)| SnapshotRow {
            id: *id,
            root: snapshot.root,
            first_parent: snapshot.parents.first().copied(),
            log_parent: snapshot.parents.first().copied(),
            created_at_ms: snapshot.created_at_ms,
            machine_name: snapshot.machine_name.clone(),
            message: snapshot.message.clone(),
            method: snapshot.method,
        })
        .collect();
    let txn = store.begin_write()?;
    // GC can run between staging batches. Only reachable dependencies of
    // snapshots we actually kept are required at the publication boundary.
    validate_staged(
        store,
        std::iter::once(wanted).chain(chain.iter().map(|(id, ..)| *id)),
    )?;
    let committed = txn.commit(CommitRequest {
        ref_update: Some(ref_update),
        extra_ref_updates: extra,
        imported,
        ..CommitRequest::default()
    })?;
    if let CommitOutcome::RefConflict { .. } = committed {
        return Err(SyncError::Conflict {
            name: name.to_string(),
        });
    }
    record_seen(store, target.remote_name, name, &state)?;
    report.outcome = outcome;
    report.snapshots = chain.len();
    report.objects_fetched = fetcher.objects;
    report.bytes_fetched = fetcher.bytes;
    Ok(report)
}

fn validate_staged(store: &Store, snapshots: impl Iterator<Item = ObjectId>) -> Result<()> {
    let mut roots = Vec::new();
    for id in snapshots {
        let snapshot = store.get_snapshot(&id)?;
        roots.push(snapshot.root);
        roots.extend(snapshot.sessions);
    }
    let mut seen = HashSet::new();
    let mut chunks = HashSet::new();
    while let Some(tree) = roots.pop() {
        if !seen.insert(tree) {
            continue;
        }
        // The decoded tree cache can outlive an unreferenced pack.
        if !store.has(&tree)? {
            return Err(tidepack_store::StoreError::NotFound(tree).into());
        }
        for entry in store.get_tree(&tree)?.entries() {
            match entry {
                Entry::Dir { tree, .. } => roots.push(*tree),
                Entry::File { chunks: ids, .. } => chunks.extend(ids),
                Entry::Symlink { .. } => {}
            }
        }
    }
    let chunks: Vec<ObjectId> = chunks.into_iter().collect();
    for (id, location) in chunks.iter().zip(store.db().lookup_many(&chunks)?) {
        if location.is_none_or(|loc| loc.kind != ObjectKind::Chunk) {
            return Err(tidepack_store::StoreError::NotFound(*id).into());
        }
    }
    Ok(())
}

/// Write buffered objects in one short transaction (the store lock
/// is held only for this commit, never across a fetch).
fn flush_pending(store: &Store, pending: &mut Vec<StoredEntry>) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let txn = store.begin_write()?;
    for entry in pending.drain(..) {
        txn.put_stored(entry)?;
    }
    txn.commit(CommitRequest::default())?;
    Ok(())
}

/// Fetch every tree and chunk `snapshot` needs that this store (and
/// the running transaction, tracked by the `seen` sets) lacks.
/// `RemoteIncomplete` means the remote no longer holds something this
/// snapshot needs; the caller decides whether that truncates the
/// chain or fails the pull.
async fn fetch_closure(
    store: &Store,
    fetcher: &mut Fetcher<'_>,
    sink: &mut dyn FnMut(StoredEntry) -> Result<()>,
    snapshot: &Snapshot,
    seen_trees: &mut HashSet<ObjectId>,
    seen_chunks: &mut HashSet<ObjectId>,
) -> Result<()> {
    let mut roots = vec![snapshot.root];
    if let Some(sessions) = snapshot.sessions {
        roots.push(sessions);
    }
    let mut chunks: Vec<ObjectId> = Vec::new();
    let mut frontier: Vec<_> = roots
        .into_iter()
        .filter(|id| seen_trees.insert(*id))
        .collect();
    while !frontier.is_empty() {
        let mut found = Vec::new();
        let mut descend = |tree: &Tree| {
            for entry in tree.entries() {
                match entry {
                    Entry::Dir { tree, .. } if seen_trees.insert(*tree) => found.push(*tree),
                    Entry::File { chunks: ids, .. } => chunks.extend(
                        ids.iter()
                            .copied()
                            .filter(|chunk| seen_chunks.insert(*chunk)),
                    ),
                    _ => {}
                }
            }
        };
        let locations = store.db().lookup_many(&frontier)?;
        let mut missing = Vec::new();
        for (id, location) in frontier.into_iter().zip(locations) {
            if location.is_some() {
                // Earlier batches may have landed this tree before its children.
                descend(store.get_tree(&id)?.as_ref());
            } else {
                missing.push(id);
            }
        }
        fetcher
            .fetch(&missing, ObjectKind::Tree, |id, stored, plain| {
                let tree = Tree::decode(&plain)
                    .map_err(|error| SyncError::corrupt(format!("tree {id}: {error}")))?;
                descend(&tree);
                sink(StoredEntry {
                    id,
                    kind: ObjectKind::Tree,
                    stored,
                })
            })
            .await?;
        frontier = found;
    }
    let chunks = absent(store, chunks)?;
    fetcher
        .fetch(&chunks, ObjectKind::Chunk, |id, stored, _| {
            sink(StoredEntry {
                id,
                kind: ObjectKind::Chunk,
                stored,
            })?;
            Ok(())
        })
        .await?;
    Ok(())
}

/// The ids this store doesn't hold.
fn absent(store: &Store, ids: impl IntoIterator<Item = ObjectId>) -> Result<Vec<ObjectId>> {
    let ids: Vec<ObjectId> = ids.into_iter().collect();
    let found = store.db().lookup_many(&ids)?;
    Ok(ids
        .into_iter()
        .zip(found)
        .filter_map(|(id, location)| location.is_none().then_some(id))
        .collect())
}

/// This machine's active side ref for `name`, if it already holds
/// `snapshot` or a later snapshot of the same line.
fn holding_side_ref(store: &Store, name: &RefName, snapshot: ObjectId) -> Result<Option<RefName>> {
    let Some(active) = store.active_side_ref(name)? else {
        return Ok(None);
    };
    let state = store.db().read_ref(&active, store.crypto())?;
    match state {
        Some(state) if is_ancestor(store, snapshot, state.snapshot)? => Ok(Some(active)),
        _ => Ok(None),
    }
}

/// Give the local ref the owner and fence a remote brought; its snapshot
/// stays.
fn mirror_owner(store: &Store, local: &RefState, ownership: Ownership) -> Result<()> {
    let outcome = store.begin_write()?.commit(CommitRequest {
        ref_update: Some(RefUpdate {
            name: local.name.clone(),
            expect_version: Some(local.version),
            new_snapshot: local.snapshot,
            ownership: Some(ownership),
        }),
        ..CommitRequest::default()
    })?;
    match outcome {
        CommitOutcome::Committed { .. } => Ok(()),
        CommitOutcome::RefConflict { .. } => Err(SyncError::Conflict {
            name: local.name.to_string(),
        }),
    }
}

/// Fetches objects by the client's index of the remote and checks each
/// against its keyed id before handing it on.
struct Fetcher<'a> {
    store: &'a Store,
    remote: &'a dyn Remote,
    remote_name: &'a str,
    sizes: HashMap<PackId, PackInfo>,
    objects: usize,
    bytes: u64,
}

impl Fetcher<'_> {
    /// Fetch `ids` (all of `kind`), grouped by pack and sorted by offset,
    /// and call `each(id, stored, plaintext)` for every one that verified.
    /// Most of a pack needed: one range over it. Otherwise ranges in
    /// batches of at most 32 MiB.
    async fn fetch(
        &mut self,
        ids: &[ObjectId],
        kind: ObjectKind,
        mut each: impl FnMut(ObjectId, Vec<u8>, Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        let locations = self.store.remote_lookup_many(self.remote_name, ids)?;
        let mut items = Vec::with_capacity(ids.len());
        for (id, location) in ids.iter().zip(locations) {
            let location = location.ok_or(SyncError::RemoteIncomplete { id: *id })?;
            if location.kind != kind {
                return Err(SyncError::corrupt(format!(
                    "object {id} is listed as a {:?}, expected a {kind:?}",
                    location.kind
                )));
            }
            items.push((
                location.pack_id,
                location.pack_offset,
                (*id, location.stored_len),
            ));
        }
        for (pack, entries) in by_pack(items) {
            let needed: u64 = entries.iter().map(|(_, (_, len))| u64::from(*len)).sum();
            let size = self.sizes.get(&pack).map_or(u64::MAX, |info| info.size);
            let start = entries.first().map_or(0, |(offset, _)| *offset);
            let end = entries
                .last()
                .map_or(0, |(offset, (_, len))| offset + u64::from(*len));
            let span = end - start;
            if needed.saturating_mul(2) >= size && span <= MAX_RANGE_BYTES {
                let len = u32::try_from(span).map_err(|_| SyncError::corrupt("range too long"))?;
                let whole = self.ranges(pack, &[(start, len)]).await?;
                let whole = whole.first().map_or(&[][..], Vec::as_slice);
                for (offset, (id, len)) in &entries {
                    let from = (offset - start) as usize;
                    let stored = whole
                        .get(from..from + *len as usize)
                        .ok_or_else(|| SyncError::corrupt("range reply is short"))?
                        .to_vec();
                    self.verified(*id, kind, stored, &mut each)?;
                }
                continue;
            }
            let mut batch: Vec<(u64, (ObjectId, u32))> = Vec::new();
            let mut batch_bytes = 0u64;
            for entry in entries {
                let len = u64::from(entry.1.1);
                if !batch.is_empty()
                    && (batch.len() >= MAX_RANGES || batch_bytes + len > FETCH_BATCH)
                {
                    self.fetch_batch(pack, &batch, kind, &mut each).await?;
                    batch.clear();
                    batch_bytes = 0;
                }
                batch_bytes += len;
                batch.push(entry);
            }
            if !batch.is_empty() {
                self.fetch_batch(pack, &batch, kind, &mut each).await?;
            }
        }
        Ok(())
    }

    async fn fetch_batch(
        &mut self,
        pack: PackId,
        batch: &[(u64, (ObjectId, u32))],
        kind: ObjectKind,
        each: &mut impl FnMut(ObjectId, Vec<u8>, Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        let ranges: Vec<(u64, u32)> = batch
            .iter()
            .map(|(offset, (_, len))| (*offset, *len))
            .collect();
        let replies = self.ranges(pack, &ranges).await?;
        for ((_, (id, _)), stored) in batch.iter().zip(replies) {
            self.verified(*id, kind, stored, each)?;
        }
        Ok(())
    }

    /// `get_ranges`, with the reply checked to be exactly what was asked.
    async fn ranges(&mut self, pack: PackId, ranges: &[(u64, u32)]) -> Result<Vec<Vec<u8>>> {
        let replies = self.remote.get_ranges(pack, ranges).await?;
        if replies.len() != ranges.len()
            || replies
                .iter()
                .zip(ranges)
                .any(|(reply, (_, len))| reply.len() != *len as usize)
        {
            return Err(SyncError::corrupt("range reply does not match the request"));
        }
        self.bytes += replies.iter().map(|reply| reply.len() as u64).sum::<u64>();
        Ok(replies)
    }

    fn verified(
        &mut self,
        id: ObjectId,
        kind: ObjectKind,
        stored: Vec<u8>,
        each: &mut impl FnMut(ObjectId, Vec<u8>, Vec<u8>) -> Result<()>,
    ) -> Result<()> {
        let plain = open_verified(self.store.crypto(), id, kind, &stored)
            .map_err(|reason| SyncError::corrupt(format!("object {id}: {reason}")))?;
        self.objects += 1;
        each(id, stored, plain)
    }
}
