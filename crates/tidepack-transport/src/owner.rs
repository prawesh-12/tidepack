//! Ownership of a ref on a remote: claiming it (`take`, and later
//! `resume`), releasing it (`handoff`), and listing a remote's refs with
//! their owners. The remote decides by its own clock whether a lease is
//! live; the client never compares its clock with one.

use tidepack_core::RefName;
use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::{
    CasOutcome, CasRequest, CommitOutcome, CommitRequest, MetaChange, OwnerChange, RefState,
    RefUpdate, RemoteRef, SeenRef, Store, StoreError, open_ref_record, seal_ref_record,
};

use crate::SyncTarget;
use crate::error::{Result, SyncError, printable};
use crate::index::{check_remote_ref, hidden};
use crate::push::connect;
use crate::remote::Remote;

/// What an owner change did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerReport {
    /// The ref on the remote now.
    pub state: RefState,
    /// The owner before the change, by name, if there was one.
    pub previous_owner_name: Option<String>,
}

/// A remote ref, opened and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedRef {
    pub state: RefState,
    /// When the owner's lease runs out, by the remote's clock.
    pub lease_expires_ms: Option<u64>,
}

/// Change who owns `target.ref_name` on the remote. A claim against an
/// owner whose lease is live needs `force`. On success this machine holds
/// the new fence (after a claim), and its local copy of the ref, if it
/// has one, takes the new owner.
pub async fn change_owner(
    store: &Store,
    remote: &dyn Remote,
    target: &SyncTarget<'_>,
    change: OwnerChange,
    force: bool,
    expect: Option<&crate::push::RemoteExpect>,
) -> Result<OwnerReport> {
    let name = target.ref_name;
    if name.is_side() {
        return Err(SyncError::SideRefOwner {
            name: name.to_string(),
        });
    }
    connect(store, remote, false).await?;
    let found = remote.read_ref(&hidden(store, name)).await?;
    let current =
        check_remote_ref(store, target.remote_name, name, found.as_ref())?.ok_or_else(|| {
            SyncError::RefNotOnRemote {
                name: name.to_string(),
            }
        })?;
    if let Some(expect) = expect {
        crate::push::check_remote_expect(expect, Some(&current))?;
    }
    let held = crate::index::seen_remote_ref(store, target.remote_name, name)?
        .map_or(0, |seen| seen.fence);
    let previous_owner_name = current.owner.as_ref().and(current.owner_name.clone());

    let mut new_state = RefState {
        version: current.version + 1,
        ..current.clone()
    };
    // A claim carries the ref's own fence: it may take over a ref whose
    // owner is gone. Everything else carries the fence this machine holds.
    let fence = match change {
        OwnerChange::Claim { lease_ms } => {
            new_state.fence = current.fence + 1;
            new_state.owner = Some(target.machine_id.to_owned());
            new_state.owner_name = Some(target.machine_name.to_owned());
            new_state.lease_ms = lease_ms;
            current.fence
        }
        OwnerChange::Release => {
            new_state.fence = current.fence + 1;
            new_state.owner = None;
            new_state.owner_name = None;
            new_state.lease_ms = DEFAULT_LEASE_MS;
            held
        }
        OwnerChange::Renew { lease_ms } => {
            new_state.lease_ms = lease_ms;
            held
        }
    };
    let outcome = remote
        .cas_ref(CasRequest {
            hidden: hidden(store, name),
            expect_version: Some(current.version),
            machine: target.machine_id.to_owned(),
            fence,
            new_sealed: seal_ref_record(store.crypto(), &new_state)?,
            expect_new_fence: new_state.fence,
            owner_change: Some(change),
            force,
        })
        .await?;
    match outcome {
        CasOutcome::Ok { version, fence }
            if version == new_state.version && fence == new_state.fence => {}
        CasOutcome::Ok { .. } => {
            return Err(SyncError::corrupt(
                "the remote stored other numbers than the sealed record holds",
            ));
        }
        CasOutcome::Conflict { current: now } => {
            let now_state = check_remote_ref(store, target.remote_name, name, now.as_ref())?;
            if let Some(expect) = expect {
                // A reviewed expectation that no longer matches the
                // authenticated row is movement, not a generic refusal.
                crate::push::check_remote_expect(expect, now_state.as_ref())?;
            }
            let live_owner = now.as_ref().and_then(|row| row.owner.as_deref());
            return Err(match (change, now_state) {
                (OwnerChange::Claim { .. }, Some(state))
                    if state.version == current.version
                        && live_owner.is_some_and(|owner| owner != target.machine_id) =>
                {
                    SyncError::OwnedElsewhere {
                        name: name.to_string(),
                        owner_name: printable(state.owner_name),
                        until_ms: now.and_then(|row| row.lease_expires_ms),
                    }
                }
                _ => SyncError::Conflict {
                    name: name.to_string(),
                },
            });
        }
        CasOutcome::Fenced { current: now } => {
            let state = check_remote_ref(store, target.remote_name, name, Some(&now))?;
            if let Some(expect) = expect {
                crate::push::check_remote_expect(expect, state.as_ref())?;
            }
            return Err(SyncError::Fenced {
                name: name.to_string(),
                owner_name: printable(state.and_then(|state| state.owner.and(state.owner_name))),
                side_ref: None,
            });
        }
    }

    let held = match change {
        OwnerChange::Claim { .. } => new_state.fence,
        OwnerChange::Release | OwnerChange::Renew { .. } => held,
    };
    // The CAS landed: a local recording failure from here is
    // `Published`, never a plain failure that invites a blind retry.
    let published = |source: SyncError| SyncError::Published {
        version: new_state.version,
        fence: new_state.fence,
        source: Box::new(source),
    };
    store
        .hold_fence(
            target.remote_name,
            name,
            SeenRef {
                snapshot: new_state.snapshot,
                version: new_state.version,
                fence: held,
            },
        )
        .map_err(|error| published(error.into()))?;
    take_locally(
        store,
        name,
        &new_state,
        matches!(change, OwnerChange::Claim { .. }),
    )
    .map_err(published)?;
    Ok(OwnerReport {
        state: new_state,
        previous_owner_name,
    })
}

