//! Client-driven garbage collection for remotes. A remote holds no key,
//! so the client works out what is live (retention over the remote's
//! snapshots, walked with its key), marks dead packs, and asks the
//! remote to sweep them: SSH and file remotes enforce the grace period
//! and upload leases themselves, completed by the conditional writes on
//! S3. Repacking remotely is left for later; only fully dead packs go.

use std::collections::{HashMap, HashSet};

use tidepack_core::{Entry, ObjectId, ObjectKind};
use tidepack_store::gc::{RetentionPolicy, retention_keep};
use tidepack_store::{PackId, PackInfo, RepoId, Store, open_remote_footer};

use crate::SyncTarget;
use crate::error::{Result, SyncError};
use crate::index::list_all_packs;
use crate::owner::list_remote_refs;
use crate::push::connect;
use crate::remote::Remote;

/// What one remote gc run did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RemoteGcReport {
    /// Packs found fully dead (the mark/sweep candidates).
    pub candidates: usize,
    /// Packs marked this run.
    pub marked: Vec<(PackId, u64)>,
    pub deleted: Vec<PackId>,
    /// Packs kept, with the reason (`grace`, `lease`, …).
    pub kept: Vec<(PackId, String)>,
    pub bytes_freed: u64,
    /// Set when this run deleted a whole repository.
    pub repo_deleted: bool,
}

/// Footers of every pack on the remote, opened (batch by batch) into
/// per-pack entries.
async fn remote_entries(
    store: &Store,
    remote: &dyn Remote,
    packs: &HashMap<PackId, PackInfo>,
) -> Result<HashMap<PackId, Vec<tidepack_store::PackEntry>>> {
    let mut out: HashMap<PackId, Vec<tidepack_store::PackEntry>> = HashMap::new();
    let mut ids: Vec<PackId> = packs.keys().copied().collect();
    ids.sort();
    for batch in ids.chunks(16) {
        let replies = remote.get_footers(batch).await?;
        if replies.len() != batch.len() {
            return Err(SyncError::corrupt("footer reply has the wrong count"));
        }
        for (id, blob) in replies {
            let Some(info) = packs.get(&id) else {
                return Err(SyncError::corrupt("footer reply is for another pack"));
            };
            let (_, entries) = open_remote_footer(store.crypto(), &id, info.size, &blob)
                .map_err(|error| SyncError::corrupt(format!("pack {id}: {error}")))?;
            out.insert(id, entries);
        }
    }
    Ok(out)
}

