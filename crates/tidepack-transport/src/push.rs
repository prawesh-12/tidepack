//! Push: send a remote what it lacks for a ref's new snapshots, in an
//! order that keeps every object it holds complete, then move its ref by
//! compare-and-swap.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tidepack_core::{ObjectId, RefName};
use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::storage::MAX_IDS;
use tidepack_store::{
    CasOutcome, CasRequest, CommitOutcome, CommitRequest, KeyFile, Lease, MetaChange, OwnerChange,
    PACK_TARGET, PackId, RefState, RefUpdate, RemoteRef, Store, seal_ref_record,
};
use tokio::task::JoinSet;

use crate::SyncTarget;
use crate::error::{Result, SyncError, printable};
use crate::index::{check_remote_ref, hidden, read_remote_ref, record_seen};
use crate::plan::{Outgoing, PackChoice, Packer, choose, group_chunks};
use crate::remote::{PROTOCOL, Remote};
use crate::walk::{chain_until, is_ancestor};

/// An upload lease lasts this long…
pub const LEASE_TTL: Duration = Duration::from_secs(60 * 60);
/// …and is renewed once it is this old.
pub const LEASE_RENEW_AFTER: Duration = Duration::from_secs(20 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushOptions {
    /// New packs are sealed near this many entry bytes.
    pub pack_target: u64,
    /// At most this many data packs are uploading at once.
    pub in_flight: usize,
    /// Give up ownership in the same compare-and-swap that moves the
    /// ref (a handoff): the ref ends released, fence raised by one, and
    /// this machine's local copy mirrors that.
    pub release: bool,
    /// When set, push proceeds only if the local ref still heads at
    /// this snapshot (the head a secret scan just covered); a hook
    /// snap landing in between fails the push instead of sending
    /// unscanned bytes.
    pub expected_head: Option<ObjectId>,
    /// How long one upload lease lasts. A background task renews it at
    /// `lease_ttl / 6` independently of upload progress, and the push
    /// aborts uncommitted if renewal has been failing for over half
    /// the TTL (the lease may already have expired for gc).
    pub lease_ttl: Duration,
    /// Opportunistic renewal point during the upload loop, kept as a
    /// second path beside the background heartbeat.
    pub lease_renew_after: Duration,
    /// A reviewed remote state this push must still find: checked
    /// before any KEY file is published, again at the leased read, and
    /// carried into the final CAS as its expected version.
    pub expected_remote: Option<RemoteExpect>,
    /// The exact KEY wraps this push may publish, frozen by the caller
    /// under the store lock. `None` reads the store's current keys at
    /// connect time (unreviewed pushes only).
    pub key_files: Option<Vec<KeyFile>>,
}

/// The reviewed state of a remote ref a guided operation binds to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteExpect {
    /// The repository or the ref does not exist yet.
    Absent,
    /// Exactly this record.
    At {
        version: u64,
        fence: u64,
        snapshot: ObjectId,
        owner: Option<String>,
    },
}

fn describe_expect(expect: &RemoteExpect) -> String {
    match expect {
        RemoteExpect::Absent => "absent".to_string(),
        RemoteExpect::At {
            version,
            fence,
            snapshot,
            owner,
            ..
        } => format!(
            "version {version}, fence {fence}, snapshot {}, {}",
            snapshot.short(),
            match owner {
                None => "unowned",
                Some(_) => "owned",
            }
        ),
    }
}

fn describe_found(found: Option<&RefState>) -> String {
    match found {
        None => "absent".to_string(),
        Some(state) => format!(
            "version {}, fence {}, snapshot {}, {}",
            state.version,
            state.fence,
            state.snapshot.short(),
            match &state.owner {
                None => "unowned".to_string(),
                Some(_) => match printable(state.owner_name.clone()) {
                    Some(name) => format!("owned by {name}"),
                    None => "owned by another machine".to_string(),
                },
            }
        ),
    }
}

/// Authenticate a CAS conflict reply against a reviewed expectation
/// (D2): re-open the returned row (or re-read the ref), and only then
/// decide. A mismatch is `RemoteMoved`; an unchanged tuple keeps the
/// backend's refusal; unverifiable evidence propagates as itself,
/// never as success or as movement.
async fn expect_conflict(
    store: &Store,
    remote: &dyn Remote,
    target: &SyncTarget<'_>,
    expect: &RemoteExpect,
    current: Option<RemoteRef>,
) -> Result<SyncError> {
    let found = match current {
        Some(row) => check_remote_ref(store, target.remote_name, target.ref_name, Some(&row))?,
        None => read_remote_ref(store, remote, target.remote_name, target.ref_name).await?,
    };
    Ok(match check_remote_expect(expect, found.as_ref()) {
        Ok(()) => SyncError::Conflict {
            name: target.ref_name.to_string(),
        },
        Err(error) => error,
    })
}

