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

    // Resolve the record and its store. Inside a workspace this is the
    // opened checkout's store; outside one (a resume that crashed
    // before creating any checkout) the record is found by scanning
    // the state directory and its store opened by repository id.
    let workspace = config::discover(&context.start_dir()?).ok();
    let (store, repo_id, machine_id): (std::sync::Arc<Store>, tidepack_store::RepoId, String) =
        match &workspace {
            Some(_) => {
                let opened = context.open()?;
                (
                    opened.engine.store().clone(),
                    opened.engine.store().repo_id(),
                    opened.engine.machine().id.clone(),
                )
            }
            None => {
                let machine = existing_machine(context)?;
                let repo_id = find_operation_repo(context, id, &machine.id)?;
                let identities = context.unlock_identities()?;
                let store = super::handoff::open_store_hinted(context, repo_id, &identities)?;
                (std::sync::Arc::new(store), repo_id, machine.id)
            }
        };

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
    let mut observed_state: Option<Observed> = None;
    let mut observed_absent = false;
    if *refresh {
        match observe_authority(context, workspace.as_ref(), &store, &record) {
            Ok(Some(obs)) => {
                refreshed = true;
                observed = Some(obs.json());
                observed_state = Some(obs.clone());
                if reconcile(&mut record, &machine_id, &obs) {
                    state::write_operation_durable(&context.paths, &repo_id, id, &record)?;
                }
            }
            Ok(None) => {
                refreshed = true;
                observed_absent = true;
                observed = Some(json!({ "state": "absent" }));
                if reconcile_absent(&mut record) {
                    state::write_operation_durable(&context.paths, &repo_id, id, &record)?;
                }
            }
            Err(error) if is_integrity(&error) => return Err(error),
            Err(_) => {
                // A failed read changes nothing: the record already
                // says the outcome is not yet known, and guessing a
                // stage from an unreachable authority would only
                // destroy the intent evidence.
            }
        }
    }

    let out = &context.out;
    if out.json {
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
            "next_action": next_action_for(&record, tidepack_store::store::now_ms()),
        }));
    } else {
        out.line(format!(
            "operation {} ({})",
            record.id,
            match record.direction {
                Direction::Send => "send",
                Direction::Receive => "receive",
            }
        ));
        out.line(format!("  stage      {}", stage_str(record.stage)));
        out.line(format!(
            "  snapshot   {}",
            record
                .snapshot
                .get(..12)
                .unwrap_or(record.snapshot.as_str())
        ));
        out.line(format!("  ref        {}", record.ref_name));
        out.line(format!(
            "  expected   {}",
            match &record.expected {
                ExpectRecord::Absent => "absent".to_string(),
                ExpectRecord::At {
                    version,
                    fence,
                    snapshot,
                    owner,
                } => format!(
                    "version {version}, fence {fence}, snapshot {}, {}",
                    snapshot.get(..12).unwrap_or(snapshot.as_str()),
                    match owner {
                        None => "unowned",
                        Some(_) => "owned",
                    }
                ),
            }
        ));
        match &record.achieved {
            Some(achieved) => out.line(format!(
                "  achieved   version {}, fence {}",
                achieved.version, achieved.fence
            )),
            None => out.line("  achieved   -"),
        }
        out.line(format!(
            "  reason     {}",
            record.reason.as_deref().unwrap_or("-")
        ));
        out.line(format!(
            "  expires    {}",
            crate::output::utc(record.expires_at_ms)
        ));
        if refreshed {
            match &observed_state {
                Some(obs) => out.line(format!(
                    "  observed   version {}, fence {}, snapshot {}, {}",
                    obs.version,
                    obs.fence,
                    obs.snapshot.short(),
                    match &obs.owner {
                        None => "unowned".to_string(),
                        Some(_) => "owned".to_string(),
                    }
                )),
                None if observed_absent => out.line("  observed   absent"),
                None => {}
            }
        }
        let now_ms = tidepack_store::store::now_ms();
        let guidance = match record.stage {
            Stage::Prepared if now_ms < record.created_at_ms => {
                "check this machine's clock; this plan is dated in the future".to_string()
            }
            Stage::Prepared if now_ms > record.expires_at_ms => {
                "this plan has expired; run `tidepack handoff --prepare` again".to_string()
            }
            Stage::Prepared => format!("run `tidepack handoff --apply {}`", record.id),
            Stage::Sending | Stage::OutcomeUnknown => format!(
                "check with `tidepack operation show {} --refresh`; do not apply again until it says what happened",
                record.id
            ),
            Stage::Claiming | Stage::Claimed | Stage::Restored => {
                "run `tidepack resume` again to continue".to_string()
            }
            Stage::Released | Stage::Imported => "none; historical record".to_string(),
            Stage::Aborted | Stage::Expired => match record.direction {
                Direction::Send => "run `tidepack handoff --prepare` again".to_string(),
                Direction::Receive => "run `tidepack resume` again to start over".to_string(),
            },
        };
        out.line(format!("  next       {guidance}"));
    }
    Ok(())
}

/// Read `machine.toml` without creating it: inspection must not
/// mint an identity as a side effect.
fn existing_machine(context: &Context) -> Result<config::MachineFile> {
    let path = context.paths.config_dir().join("machine.toml");
    let text = std::fs::read_to_string(&path).map_err(|error| {
        Hinted::error(
            format!("cannot read {}: {error}", path.display()),
            "this machine has no identity record yet; no operation can be shown",
        )
    })?;
    toml::from_str(&text).map_err(|error| {
        Hinted::error(
            format!("invalid {}: {error}", path.display()),
            "fix the machine configuration",
        )
    })
}