/// The local ref takes the remote's owner and fence (its snapshot stays).
/// After a claim this machine's snapshots go to the ref again, so the
/// active side ref is forgotten.
fn take_locally(store: &Store, name: &RefName, remote: &RefState, claimed: bool) -> Result<()> {
    let txn = store.begin_write()?;
    let local = store.db().read_ref(name, store.crypto())?;
    let mirror = local
        .and_then(|local| Some((local.adopt_ownership(remote)?, local)))
        .map(|(ownership, local)| RefUpdate {
            name: name.clone(),
            expect_version: Some(local.version),
            new_snapshot: local.snapshot,
            ownership: Some(ownership),
        });
    let forget = claimed && store.active_side_ref(name)?.is_some();
    if mirror.is_none() && !forget {
        txn.abort()?;
        return Ok(());
    }
    let outcome = txn.commit(CommitRequest {
        ref_update: mirror,
        meta: forget
            .then(|| MetaChange::ActiveSideRef {
                of: name.clone(),
                side: None,
            })
            .into_iter()
            .collect(),
        ..CommitRequest::default()
    })?;
    match outcome {
        CommitOutcome::Committed { .. } => Ok(()),
        CommitOutcome::RefConflict { .. } => Err(SyncError::Conflict {
            name: name.to_string(),
        }),
    }
}

/// Every ref on the remote, each record opened and checked like a ref
/// read for a sync (tampering, and rollback against what was seen), sorted
/// by name.
pub async fn list_remote_refs(
    store: &Store,
    remote: &dyn Remote,
    remote_name: &str,
) -> Result<Vec<ListedRef>> {
    let listed = inspect_remote_refs(store, remote, remote_name).await?;
    store.record_observations(
        &crate::index::canonical_remote(remote_name),
        &listed.iter().map(|r| r.state.clone()).collect::<Vec<_>>(),
    )?;
    Ok(listed)
}

pub(crate) async fn inspect_remote_refs(
    store: &Store,
    remote: &dyn Remote,
    remote_name: &str,
) -> Result<Vec<ListedRef>> {
    connect(store, remote, false).await?;
    open_listed_refs(store, remote_name, remote.list_refs().await?)
}

pub(crate) fn open_listed_refs(
    store: &Store,
    remote_name: &str,
    rows: Vec<RemoteRef>,
) -> Result<Vec<ListedRef>> {
    let mut listed = Vec::with_capacity(rows.len());
    for row in rows {
        let opened = open_ref_record(
            store.crypto(),
            &row.hidden.0,
            None,
            row.version,
            row.fence,
            row.owner.as_deref(),
            &row.sealed,
        )
        .map_err(|error| SyncError::RemoteTampered {
            name: format!("{}…", &row.hidden.to_string()[..12]),
            reason: match error {
                StoreError::Corrupt { reason, .. } => reason,
                other => other.to_string(),
            },
        })?;
        let state = check_remote_ref(store, remote_name, &opened.name, Some(&row))?
            .ok_or_else(|| SyncError::corrupt("a listed ref vanished"))?;
        listed.push(ListedRef {
            state,
            lease_expires_ms: row.lease_expires_ms,
        });
    }
    listed.sort_by(|a, b| a.state.name.cmp(&b.state.name));
    if listed
        .windows(2)
        .any(|pair| pair[0].state.name == pair[1].state.name)
    {
        return Err(SyncError::corrupt("the remote lists one ref twice"));
    }
    let canonical = crate::index::canonical_remote(remote_name);
    for known in store.known_remote_names(&canonical, |alias| {
        crate::index::canonical_remote(alias) == canonical
    })? {
        if listed
            .binary_search_by(|row| row.state.name.cmp(&known))
            .is_err()
        {
            check_remote_ref(store, remote_name, &known, None)?;
        }
    }
    Ok(listed)
}