/// Compare a freshly read remote ref with a reviewed expectation.
pub fn check_remote_expect(expect: &RemoteExpect, found: Option<&RefState>) -> Result<()> {
    let matches = match (expect, found) {
        (RemoteExpect::Absent, None) => true,
        (
            RemoteExpect::At {
                version,
                fence,
                snapshot,
                owner,
            },
            Some(state),
        ) => {
            state.version == *version
                && state.fence == *fence
                && state.snapshot == *snapshot
                && state.owner.as_deref() == owner.as_deref()
        }
        _ => false,
    };
    if matches {
        Ok(())
    } else {
        Err(SyncError::RemoteMoved {
            expected: describe_expect(expect),
            found: describe_found(found),
        })
    }
}

impl Default for PushOptions {
    fn default() -> Self {
        Self {
            pack_target: PACK_TARGET,
            in_flight: 4,
            release: false,
            expected_head: None,
            lease_ttl: LEASE_TTL,
            lease_renew_after: LEASE_RENEW_AFTER,
            expected_remote: None,
            key_files: None,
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
    /// The push released ownership in its compare-and-swap.
    pub released: bool,
    /// The ref's fence after the push.
    pub fence: u64,
}

/// Start a session; with `create`, make the repository on an empty remote.
pub async fn connect(store: &Store, remote: &dyn Remote, create: bool) -> Result<()> {
    connect_with_keys(store, remote, create, None).await
}

/// Like [`connect`], publishing exactly `inventory` when given instead
/// of re-reading the store's keys: a reviewed push travels with the
/// wraps its review froze, so a key enrolled after consent never
/// reaches the remote under that consent.
pub(crate) async fn connect_with_keys(
    store: &Store,
    remote: &dyn Remote,
    create: bool,
    inventory: Option<&[KeyFile]>,
) -> Result<()> {
    let info = remote.hello(store.repo_id()).await?;
    if info.protocol != PROTOCOL {
        return Err(SyncError::ProtocolMismatch {
            ours: PROTOCOL,
            remote: info.protocol,
            version: info.tool_version,
        });
    }
    let inventory = || -> Result<Vec<KeyFile>> {
        match inventory {
            Some(files) => Ok(files.to_vec()),
            None => KeyFile::read_all(store.dirs()).map_err(Into::into),
        }
    };
    if info.exists {
        if create {
            // A key added since the repository was created reaches the
            // remote on the next push, not only at creation.
            let known: std::collections::HashSet<String> = remote
                .key_files()
                .await?
                .into_iter()
                .map(|key| key.name)
                .collect();
            for key_file in inventory()? {
                key_file.check()?;
                if !known.contains(&key_file.name) {
                    remote.put_key_file(key_file).await?;
                }
            }
        }
        return Ok(());
    }
    if !create {
        return Err(SyncError::NoRemoteRepo);
    }
    let sealed_config = store.db().meta().sealed_config.clone();
    let key_files = inventory()?;
    for key_file in &key_files {
        key_file.check()?;
    }
    remote
        .init_repo(store.repo_id(), sealed_config, key_files)
        .await
}

/// A push failure classified by how far publication got: whether
/// the final CAS may already have been sent (its reply lost), and
/// when the CAS landed but local recording failed, the achieved
/// `(version, fence)` tuple. Failures before the CAS are definite:
/// nothing was published, however much was uploaded.
#[derive(Debug)]
pub struct PushFailure {
    pub error: SyncError,
    pub cas_may_have_sent: bool,
    pub achieved: Option<(u64, u64)>,
}

impl PushFailure {
    /// Fold into the plain error type: an achieved tuple becomes
    /// [`SyncError::Published`], anything else is the error itself.
    pub fn into_error(self) -> SyncError {
        match self.achieved {
            Some((version, fence)) => SyncError::Published {
                version,
                fence,
                source: Box::new(self.error),
            },
            None => self.error,
        }
    }
}

/// Publication progress shared between the push body and its lease.
#[derive(Debug, Default)]
struct PushProgress {
    cas_sent: std::sync::atomic::AtomicBool,
    achieved: Mutex<Option<(u64, u64)>>,
}

/// Push `target.ref_name` to the remote.
pub async fn push(
    store: &Store,
    remote: Arc<dyn Remote>,
    target: &SyncTarget<'_>,
    options: PushOptions,
) -> Result<PushReport> {
    push_classified(store, remote, target, options)
        .await
        .map_err(PushFailure::into_error)
}

/// Like [`push`], but the failure says whether the CAS may have
/// been sent and carries the achieved tuple when recording failed
/// after the CAS landed.
#[expect(
    clippy::result_large_err,
    reason = "SyncError is this crate's universal error type; boxing the failure would only move the size"
)]
pub async fn push_classified(
    store: &Store,
    remote: Arc<dyn Remote>,
    target: &SyncTarget<'_>,
    options: PushOptions,
) -> Result<PushReport, PushFailure> {
    let progress = Arc::new(PushProgress::default());
    match push_inner(store, remote, target, options, progress.clone()).await {
        Ok(report) => Ok(report),
        Err(error) => Err(PushFailure {
            cas_may_have_sent: progress.cas_sent.load(std::sync::atomic::Ordering::SeqCst),
            achieved: *progress
                .achieved
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
            error,
        }),
    }
}

