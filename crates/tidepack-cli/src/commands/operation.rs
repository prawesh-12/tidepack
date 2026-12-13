//! `tidepack operation show OP_ID [--refresh]`: inspect one local
//! handoff or resume record. Without `--refresh` this reads only the
//! record; with it, the authenticated remote authority is read and
//! the record reconciled by reading alone — never by repeating a
//! release or claim.

use anyhow::Result;
use serde_json::{Value, json};
use tidepack_core::ObjectId;
use tidepack_store::Store;
use tidepack_transport::{RemoteUrl, SyncError, push, read_remote_ref};

use crate::cli::{OperationArgs, OperationCommand};
use crate::config;
use crate::context::Context;
use crate::exit::Hinted;
use crate::state::{self, Achieved, Direction, ExpectRecord, OperationFile, Stage};

use super::sync;

pub fn run(context: &Context, args: OperationArgs) -> Result<()> {
    let OperationCommand::Show { id, refresh } = &args.command;
    let workspace = config::discover(&context.start_dir()?)?;
    let opened = context.open()?;
    let store = opened.engine.store();
    let repo_id = store.repo_id();
    let machine_id = opened.engine.machine().id.clone();

    // The refresh path mutates the record, so it runs under the
    // per-repository operation lock (taken before any store lock).
    let _lock = if *refresh {
        Some(state::operation_lock(&context.paths, &repo_id)?)
    } else {
        None
    };
    let Some(mut record) = state::read_operation(&context.paths, &repo_id, &machine_id, id)? else {
        return Err(Hinted::error(
            format!("no operation {id} on this machine"),
            "check the id from the prepare or resume output",
        ));
    };

    let mut refreshed = false;
    let mut observed: Option<Value> = None;
    if *refresh {
        match observe_authority(context, &workspace, store, &record) {
            Ok(Some(obs)) => {
                refreshed = true;
                observed = Some(obs.json());
                if reconcile(&mut record, &machine_id, &obs) {
                    let path = state::operation_path(context.paths.state_dir(), &repo_id, id);
                    state::write_operation_durable(&path, &record)?;
                }
            }
            Ok(None) => {
                refreshed = true;
                observed = Some(json!({ "state": "absent" }));
                if reconcile_absent(&mut record) {
                    let path = state::operation_path(context.paths.state_dir(), &repo_id, id);
                    state::write_operation_durable(&path, &record)?;
                }
            }
            Err(error) if is_integrity(&error) => return Err(error),
            Err(_) => {
                if record.stage == Stage::Sending {
                    record.stage = Stage::OutcomeUnknown;
                    record.reason = Some("reply_lost".to_string());
                    let path = state::operation_path(context.paths.state_dir(), &repo_id, id);
                    let _ = state::write_operation_durable(&path, &record);
                }
            }
        }
    }

    let out = &context.out;
    out.json(&json!({
        "schema_version": 1,
        "operation_id": record.id,
        "direction": match record.direction { Direction::Send => "send", Direction::Receive => "receive" },
        "stage": stage_str(record.stage),
        "snapshot": record.snapshot,
        "ref": record.ref_name,
        "expected": serde_json::to_value(&record.expected).unwrap_or(Value::Null),
        "achieved": record.achieved,
        "expires_at_ms": record.expires_at_ms,
        "reason": record.reason,
        "refreshed": refreshed,
        "observed": observed,
        "next_action": next_action(record.stage),
    }));
    Ok(())
}

fn stage_str(stage: Stage) -> &'static str {
    match stage {
        Stage::Prepared => "prepared",
        Stage::Sending => "sending",
        Stage::OutcomeUnknown => "outcome_unknown",
        Stage::Released => "released",
        Stage::Claiming => "claiming",
        Stage::Claimed => "claimed",
        Stage::Restored => "restored",
        Stage::Imported => "imported",
        Stage::Aborted => "aborted",
        Stage::Expired => "expired",
    }
}

fn next_action(stage: Stage) -> &'static str {
    match stage {
        Stage::Prepared => "apply",
        Stage::Sending => "wait",
        Stage::OutcomeUnknown => "refresh",
        Stage::Released | Stage::Imported => "none",
        Stage::Claiming | Stage::Claimed | Stage::Restored => "resume",
        Stage::Aborted | Stage::Expired => "prepare",
    }
}

fn is_integrity(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<SyncError>().is_some_and(|sync| {
            matches!(
                sync,
                SyncError::RemoteTampered { .. }
                    | SyncError::RemoteRolledBack { .. }
                    | SyncError::CorruptRemote { .. }
                    | SyncError::RemoteIncomplete { .. }
            )
        })
    })
}

