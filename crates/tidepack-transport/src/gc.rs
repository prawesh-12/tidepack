//! Client-driven garbage collection for remotes. A remote holds no key,
//! so the client works out what is live (retention over the remote's
//! snapshots, walked with its key), marks dead packs, and asks the
//! remote to sweep them: SSH and file remotes enforce the grace period
//! and upload leases themselves, completed by the conditional writes on
//! S3. Repacking remotely is left for later; only fully dead packs go.

mod mark;

use std::collections::{HashMap, HashSet};

use tidepack_core::ObjectId;
use tidepack_store::gc::RetentionPolicy;
use tidepack_store::{PackId, PackInfo, RepoId, Store, open_remote_footer};

use crate::SyncTarget;
use crate::error::{Result, SyncError};
use crate::index::list_all_packs;
use crate::owner::open_listed_refs;
use crate::push::connect;
use crate::remote::Remote;
use tidepack_store::storage::{MAX_IDS, pack_set_digest, ref_set_digest};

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
        for ((id, blob), expected) in replies.into_iter().zip(batch) {
            if id != *expected {
                return Err(SyncError::corrupt("footer reply identifies another pack"));
            }
            let Some(info) = packs.get(&id) else {
                return Err(SyncError::corrupt("footer reply is for another pack"));
            };
            let (is_tree, entries) = open_remote_footer(store.crypto(), &id, info.size, &blob)
                .map_err(|error| SyncError::corrupt(format!("pack {id}: {error}")))?;
            if info.is_tree != is_tree {
                return Err(SyncError::corrupt(format!(
                    "pack {id} is listed with the wrong kind"
                )));
            }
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
    if !dry_run {
        remote.cleanup_ready().await?;
    }
    let refs = remote.list_refs().await?;
    let expected_refs = ref_set_digest(&refs);
    let listed = open_listed_refs(store, target.remote_name, refs)?;
    let heads: HashSet<ObjectId> = listed.iter().map(|row| row.state.snapshot).collect();
    let packs: HashMap<PackId, PackInfo> = list_all_packs(remote).await?.into_iter().collect();
    let entries = remote_entries(store, remote, &packs).await?;
    let candidates = mark::candidates(store, remote, &heads, &entries, retention).await?;
    let mut report = RemoteGcReport {
        candidates: candidates.len(),
        ..RemoteGcReport::default()
    };
    if dry_run {
        return Ok(report);
    }
    if candidates.is_empty() {
        remote.gc_sweep(&[], grace_ms, &expected_refs).await?;
    }
    for batch in candidates.chunks(MAX_IDS) {
        let previous: HashSet<_> = remote
            .gc_marks(batch)
            .await?
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        report.marked.extend(remote.gc_mark(batch).await?);
        let mut sweep = Vec::new();
        for &pack in batch {
            if previous.contains(&pack) {
                sweep.push(pack);
            } else {
                report.kept.push((pack, "grace".into()));
            }
        }
        let (deleted, kept) = remote.gc_sweep(&sweep, grace_ms, &expected_refs).await?;
        report.deleted.extend(deleted);
        report.kept.extend(kept);
    }
    report.bytes_freed = report
        .deleted
        .iter()
        .map(|pack| packs.get(pack).map_or(0, |info| info.size))
        .sum();
    Ok(report)
}

/// Delete a whole repository from a remote, respecting the grace period
/// and upload leases. All packs stay readable until the repository retires.
pub async fn delete_remote_repo(
    _store: &Store,
    remote: &dyn Remote,
    repo_id: RepoId,
    grace_ms: u64,
) -> Result<RemoteGcReport> {
    let info = remote.hello(repo_id).await?;
    if info.protocol != crate::remote::PROTOCOL {
        return Err(SyncError::ProtocolMismatch {
            ours: crate::remote::PROTOCOL,
            remote: info.protocol,
            version: info.tool_version,
        });
    }
    if !info.exists {
        return Err(SyncError::NoRemoteRepo);
    }
    remote.cleanup_ready().await?;
    let refs = remote.cleanup_refs().await?;
    let sizes = remote.teardown_inventory().await?;
    let packs: Vec<_> = sizes.keys().copied().collect();
    let mut report = RemoteGcReport {
        candidates: packs.len(),
        ..RemoteGcReport::default()
    };
    for batch in packs.chunks(MAX_IDS) {
        report.marked.extend(remote.gc_mark(batch).await?);
    }
    let (_, kept) = remote
        .gc_delete_repo(&pack_set_digest(&packs), grace_ms, &refs)
        .await?;
    if kept.is_empty() {
        report.repo_deleted = true;
        report.bytes_freed = sizes.values().map(|info| info.size).sum();
        report.deleted = packs;
    } else {
        // A peer can send a single blocker when the inventory exceeds one
        // frame. The whole repository was retained, including eligible packs.
        let mut reasons: HashMap<_, _> = kept.into_iter().collect();
        report.kept = packs
            .into_iter()
            .map(|id| {
                (
                    id,
                    reasons
                        .remove(&id)
                        .unwrap_or_else(|| "repository retained".into()),
                )
            })
            .collect();
    }
    Ok(report)
}