async fn push_inner(
    store: &Store,
    remote: Arc<dyn Remote>,
    target: &SyncTarget<'_>,
    options: PushOptions,
    progress: Arc<PushProgress>,
) -> Result<PushReport> {
    let local = store
        .db()
        .read_ref(target.ref_name, store.crypto())?
        .ok_or_else(|| SyncError::NoLocalRef {
            name: target.ref_name.to_string(),
        })?;
    if let Some(expected) = options.expected_head
        && local.snapshot != expected
    {
        return Err(SyncError::HeadMoved {
            name: target.ref_name.to_string(),
        });
    }
    // One checked observation of the authority before anything is
    // published: a reviewed expectation is compared against the
    // authenticated ref, and a demanded-absent repository against
    // everything this machine has authenticated for the endpoint.
    // A vanished repository with prior observations is a rollback,
    // never a fresh start, so no key, pack or lease is written first.
    match connect(store, remote.as_ref(), false).await {
        Ok(()) => {
            if let Some(expect) = &options.expected_remote {
                let found =
                    read_remote_ref(store, remote.as_ref(), target.remote_name, target.ref_name)
                        .await?;
                check_remote_expect(expect, found.as_ref())?;
            }
        }
        Err(SyncError::NoRemoteRepo) => {
            crate::index::check_remote_absent(store, target.remote_name, target.ref_name)?;
            if let Some(expect) = &options.expected_remote {
                check_remote_expect(expect, None)?;
            }
        }
        Err(error) => return Err(error),
    }
    connect_with_keys(store, remote.as_ref(), true, options.key_files.as_deref()).await?;
    let mut lease = Leased::acquire(&remote, options.clone(), progress).await?;
    let result = push_or_side(store, &remote, target, options, &local, &mut lease).await;
    lease.finish(remote.as_ref()).await;
    result
}

/// Push the ref; if it was handed off since this machine held it, push
/// the snapshot to a side ref instead and report that as an error.
async fn push_or_side(
    store: &Store,
    remote: &Arc<dyn Remote>,
    target: &SyncTarget<'_>,
    options: PushOptions,
    local: &RefState,
    lease: &mut Leased,
) -> Result<PushReport> {
    let owned = match push_leased(
        store,
        remote,
        target,
        options.clone(),
        local.snapshot,
        lease,
        true,
    )
    .await?
    {
        Pushed::Done(report) => return Ok(report),
        Pushed::Fenced(owned) => owned,
    };
    // A reviewed push never redirects into a side-ref handoff: the
    // movement is reported as the expectation failure it is.
    if let Some(expect) = &options.expected_remote {
        return Err(SyncError::RemoteMoved {
            expected: describe_expect(expect),
            found: describe_found(Some(&owned)),
        });
    }
    let owner_name = printable(owned.owner.as_ref().and(owned.owner_name.clone()));
    // A remote ref only ever moves forward, so a head this machine saw
    // there is still in its history: nothing needs keeping.
    let seen = crate::index::seen_remote_ref(store, target.remote_name, target.ref_name)?;
    if let Some(seen) = seen
        && is_ancestor(store, local.snapshot, seen.snapshot)?
    {
        keep_locally(store, target.ref_name, None, local.snapshot, &owned)?;
        return Err(SyncError::Fenced {
            name: target.ref_name.to_string(),
            owner_name,
            side_ref: None,
        });
    }
    let (side, holds_head) = side_ref_for(store, remote.as_ref(), target, local.snapshot).await?;
    let side_target = SyncTarget {
        ref_name: &side,
        ..*target
    };
    if !holds_head
        && let Pushed::Fenced(_) = push_leased(
            store,
            remote,
            &side_target,
            PushOptions {
                release: false,
                ..options
            },
            local.snapshot,
            lease,
            false,
        )
        .await?
    {
        return Err(SyncError::corrupt("a side ref carries a fence"));
    }
    keep_locally(store, target.ref_name, Some(&side), local.snapshot, &owned)?;
    Err(SyncError::Fenced {
        name: target.ref_name.to_string(),
        owner_name,
        side_ref: Some(side.to_string()),
    })
}