struct Observed {
    version: u64,
    fence: u64,
    snapshot: ObjectId,
    owner: Option<String>,
}

impl Observed {
    fn json(&self) -> Value {
        json!({
            "version": self.version,
            "fence": self.fence,
            "snapshot": self.snapshot.to_string(),
            "owner": self.owner,
        })
    }
}

/// Read the authority for the record's own endpoint. `Ok(None)` means
/// the repository or ref is absent; transport failures are errors the
/// caller treats as "still unknown".
fn observe_authority(
    context: &Context,
    workspace: &config::Workspace,
    store: &Store,
    record: &OperationFile,
) -> Result<Option<Observed>> {
    let url = RemoteUrl::parse(&record.remote_url).map_err(|error| {
        Hinted::error(
            format!("remote {}: {error}", record.remote_name),
            "fix its url in the workspace config, or remove and add it again",
        )
    })?;
    let remote_bin = workspace
        .config
        .remotes
        .get(&record.remote_name)
        .and_then(|section| section.remote_bin.clone());
    let runtime = sync::runtime()?;
    let _entered = runtime.enter();
    let remote = sync::connect_url(context, &url, store.crypto().clone(), remote_bin)?;
    let ref_name = tidepack_core::RefName::parse(&record.ref_name).map_err(|error| {
        Hinted::error(
            format!("bad ref in operation record: {error}"),
            "inspect the record file",
        )
    })?;
    let key = url.to_string();
    let observed = runtime.block_on(async {
        let result = async {
            match push::connect(store, remote.as_ref(), false).await {
                Ok(()) => {}
                Err(SyncError::NoRemoteRepo) => return Ok(None),
                Err(error) => return Err(error),
            }
            let state = read_remote_ref(store, remote.as_ref(), &key, &ref_name).await?;
            Ok(state.map(|state| Observed {
                version: state.version,
                fence: state.fence,
                snapshot: state.snapshot,
                owner: state.owner.clone(),
            }))
        }
        .await;
        let _ = remote.close().await;
        result
    });
    observed.map_err(anyhow::Error::from)
}

/// Apply the recovery table for one observation. Returns true when
/// the record changed. Absent authority is handled separately.
fn reconcile(record: &mut OperationFile, machine_id: &str, obs: &Observed) -> bool {
    let snapshot_matches = obs.snapshot.to_string() == record.snapshot;
    match (record.direction, record.stage) {
        (Direction::Send, Stage::Sending | Stage::OutcomeUnknown) => {
            let successor = match &record.expected {
                ExpectRecord::Absent => {
                    obs.version == 1 && obs.fence == 1 && obs.owner.is_none() && snapshot_matches
                }
                ExpectRecord::At { version, fence, .. } => {
                    obs.version == version + 1
                        && obs.fence == fence + 1
                        && obs.owner.is_none()
                        && snapshot_matches
                }
            };
            if successor {
                record.stage = Stage::Released;
                record.achieved = Some(Achieved {
                    version: obs.version,
                    fence: obs.fence,
                });
                record.reason = None;
                return true;
            }
            if record.expected.matches(obs) {
                record.stage = Stage::Aborted;
                record.reason = None;
                return true;
            }
            false
        }
        (Direction::Receive, Stage::Claiming) => {
            let successor = match &record.expected {
                ExpectRecord::At { version, fence, .. } => {
                    obs.version == version + 1
                        && obs.fence == fence + 1
                        && obs.owner.as_deref() == Some(machine_id)
                        && snapshot_matches
                }
                ExpectRecord::Absent => false,
            };
            if successor {
                record.stage = Stage::Claimed;
                record.achieved = Some(Achieved {
                    version: obs.version,
                    fence: obs.fence,
                });
                true
            } else {
                false
            }
        }
        _ => false,
    }
}

fn reconcile_absent(record: &mut OperationFile) -> bool {
    if record.direction == Direction::Send
        && matches!(record.stage, Stage::Sending | Stage::OutcomeUnknown)
        && record.expected == ExpectRecord::Absent
    {
        record.stage = Stage::Aborted;
        record.reason = None;
        return true;
    }
    false
}

impl ExpectRecord {
    fn matches(&self, obs: &Observed) -> bool {
        match self {
            Self::Absent => false,
            Self::At {
                version,
                fence,
                snapshot,
                owner,
            } => {
                obs.version == *version
                    && obs.fence == *fence
                    && obs.snapshot.to_string() == *snapshot
                    && obs.owner.as_deref() == owner.as_deref()
            }
        }
    }
}
