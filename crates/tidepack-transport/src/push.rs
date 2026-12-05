//! Push: send a remote what it lacks for a ref's new snapshots, in an
//! order that keeps every object it holds complete, then move its ref by
//! compare-and-swap.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tidepack_core::ObjectId;
use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::storage::MAX_IDS;
use tidepack_store::{
    CasOutcome, CasRequest, KeyFile, Lease, PACK_TARGET, PackId, RefState, Store, seal_ref_record,
};
use tokio::task::JoinSet;

use crate::SyncTarget;
use crate::error::{Result, SyncError};
use crate::index::{hidden, read_remote_ref, record_seen, refresh_index};
use crate::plan::{Outgoing, PackChoice, Packer, choose, group_chunks};
use crate::remote::{PROTOCOL, Remote};
use crate::walk::{chain_until, is_ancestor, missing_on_remote};

/// An upload lease lasts this long…
pub const LEASE_TTL: Duration = Duration::from_secs(60 * 60);
/// …and is renewed once it is this old.
pub const LEASE_RENEW_AFTER: Duration = Duration::from_secs(20 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushOptions {
    /// New packs are sealed near this many entry bytes.
    pub pack_target: u64,
    /// At most this many data packs are uploading at once.
    pub in_flight: usize,
}

impl Default for PushOptions {
    fn default() -> Self {
        Self {
            pack_target: PACK_TARGET,
            in_flight: 4,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PushReport {
    /// The snapshot the remote ref points at now.
    pub snapshot: Option<ObjectId>,
    /// The remote already had it; nothing was sent.
    pub up_to_date: bool,
    /// The remote ref's version after the push.
    pub version: u64,
    /// New snapshots the remote didn't have.
    pub snapshots: usize,
    /// Trees the walk decoded (only missing ones are).
    pub trees_visited: usize,
    pub trees_sent: usize,
    pub chunks_sent: usize,
    pub packs_sent: usize,
    /// Of `packs_sent`, local packs sent whole.
    pub whole_packs: usize,
    pub objects_sent: usize,
    pub bytes_sent: u64,
}

/// Start a session; with `create`, make the repository on an empty remote.
pub(crate) async fn connect(store: &Store, remote: &dyn Remote, create: bool) -> Result<()> {
    let info = remote.hello(store.repo_id()).await?;
    if info.protocol != PROTOCOL {
        return Err(SyncError::ProtocolMismatch {
            ours: PROTOCOL,
            remote: info.protocol,
            version: info.tool_version,
        });
    }
    if info.exists {
        return Ok(());
    }
    if !create {
        return Err(SyncError::NoRemoteRepo);
    }
    let sealed_config = store.db().meta().sealed_config.clone();
    let key_files = KeyFile::read_all(store.dirs())?;
    remote
        .init_repo(store.repo_id(), sealed_config, key_files)
        .await
}

/// Push `target.ref_name` to the remote.
pub async fn push(
    store: &Store,
    remote: Arc<dyn Remote>,
    target: &SyncTarget<'_>,
    options: PushOptions,
) -> Result<PushReport> {
    let local = store
        .db()
        .read_ref(target.ref_name, store.crypto())?
        .ok_or_else(|| SyncError::NoLocalRef {
            name: target.ref_name.to_string(),
        })?;
    connect(store, remote.as_ref(), true).await?;
    let mut lease = Leased {
        lease: remote.acquire_upload_lease(LEASE_TTL).await?,
        renewed: Instant::now(),
    };
    let result = push_leased(store, &remote, target, options, &local, &mut lease).await;
    if let Err(error) = remote.release_lease(lease.lease).await {
        // The lease expires by itself; gc only waits a little longer.
        tracing::warn!(%error, "could not release the upload lease");
    }
    result
}

async fn push_leased(
    store: &Store,
    remote: &Arc<dyn Remote>,
    target: &SyncTarget<'_>,
    options: PushOptions,
    local: &RefState,
    lease: &mut Leased,
) -> Result<PushReport> {
    let name = target.ref_name;
    refresh_index(store, remote.as_ref(), target.remote_name).await?;
    let remote_state = read_remote_ref(store, remote.as_ref(), target.remote_name, name).await?;
    let head = local.snapshot;
    let mut report = PushReport {
        snapshot: Some(head),
        ..PushReport::default()
    };

    if let Some(state) = &remote_state {
        if state.snapshot == head {
            record_seen(store, target.remote_name, name, state)?;
            report.up_to_date = true;
            report.version = state.version;
            return Ok(report);
        }
        if !is_ancestor(store, state.snapshot, head)? {
            return Err(SyncError::Diverged {
                name: name.to_string(),
                local: head,
                remote: state.snapshot,
            });
        }
    }

    // The new snapshots: back from the head to the remote's head, or to a
    // snapshot the remote holds already (pushed under another ref).
    let remote_head = remote_state.as_ref().map(|state| state.snapshot);
    let snapshots = chain_until(store, head, |id| {
        Ok(Some(id) == remote_head
            || store.remote_lookup_many(target.remote_name, &[id])?[0].is_some())
    })?;
    let mut roots = Vec::new();
    for id in &snapshots {
        let snapshot = store.get_snapshot(id)?;
        roots.push(snapshot.root);
        roots.extend(snapshot.sessions);
    }
    let missing = missing_on_remote(store, target.remote_name, &roots)?;
    report.snapshots = snapshots.len();
    report.trees_visited = missing.trees_visited;
    report.trees_sent = missing.trees.len();
    report.chunks_sent = missing.chunks.len();

    // Data first. Whole packs where most of a pack is missing and the
    // remote lacks it; new packs of just the missing chunks otherwise.
    let groups = group_chunks(store, &missing.chunks)?.groups;
    let candidates: Vec<PackId> = groups
        .iter()
        .filter(|(_, group)| choose(&group.pack_entries, &group.missing) == PackChoice::Whole)
        .map(|(pack, _)| *pack)
        .collect();
    let remote_has = has_packs(remote.as_ref(), &candidates).await?;
    let mut whole = Vec::new();
    let mut copies = Vec::new();
    for (pack, group) in groups {
        match candidates.binary_search(&pack) {
            Ok(at) if remote_has[at] => {}
            Ok(_) => whole.push(Outgoing::Local {
                id: pack,
                path: store.dirs().pack_path(&pack),
                objects: group.pack_entries.len(),
            }),
            Err(_) => copies.extend(group.missing.into_iter().map(|entry| (pack, entry))),
        }
    }
    report.whole_packs = whole.len();
    let mut whole = whole.into_iter();
    let mut packer = Packer::new(store, false, options.pack_target, copies);
    let mut next_data = || -> Result<Option<Outgoing>> {
        match whole.next() {
            Some(pack) => Ok(Some(pack)),
            None => Ok(packer.next_pack()?.map(Outgoing::Built)),
        }
    };
    send(
        remote,
        &mut next_data,
        options.in_flight.max(1),
        lease,
        &mut report,
    )
    .await?;

    // Then trees, children before parents, and the snapshots, oldest
    // first, one pack at a time: a pack is sent only after every pack
    // before it landed, so the remote never holds a tree without its
    // children.
    let mut ordered = missing.trees;
    ordered.extend(snapshots.iter().copied());
    let mut packer = Packer::for_objects(store, true, options.pack_target, &ordered)?;
    let mut next_tree =
        || -> Result<Option<Outgoing>> { Ok(packer.next_pack()?.map(Outgoing::Built)) };
    send(remote, &mut next_tree, 1, lease, &mut report).await?;

    // Finally the ref.
    let new_state = RefState {
        name: name.clone(),
        snapshot: head,
        version: remote_state.as_ref().map_or(1, |state| state.version + 1),
        fence: remote_state.as_ref().map_or(0, |state| state.fence),
        owner: remote_state.as_ref().and_then(|state| state.owner.clone()),
        owner_name: remote_state
            .as_ref()
            .and_then(|state| state.owner_name.clone()),
        lease_ms: remote_state
            .as_ref()
            .map_or(DEFAULT_LEASE_MS, |state| state.lease_ms),
    };
    let outcome = remote
        .cas_ref(CasRequest {
            hidden: hidden(store, name),
            expect_version: remote_state.as_ref().map(|state| state.version),
            machine: target.machine_id.to_owned(),
            fence: new_state.fence,
            new_sealed: seal_ref_record(store.crypto(), &new_state)?,
            expect_new_fence: new_state.fence,
        })
        .await?;
    match outcome {
        CasOutcome::Ok { version, fence }
            if version == new_state.version && fence == new_state.fence =>
        {
            record_seen(store, target.remote_name, name, &new_state)?;
            report.version = version;
            Ok(report)
        }
        CasOutcome::Ok { .. } => Err(SyncError::corrupt(
            "the remote stored other numbers than the sealed record holds",
        )),
        // Nothing is lost: the packs stay, and gc handles them if no ref
        // ever reaches them.
        CasOutcome::Conflict { .. } => Err(SyncError::Conflict {
            name: name.to_string(),
        }),
    }
}

async fn has_packs(remote: &dyn Remote, ids: &[PackId]) -> Result<Vec<bool>> {
    let mut out = Vec::with_capacity(ids.len());
    for batch in ids.chunks(MAX_IDS) {
        let flags = remote.has_packs(batch).await?;
        if flags.len() != batch.len() {
            return Err(SyncError::corrupt("has_packs reply has the wrong count"));
        }
        out.extend(flags);
    }
    Ok(out)
}

struct Leased {
    lease: Lease,
    renewed: Instant,
}

impl Leased {
    async fn renew_if_due(&mut self, remote: &dyn Remote) -> Result<()> {
        if self.renewed.elapsed() >= LEASE_RENEW_AFTER {
            self.lease = remote.renew_lease(&self.lease, LEASE_TTL).await?;
            self.renewed = Instant::now();
        }
        Ok(())
    }
}

/// Upload every pack `next` yields, at most `in_flight` at a time. Returns
/// once all of them landed. After a failure no new upload starts, but the
/// ones already in flight are waited for, so the remote holds a settled
/// set of packs when this returns the error.
async fn send(
    remote: &Arc<dyn Remote>,
    next: &mut dyn FnMut() -> Result<Option<Outgoing>>,
    in_flight: usize,
    lease: &mut Leased,
    report: &mut PushReport,
) -> Result<()> {
    let mut tasks = JoinSet::new();
    let mut drained = false;
    let mut failed: Option<SyncError> = None;
    loop {
        while failed.is_none() && !drained && tasks.len() < in_flight {
            let pack =
                match next().and_then(|pack| pack.map(|p| p.read().map(|b| (p, b))).transpose()) {
                    Ok(Some(pack)) => pack,
                    Ok(None) => {
                        drained = true;
                        break;
                    }
                    Err(error) => {
                        failed = Some(error);
                        break;
                    }
                };
            let (pack, bytes) = pack;
            let remote = remote.clone();
            tasks.spawn(async move {
                let len = bytes.len() as u64;
                let result = remote.put_pack(pack.id(), bytes).await;
                // The pack (and a built pack's file) lives until it landed.
                (pack.objects(), len, result)
            });
        }
        let Some(joined) = tasks.join_next().await else {
            return failed.map_or(Ok(()), Err);
        };
        let outcome = joined
            .map_err(|error| SyncError::Task(error.to_string()))
            .and_then(|(objects, len, result)| result.map(|()| (objects, len)));
        match outcome {
            Ok((objects, len)) => {
                report.packs_sent += 1;
                report.objects_sent += objects;
                report.bytes_sent += len;
                if failed.is_none()
                    && let Err(error) = lease.renew_if_due(remote.as_ref()).await
                {
                    failed = Some(error);
                }
            }
            Err(error) => {
                failed.get_or_insert(error);
            }
        }
    }
}