/// The remote already has the head, but a releasing push still owes the
/// release: move the ref with owner change `Release` and nothing else.
#[expect(
    clippy::too_many_arguments,
    reason = "the release-only CAS needs the full leased-push context"
)]
async fn release_only(
    store: &Store,
    remote: &Arc<dyn Remote>,
    target: &SyncTarget<'_>,
    state: &RefState,
    held: u64,
    mut report: PushReport,
    lease: &Leased,
    expected: Option<&RemoteExpect>,
) -> Result<Pushed> {
    let name = target.ref_name;
    let mut new_state = state.clone();
    new_state.version += 1;
    new_state.fence += 1;
    new_state.owner = None;
    new_state.owner_name = None;
    new_state.lease_ms = DEFAULT_LEASE_MS;
    let outcome = lease
        .publish(
            remote.as_ref(),
            CasRequest {
                hidden: hidden(store, name),
                expect_version: Some(state.version),
                machine: target.machine_id.to_owned(),
                fence: held,
                new_sealed: seal_ref_record(store.crypto(), &new_state)?,
                expect_new_fence: new_state.fence,
                owner_change: Some(OwnerChange::Release),
                force: false,
            },
        )
        .await?;
    match outcome {
        CasOutcome::Ok { version, fence }
            if version == new_state.version && fence == new_state.fence =>
        {
            lease.achieved(version, fence);
            mirror_released(store, name, &new_state)?;
            record_seen(store, target.remote_name, name, &new_state)?;
            report.up_to_date = true;
            report.version = version;
            report.fence = fence;
            report.released = true;
            Ok(Pushed::Done(report))
        }
        CasOutcome::Ok { .. } => Err(SyncError::corrupt(
            "the remote stored other numbers than the sealed record holds",
        )),
        CasOutcome::Conflict { current } => {
            if let Some(expect) = expected {
                return Err(expect_conflict(
                    store,
                    remote.as_ref(),
                    target,
                    expect,
                    current.clone(),
                )
                .await?);
            }
            Err(SyncError::Conflict {
                name: name.to_string(),
            })
        }
        CasOutcome::Fenced { current } => {
            let opened = check_remote_ref(store, target.remote_name, name, Some(&current))?
                .ok_or_else(|| SyncError::corrupt("fenced reply without a ref"))?;
            if opened.fence <= held {
                return Err(SyncError::corrupt("fenced reply with a lower fence"));
            }
            Ok(Pushed::Fenced(opened))
        }
    }
}

/// After a releasing push: the local ref takes the released ownership
/// (owner none, raised fence), so later snapshots here go to a side ref.
fn mirror_released(store: &Store, name: &RefName, released: &RefState) -> Result<()> {
    let txn = store.begin_write()?;
    let local = store.db().read_ref(name, store.crypto())?;
    let mirror = local
        .and_then(|local| Some((local.adopt_ownership(released)?, local)))
        .map(|(ownership, local)| RefUpdate {
            name: name.clone(),
            expect_version: Some(local.version),
            new_snapshot: local.snapshot,
            ownership: Some(ownership),
        });
    let outcome = txn.commit(CommitRequest {
        ref_update: mirror,
        ..CommitRequest::default()
    })?;
    match outcome {
        CommitOutcome::Committed { .. } => Ok(()),
        CommitOutcome::RefConflict { .. } => Err(SyncError::Conflict {
            name: name.to_string(),
        }),
    }
}

/// What [`push_leased`] did.
enum Pushed {
    Done(PushReport),
    /// The ref's fence is above the one this machine holds; nothing moved.
    Fenced(RefState),
}

/// Side refs tried before giving up.
const MAX_SIDE_REFS: u32 = 10_000;