/// Run gc against one remote: retention over the snapshots the remote
/// holds, a live walk with this machine's key, then mark, then sweep
/// under the remote's own grace and lease rules.
pub async fn gc_remote(
    store: &Store,
    remote: &dyn Remote,
    target: &SyncTarget<'_>,
    retention: &RetentionPolicy,
    grace_ms: u64,
    dry_run: bool,
) -> Result<RemoteGcReport> {
    connect(store, remote, false).await?;
    let listed = list_remote_refs(store, remote, target.remote_name).await?;
    let heads: HashSet<ObjectId> = listed.iter().map(|row| row.state.snapshot).collect();
    let packs: HashMap<PackId, PackInfo> = list_all_packs(remote).await?.into_iter().collect();
    let entries = remote_entries(store, remote, &packs).await?;
    let remote_snapshots: HashSet<ObjectId> = entries
        .values()
        .flat_map(|list| list.iter())
        .filter(|entry| entry.kind == ObjectKind::Snapshot)
        .map(|entry| entry.id)
        .collect();
    let mut rows = store.db().snapshot_rows_all()?;
    let mut by_id: HashMap<ObjectId, &tidepack_store::SnapshotRow> =
        rows.iter().map(|row| (row.id, row)).collect();
    // Snapshots another machine pushed that this one lacks: pull each
    // such ref first, so the live walk below can walk their trees.
    // (Refusing would leave those packs unmarkable forever.)
    let missing_heads: Vec<_> = listed
        .iter()
        .filter(|row| !by_id.contains_key(&row.state.snapshot))
        .map(|row| row.state.clone())
        .collect();
    if !missing_heads.is_empty() {
        for state in &missing_heads {
            let pull_target = SyncTarget {
                remote_name: target.remote_name,
                ref_name: &state.name,
                machine_id: target.machine_id,
                machine_name: target.machine_name,
            };
            crate::pull::pull(store, remote, &pull_target).await?;
        }
        rows = store.db().snapshot_rows_all()?;
        by_id = rows.iter().map(|row| (row.id, row)).collect();
    }
    // Remote snapshots this machine still lacks (ancestors a pull could
    // not fetch because an earlier gc already removed packs between
    // them and the head): packs holding them stay live, conservatively.
    let unknown_snapshots: HashSet<ObjectId> = remote_snapshots
        .iter()
        .filter(|id| !by_id.contains_key(*id))
        .copied()
        .collect();
    let remote_rows: Vec<tidepack_store::SnapshotRow> = rows
        .into_iter()
        .filter(|row| remote_snapshots.contains(&row.id))
        .collect();
    let remote_kept: HashSet<ObjectId> = store.db().remote_ref_snapshots()?.into_iter().collect();
    let keep = retention_keep(
        &remote_rows,
        &heads,
        &remote_kept,
        retention,
        tidepack_store::store::now_ms(),
    );
    // Live walk over the kept snapshots this machine holds.
    let mut live: HashSet<ObjectId> = HashSet::new();
    let mut stack: Vec<ObjectId> = Vec::new();
    for id in &keep {
        live.insert(*id);
        let snapshot = store.get_snapshot(id)?;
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
        // A kept tree that cannot be read here aborts the run: marking
        // its subtree dead could delete live packs. (A pull brought
        // every kept snapshot's trees local; a failure here means a
        // concurrent local gc removed one underneath us.)
        let tree = store.get_tree(&tree_id)?;
        for entry in tree.entries() {
            match entry {
                Entry::Dir { tree, .. } => stack.push(*tree),
                Entry::File { chunks, .. } => live.extend(chunks.iter().copied()),
                Entry::Symlink { .. } => {}
            }
        }
    }
    let mut candidates: Vec<PackId> = Vec::new();
    for (pack, pack_entries) in &entries {
        let holds_unknown = pack_entries
            .iter()
            .any(|entry| unknown_snapshots.contains(&entry.id));
        if !holds_unknown && pack_entries.iter().all(|entry| !live.contains(&entry.id)) {
            candidates.push(*pack);
        }
    }
    candidates.sort();
    let mut report = RemoteGcReport {
        candidates: candidates.len(),
        ..RemoteGcReport::default()
    };
    if dry_run || candidates.is_empty() {
        return Ok(report);
    }
    // Sweep only packs an earlier run marked: read the marks first,
    // then mark this run's candidates. A push that lands between this
    // run's live computation and its sweep either holds an active lease
    // (the remote keeps everything then) or committed before the live
    // computation (its objects are live above).
    let pre_existing: HashSet<PackId> = remote
        .gc_marks(&candidates)
        .await?
        .into_iter()
        .map(|(pack, _)| pack)
        .collect();
    report.marked = remote.gc_mark(&candidates).await?;
    let sweepable: Vec<PackId> = candidates
        .iter()
        .copied()
        .filter(|pack| pre_existing.contains(pack))
        .collect();
    let waiting: Vec<PackId> = candidates
        .iter()
        .copied()
        .filter(|pack| !pre_existing.contains(pack))
        .collect();
    // A push that landed while this run computed liveness moved a
    // head: its snapshots were not in the live walk, so sweeping now
    // could delete packs it references. Re-list the heads and skip
    // the sweep entirely when they moved; the next run re-decides.
    let heads_moved = if sweepable.is_empty() {
        false
    } else {
        let now_listed = list_remote_refs(store, remote, target.remote_name).await?;
        let before: HashMap<&str, (u64, ObjectId)> = listed
            .iter()
            .map(|row| {
                (
                    row.state.name.as_str(),
                    (row.state.version, row.state.snapshot),
                )
            })
            .collect();
        now_listed
            .iter()
            .map(|row| {
                (
                    row.state.name.as_str(),
                    (row.state.version, row.state.snapshot),
                )
            })
            .collect::<HashMap<_, _>>()
            != before
    };
    let (deleted, mut kept) = if sweepable.is_empty() || heads_moved {
        (Vec::new(), Vec::new())
    } else {
        remote.gc_sweep(&sweepable, grace_ms).await?
    };
    if heads_moved {
        for pack in &sweepable {
            kept.push((*pack, "grace".to_owned()));
        }
    }
    for pack in waiting {
        kept.push((pack, "grace".to_owned()));
    }
    report.bytes_freed = deleted
        .iter()
        .map(|pack| packs.get(pack).map_or(0, |info| info.size))
        .sum();
    report.deleted = deleted;
    report.kept = kept;
    Ok(report)
}

/// Delete a whole repository from a remote, respecting the grace period
/// and upload leases: mark every pack, sweep, and only once nothing
/// remains remove the repository itself.
pub async fn delete_remote_repo(
    store: &Store,
    remote: &dyn Remote,
    repo_id: RepoId,
    grace_ms: u64,
) -> Result<RemoteGcReport> {
    connect(store, remote, false).await?;
    let info = remote.hello(repo_id).await?;
    if !info.exists {
        return Err(SyncError::NoRemoteRepo);
    }
    let sizes: HashMap<PackId, PackInfo> = list_all_packs(remote).await?.into_iter().collect();
    let packs: Vec<PackId> = sizes.keys().copied().collect();
    let mut report = RemoteGcReport {
        candidates: packs.len(),
        ..RemoteGcReport::default()
    };
    if packs.is_empty() {
        remote.gc_delete_repo().await?;
        report.repo_deleted = true;
        return Ok(report);
    }
    report.marked = remote.gc_mark(&packs).await?;
    let (mut deleted, mut kept) = remote.gc_sweep(&packs, grace_ms).await?;
    // An S3 sweep tombstones on its first pass; give the second phase
    // its chance in the same run when nothing else is holding packs
    // back.
    if !kept.is_empty() && kept.iter().all(|(_, why)| why == "tombstoned") {
        let (more_deleted, still_kept) = remote.gc_sweep(&packs, grace_ms).await?;
        deleted.extend(more_deleted);
        kept = still_kept;
    }
    report.bytes_freed = deleted
        .iter()
        .map(|pack| sizes.get(pack).map_or(0, |info| info.size))
        .sum();
    report.deleted = deleted;
    report.kept = kept;
    if report.kept.is_empty() {
        remote.gc_delete_repo().await?;
        report.repo_deleted = true;
    }
    Ok(report)
}