/// Find which repository's operation directory holds `id`, by
/// reading each candidate record (envelope-checked) in turn.
fn find_operation_repo(
    context: &Context,
    id: &str,
    machine_id: &str,
) -> Result<tidepack_store::RepoId> {
    let root = context.paths.state_dir().join("operations");
    let mut found: Vec<tidepack_store::RepoId> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let Ok(repo_id) = entry.file_name().to_string_lossy().parse() else {
                continue;
            };
            // A record that exists under this id but cannot be read
            // is refused by name, not reported as absent.
            if state::read_operation(&context.paths, &repo_id, machine_id, id)?.is_some() {
                found.push(repo_id);
            }
        }
    }
    match found.as_slice() {
        [repo_id] => Ok(*repo_id),
        [] => Err(Hinted::error(
            format!("no operation {id} on this machine"),
            "check the id from the prepare or resume output",
        )),
        _ => Err(Hinted::error(
            format!("operation {id} exists in more than one repository"),
            "inspect it from inside its workspace",
        )),
    }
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

fn next_action_for(record: &OperationFile, now_ms: u64) -> &'static str {
    match record.stage {
        // A Prepared plan is only actionable inside its validity
        // window: expired plans need a fresh prepare, and a
        // future-dated record (clock skew) must not be applied yet.
        Stage::Prepared if now_ms < record.created_at_ms => "wait",
        Stage::Prepared if now_ms > record.expires_at_ms => "prepare",
        Stage::Prepared => "apply",
        Stage::Sending | Stage::OutcomeUnknown => "refresh",
        Stage::Released | Stage::Imported => "none",
        Stage::Claiming | Stage::Claimed | Stage::Restored => "resume",
        Stage::Aborted | Stage::Expired => match record.direction {
            Direction::Send => "prepare",
            Direction::Receive => "resume",
        },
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

#[derive(Debug, Clone)]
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
/// caller treats as "still unknown". A local receipt (no endpoint)
/// reads this store's own ref.
fn observe_authority(
    context: &Context,
    workspace: Option<&config::Workspace>,
    store: &Store,
    record: &OperationFile,
) -> Result<Option<Observed>> {
    let ref_name = tidepack_core::RefName::parse(&record.ref_name).map_err(|error| {
        Hinted::error(
            format!("bad ref in operation record: {error}"),
            "inspect the record file",
        )
    })?;
    if record.remote_url.is_empty() {
        let state = store.db().read_ref(&ref_name, store.crypto())?;
        return Ok(state.map(|state| Observed {
            version: state.version,
            fence: state.fence,
            snapshot: state.snapshot,
            owner: state.owner.clone(),
        }));
    }
    let url = RemoteUrl::parse(&record.remote_url).map_err(|error| {
        Hinted::error(
            format!("remote {}: {error}", record.remote_name),
            "fix its url in the workspace config, or remove and add it again",
        )
    })?;
    let remote_bin = workspace
        .and_then(|workspace| workspace.config.remotes.get(&record.remote_name))
        .and_then(|section| section.remote_bin.clone());
    let runtime = sync::runtime()?;
    let _entered = runtime.enter();
    let remote = sync::connect_url(context, &url, store.crypto().clone(), remote_bin)?;
    let key = url.to_string();
    let observed = runtime.block_on(async {
        let result = async {
            match push::connect(store, remote.as_ref(), false).await {
                Ok(()) => {}
                Err(SyncError::NoRemoteRepo) => {
                    tidepack_transport::check_remote_absent(store, &key, &ref_name)?;
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
            let state = read_remote_ref(store, remote.as_ref(), &key, &ref_name).await?;
            if let Some(state) = &state {
                let canonical = tidepack_transport::canonical_remote(&key);
                store.record_observation(&canonical, state)?;
            }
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
    let snapshot = obs.snapshot.to_string();
    match (record.direction, record.stage) {
        (Direction::Send, Stage::Sending | Stage::OutcomeUnknown) => {
            let standing = record.expected.standing(
                &record.snapshot,
                Some(None),
                obs.version,
                obs.fence,
                &snapshot,
                obs.owner.as_deref(),
            );
            if standing == state::ExpectStanding::Successor {
                record.stage = Stage::Released;
                record.achieved = Some(Achieved {
                    version: obs.version,
                    fence: obs.fence,
                });
                record.reason = None;
                return true;
            }
            // Anything else — the reviewed tuple unchanged, or a later
            // state entirely — keeps the outcome uncertain. One read
            // cannot rule out a delayed submission, and a later owner
            // cannot prove this attempt never landed, so neither
            // closes the record as Aborted.
            false
        }
        (Direction::Receive, Stage::Claiming) => {
            let standing = record.expected.standing(
                &record.snapshot,
                Some(Some(machine_id)),
                obs.version,
                obs.fence,
                &snapshot,
                obs.owner.as_deref(),
            );
            if standing == state::ExpectStanding::Successor {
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
    // Absence alone is not proof of non-submission (the CAS may have
    // landed and the storage vanished or been recreated since), so
    // an absent authority never closes a sending record. Rollback
    // evidence, when priors exist, already failed the read itself.
    let _ = record;
    false
}