/// The side ref a fenced push goes to: this machine's active one if the
/// remote's copy of it is on `head`'s line, else the first name free both
/// here and on the remote. The flag says the remote's copy already holds
/// `head`, so there is nothing to send.
async fn side_ref_for(
    store: &Store,
    remote: &dyn Remote,
    target: &SyncTarget<'_>,
    head: ObjectId,
) -> Result<(RefName, bool)> {
    let name = target.ref_name;
    if let Some(active) = store.active_side_ref(name)? {
        match read_remote_ref(store, remote, target.remote_name, &active).await? {
            None => return Ok((active, false)),
            Some(state) if is_ancestor(store, head, state.snapshot)? => return Ok((active, true)),
            Some(state) if is_ancestor(store, state.snapshot, head)? => {
                return Ok((active, false));
            }
            Some(_) => {}
        }
    }
    for n in 1..=MAX_SIDE_REFS {
        let side = name.side(target.machine_name, n);
        let here = store.db().read_ref(&side, store.crypto())?;
        if here.is_none()
            && read_remote_ref(store, remote, target.remote_name, &side)
                .await?
                .is_none()
        {
            return Ok((side, false));
        }
    }
    Err(SyncError::Conflict {
        name: format!("{name} (every side ref name is taken)"),
    })
}

/// After a fenced push: the local ref takes the remote's owner, so later
/// snapshots here go to a side ref; with `side`, that side ref holds
/// `head` too and becomes the active one.
fn keep_locally(
    store: &Store,
    name: &RefName,
    side: Option<&RefName>,
    head: ObjectId,
    owned: &RefState,
) -> Result<()> {
    let txn = store.begin_write()?;
    let mut updates = Vec::new();
    let mut meta = Vec::new();
    if let Some(side) = side {
        let side_state = store.db().read_ref(side, store.crypto())?;
        match side_state {
            None => updates.push(RefUpdate {
                name: side.clone(),
                expect_version: None,
                new_snapshot: head,
                ownership: None,
            }),
            Some(state) if state.snapshot != head && is_ancestor(store, state.snapshot, head)? => {
                updates.push(RefUpdate {
                    name: side.clone(),
                    expect_version: Some(state.version),
                    new_snapshot: head,
                    ownership: None,
                });
            }
            Some(_) => {}
        }
        meta.push(MetaChange::ActiveSideRef {
            of: name.clone(),
            side: Some(side.clone()),
        });
    }
    let local = store.db().read_ref(name, store.crypto())?;
    let mirror = local
        .and_then(|local| Some((local.adopt_ownership(owned)?, local)))
        .map(|(ownership, local)| RefUpdate {
            name: name.clone(),
            expect_version: Some(local.version),
            new_snapshot: local.snapshot,
            ownership: Some(ownership),
        });
    let outcome = txn.commit(CommitRequest {
        ref_update: mirror,
        extra_ref_updates: updates,
        meta,
        ..CommitRequest::default()
    })?;
    match outcome {
        CommitOutcome::Committed { .. } => Ok(()),
        CommitOutcome::RefConflict { .. } => Err(SyncError::Conflict {
            name: name.to_string(),
        }),
    }
}

async fn push_leased(
    store: &Store,
    remote: &Arc<dyn Remote>,
    target: &SyncTarget<'_>,
    options: PushOptions,
    head: ObjectId,
    lease: &mut Leased,
    track_achieved: bool,
) -> Result<Pushed> {
    let name = target.ref_name;
    let held = crate::index::seen_remote_ref(store, target.remote_name, name)?
        .map_or(0, |seen| seen.fence);
    let remote_state = read_remote_ref(store, remote.as_ref(), target.remote_name, name).await?;
    if let Some(expect) = &options.expected_remote {
        check_remote_expect(expect, remote_state.as_ref())?;
    }
    // When this store itself is the remote (a claim made locally, as
    // `resume` does there), the local ref's own ownership is the proof
    // of the held fence: no remote_refs row was ever written for it.
    let held = match (&remote_state, store.db().read_ref(name, store.crypto())?) {
        (Some(remote), Some(local))
            if local.owner.as_deref() == Some(target.machine_id)
                && local.fence == remote.fence
                && local.snapshot == remote.snapshot =>
        {
            held.max(local.fence)
        }
        _ => held,
    };
    let mut report = PushReport {
        snapshot: Some(head),
        ..PushReport::default()
    };

    if let Some(state) = &remote_state {
        if state.snapshot == head {
            crate::index::refresh_index(store, remote.as_ref(), target.remote_name).await?;
            if options.release {
                // Nothing to send, but the handoff still owes the
                // release: fence checks first, then the same release a
                // sending push would ride on.
                if state.fence < held {
                    return Err(SyncError::RemoteTampered {
                        name: name.to_string(),
                        reason: format!("its fence went back from {held} to {}", state.fence),
                    });
                }
                if state.fence > held {
                    return Ok(Pushed::Fenced(state.clone()));
                }
                return release_only(
                    store,
                    remote,
                    target,
                    state,
                    held,
                    report,
                    lease,
                    options.expected_remote.as_ref(),
                )
                .await;
            }
            record_seen(store, target.remote_name, name, state)?;
            report.up_to_date = true;
            report.version = state.version;
            report.fence = state.fence;
            return Ok(Pushed::Done(report));
        }
        if state.fence < held {
            return Err(SyncError::RemoteTampered {
                name: name.to_string(),
                reason: format!("its fence went back from {held} to {}", state.fence),
            });
        }
        if state.fence > held {
            return Ok(Pushed::Fenced(state.clone()));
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

    // Send, then verify: list the remote's packs again and compare
    // with the set this push started from. A gc that deleted a pack
    // this push counted as present (its lease expired during a stall,
    // or an S3 sweep won its race) shows up as a vanished pack; the
    // next round uploads its objects for real — found by a deep walk,
    // because the pruned walk trusts a surviving tree pack's closure
    // — instead of committing a dangling reference. Bounded: a remote
    // that keeps changing under us is an error, not an infinite loop,
    // and nothing is committed either way.
    const MAX_PUSH_ROUNDS: usize = 3;
    let chain = chain_until(store, head, |id| Ok(Some(id) == remote_head))?;
    let mut previously_missing = std::collections::HashSet::new();
    for round in 1..=MAX_PUSH_ROUNDS {
        let mut listed = crate::index::list_all_packs(remote.as_ref()).await?;
        let ids: Vec<_> = listed.keys().copied().collect();
        let mut blocked = std::collections::HashSet::new();
        for (id, present) in ids.iter().zip(has_packs(remote.as_ref(), &ids).await?) {
            if !present {
                listed.remove(id);
                blocked.insert(*id);
            }
        }
        let refresh =
            crate::index::refresh_listed(store, remote.as_ref(), target.remote_name, &listed)
                .await?;
        let eligible: std::collections::HashSet<_> = listed.into_keys().collect();
        let mut required: Vec<_> = eligible.iter().copied().collect();
        let base = if round == 1 && blocked.is_empty() && refresh.removed == 0 {
            remote_head.map(|id| store.get_snapshot(&id)).transpose()?
        } else {
            None
        };
        let mut roots = Vec::new();
        for id in &chain {
            let snapshot = store.get_snapshot(id)?;
            roots.push((snapshot.root, base.as_ref().map(|s| s.root)));
            if let Some(sessions) = snapshot.sessions {
                roots.push((sessions, base.as_ref().and_then(|s| s.sessions)));
            }
        }
        let missing =
            crate::walk::missing_from_live_base(store, target.remote_name, &roots, &eligible)?;
        let snapshots: Vec<_> = chain
            .iter()
            .copied()
            .zip(store.remote_lookup_many(target.remote_name, &chain)?)
            .filter_map(|(id, location)| {
                location
                    .is_none_or(|loc| !eligible.contains(&loc.pack_id))
                    .then_some(id)
            })
            .collect();
        if round == 1 {
            report.snapshots = snapshots.len();
            report.trees_visited = missing.trees_visited;
        }
        report.trees_sent += missing.trees.len();
        report.chunks_sent += missing.chunks.len();

        // Data first. Whole packs where most of a pack is missing and the
        // remote lacks it; new packs of just the missing chunks otherwise.
        let groups = group_chunks(store, &missing.chunks)?.groups;
        let mut candidates = Vec::new();
        for (pack, group) in &groups {
            if !group.current
                || blocked.contains(pack)
                || previously_missing.contains(pack)
                || choose(&group.pack_entries, &group.missing) != PackChoice::Whole
            {
                continue;
            }
            // Incidental objects in a local pack can belong to a different ref.
            let extra: Vec<_> = group
                .pack_entries
                .iter()
                .filter(|entry| {
                    group
                        .missing
                        .binary_search_by_key(&entry.offset, |e| e.offset)
                        .is_err()
                })
                .map(|entry| entry.id)
                .collect();
            if store
                .remote_lookup_many(target.remote_name, &extra)?
                .iter()
                .all(|loc| {
                    loc.as_ref()
                        .is_some_and(|loc| eligible.contains(&loc.pack_id))
                })
            {
                candidates.push(*pack);
            }
        }
        let remote_has = has_packs(remote.as_ref(), &candidates).await?;
        let mut whole = Vec::new();
        let mut copies = Vec::new();
        for (pack, group) in groups {
            match candidates.binary_search(&pack) {
                Ok(at) if remote_has[at] => required.push(pack),
                Ok(_) => whole.push(Outgoing::Local {
                    id: pack,
                    path: store.dirs().pack_path(&pack),
                    objects: group.pack_entries.len(),
                }),
                Err(_) => copies.extend(group.missing.into_iter().map(|entry| (pack, entry))),
            }
        }
        report.whole_packs += whole.len();
        let mut whole = whole.into_iter();
        let mut packer = Packer::new(store, false, options.pack_target, copies);
        let mut next_data = || -> Result<Option<Outgoing>> {
            match whole.next() {
                Some(pack) => Ok(Some(pack)),
                None => Ok(packer.next_pack()?.map(Outgoing::Built)),
            }
        };
        required.extend(
            send(
                remote,
                &mut next_data,
                options.in_flight.max(1),
                lease,
                &mut report,
            )
            .await?,
        );

        // Then trees, children before parents, and the snapshots, oldest
        // first, one pack at a time: a pack is sent only after every pack
        // before it landed, so the remote never holds a tree without its
        // children.
        let mut ordered = missing.trees;
        ordered.extend(snapshots.iter().copied());
        let mut packer = Packer::for_objects(store, true, options.pack_target, &ordered)?;
        let mut next_tree =
            || -> Result<Option<Outgoing>> { Ok(packer.next_pack()?.map(Outgoing::Built)) };
        required.extend(send(remote, &mut next_tree, 1, lease, &mut report).await?);

        // Verify before committing (see above), and never commit on a
        // lease that may already have expired for gc.
        lease.check()?;
        let present = has_packs(remote.as_ref(), &required).await?;
        let absent: Vec<_> = required
            .into_iter()
            .zip(present)
            .filter_map(|(id, present)| (!present).then_some(id))
            .collect();
        if absent.is_empty() {
            break;
        }
        previously_missing.extend(absent);
        if round == MAX_PUSH_ROUNDS {
            return Err(SyncError::RemoteChangedDuringPush {
                name: name.to_string(),
            });
        }
    }

    // Finally the ref, and only on a live lease.
    let mut new_state = RefState {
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
    // A releasing push gives ownership up in this same compare-and-swap:
    // "data arrived" and "released" land together, with no moment where
    // the remote has the head but this machine still owns the ref.
    let owner_change = if options.release {
        new_state.fence += 1;
        new_state.owner = None;
        new_state.owner_name = None;
        new_state.lease_ms = DEFAULT_LEASE_MS;
        Some(OwnerChange::Release)
    } else {
        // This machine owns the ref: the push renews its lease.
        remote_state
            .as_ref()
            .filter(|state| state.owner.as_deref() == Some(target.machine_id))
            .map(|state| OwnerChange::Renew {
                lease_ms: state.lease_ms,
            })
    };
    let outcome = lease
        .publish(
            remote.as_ref(),
            CasRequest {
                hidden: hidden(store, name),
                expect_version: remote_state.as_ref().map(|state| state.version),
                machine: target.machine_id.to_owned(),
                fence: held,
                new_sealed: seal_ref_record(store.crypto(), &new_state)?,
                expect_new_fence: new_state.fence,
                owner_change,
                force: false,
            },
        )
        .await?;
    match outcome {
        CasOutcome::Ok { version, fence }
            if version == new_state.version && fence == new_state.fence =>
        {
            if track_achieved {
                lease.achieved(version, fence);
            }
            record_seen(store, target.remote_name, name, &new_state)?;
            report.version = version;
            report.fence = fence;
            if options.release {
                mirror_released(store, name, &new_state)?;
                report.released = true;
            }
            Ok(Pushed::Done(report))
        }
        CasOutcome::Ok { .. } => Err(SyncError::corrupt(
            "the remote stored other numbers than the sealed record holds",
        )),
        // Nothing is lost: the packs stay, and gc handles them if no ref
        // ever reaches them.
        CasOutcome::Conflict { current } => {
            if let Some(expect) = &options.expected_remote {
                return Err(expect_conflict(
                    store,
                    remote.as_ref(),
                    target,
                    expect,
                    current.clone(),
                )
                .await?);
            }
            Err(SyncError::Conflict {
                name: name.to_string(),
            })
        }
        // Handed off while this push ran.
        CasOutcome::Fenced { current } => {
            let state = check_remote_ref(store, target.remote_name, name, Some(&current))?
                .ok_or_else(|| SyncError::corrupt("fenced reply without a ref"))?;
            if state.fence <= held {
                return Err(SyncError::corrupt("fenced reply with a lower fence"));
            }
            Ok(Pushed::Fenced(state))
        }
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

/// Lease state shared between the push and its heartbeat task.
struct LeaseHealth {
    lease: Lease,
    last_ok: Instant,
}

impl LeaseHealth {
    fn renewed(&mut self, lease: Lease, started: Instant) {
        // Two renewals may complete out of order. Only their request starts
        // bound how long ago the remote might have granted the new expiry.
        if started > self.last_ok {
            self.last_ok = started;
            self.lease = lease;
        }
    }
}

fn lock_health(state: &Mutex<LeaseHealth>) -> std::sync::MutexGuard<'_, LeaseHealth> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An upload lease plus the background task that keeps it alive.
///
/// Renewal driven only by the upload loop is not enough: index
/// refresh, planning and stalled uploads make no progress to drive it,
/// and the lease then expires underneath a push that still intends to
/// commit (restic hit exactly this in issue #2715). The heartbeat
/// therefore runs independently of all progress, and `check` is the
/// self-fence: once renewal has been failing for over half the TTL
/// the push must treat the lease as lost and commit nothing, because
/// gc is entitled to consider it expired at the full TTL.
struct Leased {
    state: Arc<Mutex<LeaseHealth>>,
    task: Option<tokio::task::JoinHandle<()>>,
    ttl: Duration,
    renew_after: Duration,
    progress: Arc<PushProgress>,
}

impl Leased {
    async fn acquire(
        remote: &Arc<dyn Remote>,
        options: PushOptions,
        progress: Arc<PushProgress>,
    ) -> Result<Self> {
        let ttl = options.lease_ttl;
        let started = Instant::now();
        let lease = remote.acquire_upload_lease(ttl).await?;
        let state = Arc::new(Mutex::new(LeaseHealth {
            lease,
            last_ok: started,
        }));
        // Renew at TTL/6 (restic's ratio): six chances to recover from
        // a transient failure inside one TTL.
        let interval = (ttl / 6).max(Duration::from_millis(1));
        let beat_state = state.clone();
        let beat_remote = remote.clone();
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(interval);
            // Fire promptly once, then on the interval.
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let current = lock_health(&beat_state).lease.clone();
                let started = Instant::now();
                match beat_remote.renew_lease(&current, ttl).await {
                    Ok(renewed) => {
                        lock_health(&beat_state).renewed(renewed, started);
                    }
                    Err(_) => {
                        // Keep beating: a later tick may recover. The
                        // push side fences on elapsed time, not on
                        // this task's opinion.
                    }
                }
            }
        });
        Ok(Self {
            state,
            task: Some(task),
            ttl,
            renew_after: options.lease_renew_after,
            progress,
        })
    }

    /// Record that the remote accepted a ref change at this tuple,
    /// before any local bookkeeping runs.
    fn achieved(&self, version: u64, fence: u64) {
        *self
            .progress
            .achieved
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((version, fence));
    }

    /// Err(LeaseLost) when the lease can no longer be trusted to hold
    /// gc off: renewal has not succeeded for over half the TTL.
    fn check(&self) -> Result<()> {
        let health = lock_health(&self.state);
        if health.last_ok.elapsed() > self.ttl / 2 {
            return Err(SyncError::LeaseLost);
        }
        Ok(())
    }

    async fn renew_if_due(&mut self, remote: &dyn Remote) -> Result<()> {
        let due = lock_health(&self.state).last_ok.elapsed() >= self.renew_after;
        if due {
            let current = lock_health(&self.state).lease.clone();
            // A failed opportunistic renewal is not itself fatal — the
            // heartbeat may still succeed — but `check` fences the push
            // once no renewal has worked for over half the TTL.
            let started = Instant::now();
            if let Ok(renewed) = remote.renew_lease(&current, self.ttl).await {
                lock_health(&self.state).renewed(renewed, started);
            }
        }
        self.check()
    }

    async fn publish(&self, remote: &dyn Remote, request: CasRequest) -> Result<CasOutcome> {
        self.check()?;
        // From here the reply may be lost after the request lands:
        // classification stops calling this pre-CAS.
        self.progress
            .cas_sent
            .store(true, std::sync::atomic::Ordering::SeqCst);
        remote.cas_ref(request).await
    }

    /// Stop the heartbeat and release the lease. A release failure only
    /// leaves the lease to expire on its own, so it is logged, not
    /// returned.
    async fn finish(mut self, remote: &dyn Remote) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let lease = lock_health(&self.state).lease.clone();
        if let Err(error) = remote.release_lease(lease).await {
            tracing::warn!(%error, "could not release the upload lease");
        }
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
) -> Result<Vec<PackId>> {
    let mut uploaded = Vec::new();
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
                (pack.id(), pack.objects(), len, result)
            });
        }
        let Some(joined) = tasks.join_next().await else {
            return failed.map_or(Ok(uploaded), Err);
        };
        let outcome = joined
            .map_err(|error| SyncError::Task(error.to_string()))
            .and_then(|(id, objects, len, result)| result.map(|()| (id, objects, len)));
        match outcome {
            Ok((id, objects, len)) => {
                uploaded.push(id);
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
