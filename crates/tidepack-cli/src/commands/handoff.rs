//! `tidepack handoff` and `tidepack resume`: move a workspace and its
//! agent session to another machine. Handoff releases ownership on
//! the way out. Resume claims it on arrival.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use serde_json::{Value, json};
use tidepack_agents::{
    AgentKind, CapturedFile, ImportOpts, LaunchPlan, Manifest, SelectError, SessionAdapter,
    SessionChoice, Verdict, adapters, launch_plan,
};
use tidepack_core::{Entry, ObjectId, RefName, Snapshot};
use tidepack_engine::{Checkout, Engine, Machine, SnapMethod, SnapOptions, SnapOutcome};
use tidepack_restore::{
    DiffOptions, GitLayout, RestoreError, RestoreOptions, apply_restore, apply_restore_guarded,
    diff_trees, diff_with_folder, live_layout, plan_restore, snapshot_layout, verify_baseline,
};
use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::{
    CheckoutRow, CommitOutcome, CommitRequest, HiddenRef, KeyFile, Ownership, RefUpdate,
    RepoCrypto, RepoId, StorageSide, Store, StoreDirs, hidden_ref_name,
};
use tidepack_transport::url::ConnectOptions;
use tidepack_transport::{
    PushOptions, Remote, RemoteExpect, RemoteUrl, S3Remote, SyncError, SyncTarget, change_owner,
    connect, pull, push, push_classified, read_remote_ref,
};

use super::snapshots;
use super::sync;
use crate::cli::{HandoffArgs, ResumeArgs};
use crate::config;
use crate::context::Context;
use crate::exit::{Because, Hinted, portable_refusal};
use crate::output;
use crate::state::{
    self, Achieved, CheckoutPath, Direction, ExpectRecord, OperationFile, SessionRecord, Stage,
};

/// Refuse a checkout whose Git metadata is outside it. Unreadable live
/// metadata is refused as an unsupported layout, never treated as plain
/// files.
fn guard_portable(layout: GitLayout) -> Result<()> {
    if layout.is_portable() {
        Ok(())
    } else {
        Err(portable_refusal(layout))
    }
}

fn guard_live(root: &Path) -> Result<()> {
    match live_layout(root) {
        Ok(layout) => guard_portable(layout),
        Err(_) => Err(portable_refusal(GitLayout::Unsupported)),
    }
}

fn guard_snapshot(store: &Store, head: ObjectId) -> Result<()> {
    let root = store.get_snapshot(&head)?.root;
    guard_portable(snapshot_layout(store, root)?)
}

fn read_captured_files(
    engine: &Engine,
    store: &Store,
    sessions_root: ObjectId,
) -> Result<Vec<CapturedFile>> {
    let mut captured = Vec::new();
    for item in engine.walk_tree(sessions_root) {
        let (path, entry) = item?;
        if let Entry::File { chunks, .. } = entry {
            let mut bytes = Vec::new();
            for chunk in &chunks {
                bytes.extend_from_slice(&store.get(chunk)?);
            }
            captured.push(CapturedFile { path, bytes });
        }
    }
    Ok(captured)
}

fn captured_manifest(captured: &[CapturedFile]) -> Option<Manifest> {
    captured
        .iter()
        .find(|file| file.path == b"manifest.json")
        .and_then(|file| Manifest::from_bytes(&file.bytes).ok())
}

/// Re-validate a handoff choice against the manifest actually captured
/// in the snapshot being pushed, before anything is scanned or sent.
fn validate_captured_choice(
    context: &Context,
    opened: &crate::context::Opened,
    head: ObjectId,
    choice: &SessionChoice,
) -> Result<()> {
    let hint =
        "list this workspace's sessions with `tidepack ready --list-sessions`; nothing was pushed"
            .to_string();
    let store = opened.engine.store();
    let snapshot = store.get_snapshot(&head)?;
    let Some(root) = snapshot.sessions else {
        return Err(selection_error(
            SelectError::NotInSnapshot {
                agent: choice.agent,
                id: choice.id.clone(),
            },
            hint,
        ));
    };
    let captured = read_captured_files(&opened.engine, store, root)?;
    let Some(manifest) = captured_manifest(&captured) else {
        return Err(selection_error(
            SelectError::NotInSnapshot {
                agent: choice.agent,
                id: choice.id.clone(),
            },
            hint,
        ));
    };
    let owned = adapters(&context.paths);
    let enabled: Vec<&dyn SessionAdapter> = owned
        .iter()
        .filter_map(|adapter| {
            let on = match adapter.agent() {
                AgentKind::Claude => opened.config.agents.claude,
                AgentKind::Codex => opened.config.agents.codex,
            };
            on.then(|| adapter.as_ref())
        })
        .collect();
    launch_plan(&manifest, Some(choice), &enabled, &captured)
        .map_err(|error| selection_error(error, hint))?;
    Ok(())
}

/// The explicit agent/session pair from the flags, validated as a
/// choice. Clap enforces that both flags arrive together and that the
/// id alphabet is closed; this resolves the agent name.
fn session_choice(
    agent: &Option<String>,
    session: &Option<String>,
) -> Result<Option<SessionChoice>> {
    match (agent, session) {
        (None, None) => Ok(None),
        (Some(agent), Some(session)) => {
            let kind = AgentKind::parse(agent).ok_or_else(|| {
                Hinted::usage(
                    format!("'{agent}' is not an agent"),
                    "use --agent claude or --agent codex",
                )
            })?;
            Ok(SessionChoice::new(kind, session))
        }
        _ => Err(Hinted::usage(
            "--agent and --session come as a pair",
            "pass both, or neither",
        )),
    }
}

fn mask_id(id: &str) -> String {
    if id.chars().count() <= 8 {
        id.to_string()
    } else {
        format!("{}…", id.chars().take(8).collect::<String>())
    }
}

fn selection_error(error: SelectError, hint: String) -> anyhow::Error {
    let message = match &error {
        SelectError::NotInSnapshot { agent, id } => {
            format!(
                "session {} is not in this snapshot's {agent} sessions",
                mask_id(id)
            )
        }
        SelectError::AgentDisabled { agent } => {
            format!("the {agent} adapter is not enabled for this workspace")
        }
        SelectError::UnknownFormat { agent } => format!(
            "the selected {agent} session's format is not recognised; it cannot be launched"
        ),
        SelectError::Duplicate { agent, id } => format!(
            "session {} appears more than once in this snapshot's {agent} sessions",
            mask_id(id)
        ),
    };
    let missing = matches!(error, SelectError::NotInSnapshot { .. });
    let refused = Hinted::error(message, hint);
    if missing {
        refused.because("session_not_found")
    } else {
        refused
    }
}

fn pair_list(plan: &LaunchPlan) -> String {
    plan.pairs
        .iter()
        .map(|(agent, id)| format!("{agent} ({})", mask_id(id)))
        .collect::<Vec<_>>()
        .join(" and ")
}

fn ambiguous_launch_error(plan: &LaunchPlan) -> anyhow::Error {
    let hint = match plan.pairs.first() {
        Some((agent, id)) => format!(
            "add --agent {agent} --session {id}, or drop --launch to restore files and choose later"
        ),
        None => "drop --launch to restore files and choose later".to_string(),
    };
    Hinted::error(
        format!(
            "--launch is ambiguous: this snapshot has sessions for {}",
            pair_list(plan)
        ),
        hint,
    )
    .because("session_ambiguous")
}

fn ambiguous_warning(plan: &LaunchPlan) -> String {
    format!(
        "this snapshot has sessions for {}; choose with --agent/--session to launch one",
        pair_list(plan)
    )
}

struct Preflight {
    conflicts: Vec<String>,
    unsupported: Vec<String>,
}

fn preflight_targets(
    adapters_list: &[&dyn SessionAdapter],
    captured: &[CapturedFile],
    snapshot: &Snapshot,
    folder: &Path,
) -> Result<Preflight> {
    let mut report = Preflight {
        conflicts: Vec::new(),
        unsupported: Vec::new(),
    };
    for adapter in adapters_list {
        let prefix: &[u8] = match adapter.agent() {
            AgentKind::Claude => b"claude/",
            AgentKind::Codex => b"codex/",
        };
        let files: Vec<CapturedFile> = captured
            .iter()
            .filter(|file| file.path.starts_with(prefix))
            .cloned()
            .collect();
        if files.is_empty() {
            continue;
        }
        for (rel, verdict) in adapter.preflight(&files, &snapshot.workspace_path, folder)? {
            let path = format!(
                "{}{}",
                String::from_utf8_lossy(prefix),
                String::from_utf8_lossy(&rel)
            );
            match verdict {
                Verdict::Conflict => report.conflicts.push(path),
                Verdict::Unsupported => report.unsupported.push(path),
                Verdict::Create | Verdict::Identical | Verdict::PrefixGrowth => {}
            }
        }
    }
    Ok(report)
}

fn refuse_preflight(report: &Preflight, force: bool, claimed: bool) -> Result<()> {
    let untouched = if claimed {
        "nothing more was imported or overwritten"
    } else {
        "nothing was claimed or overwritten"
    };
    if !report.unsupported.is_empty() {
        return Err(Hinted::conflict(
            format!(
                "session destinations cannot be imported: {}",
                report.unsupported.join(", ")
            ),
            format!(
                "move or remove them, then resume again; --force cannot replace a directory \
                 or an unsafe path; {untouched}"
            ),
        ));
    }
    if !force && !report.conflicts.is_empty() {
        return Err(Hinted::conflict(
            format!(
                "existing session files differ from the imported ones: {}",
                report.conflicts.join(", ")
            ),
            format!("{untouched}; resume with --force to back them up, or move them away"),
        ));
    }
    Ok(())
}

pub fn handoff_command(context: &Context, args: HandoffArgs) -> Result<()> {
    if let Some(op_id) = &args.apply {
        return apply_handoff(context, op_id);
    }
    if args.here {
        return release_here(context, &args);
    }
    let result = if args.prepare {
        prepare_handoff(context, &args)
    } else {
        legacy_handoff(context, args)
    };
    // The restored config names the machine it came through. On that
    // machine the name leads nowhere, and the way out is `--here`.
    result.map_err(|error| match error.downcast_ref::<SyncError>() {
        Some(SyncError::SshFailed { host, .. }) => {
            let extra = format!(
                "if this machine is {host} itself, use `tidepack handoff --here` and resume on the other one"
            );
            crate::exit::with_appended_hint(error, &extra)
        }
        _ => error,
    })
}

fn abort_record(
    paths: &tidepack_core::Paths,
    repo_id: &RepoId,
    record: &mut OperationFile,
    reason: &str,
) {
    record.stage = Stage::Aborted;
    record.reason = Some(reason.to_string());
    let _ = state::write_operation_durable(paths, repo_id, &record.id.clone(), record);
}

fn owner_word(owner: &Option<String>, machine_id: &str) -> &'static str {
    match owner.as_deref() {
        None => "unowned",
        Some(id) if id == machine_id => "self",
        Some(_) => "other",
    }
}

/// Freeze the enrolled KEY wraps under the store lock shared with key
/// add/remove, checked and sorted. The returned set is exactly what a
/// reviewed push may publish; the lock is released before any network
/// I/O, and a later change is caught by comparing ids at apply.
fn freeze_key_inventory(store: &Store) -> Result<Vec<KeyFile>> {
    let txn = store.begin_write()?;
    let files = KeyFile::read_all_checked(store.dirs())?;
    txn.abort()?;
    Ok(files)
}

fn key_inventory_ids(files: &[KeyFile]) -> Vec<String> {
    files
        .iter()
        .map(|file| {
            file.name
                .strip_suffix(".age")
                .unwrap_or(&file.name)
                .to_owned()
        })
        .collect()
}

/// Digest of the reviewed send policy: the effective secret-scan
/// allow rules in order, which agent adapters are enabled, and the
/// remote binary the route would run. Drift detection only — it
/// binds consent to what was shown, it authorizes nothing.
fn policy_digest(
    allow: &[String],
    claude_enabled: bool,
    codex_enabled: bool,
    remote_bin: Option<&str>,
) -> String {
    let input = json!({
        "allow": allow,
        "agents": { "claude": claude_enabled, "codex": codex_enabled },
        "remote_bin": remote_bin,
    });
    hex::encode(blake3::hash(input.to_string().as_bytes()).as_bytes())
}

fn prepare_handoff(context: &Context, args: &HandoffArgs) -> Result<()> {
    let workspace = config::discover(&context.start_dir()?)?;
    guard_live(&workspace.root)?;
    if let Some(text) = &args.ref_name {
        let parsed = RefName::parse(text).map_err(|error| {
            Hinted::error(
                format!("'{text}' is not a ref name: {error}"),
                "use lower-case letters, digits, '.', '_', '-' and '/'",
            )
        })?;
        if parsed.is_side() {
            return Err(Hinted::conflict(
                "guided preparation cannot use a side ref",
                "prepare the ref itself, after taking or pulling it",
            ));
        }
    }
    let choice = session_choice(&args.agent, &args.session)?;
    let runtime = sync::runtime()?;
    let _entered = runtime.enter();
    let sync_args = crate::cli::SyncArgs {
        remote: args.remote.clone(),
        ref_name: args.ref_name.clone(),
    };
    let session = sync::start(context, &sync_args)?;
    let opened = &session.opened;
    let store = opened.engine.store();
    if let Some(choice) = &choice {
        let enabled = match choice.agent {
            AgentKind::Claude => opened.config.agents.claude,
            AgentKind::Codex => opened.config.agents.codex,
        };
        if !enabled {
            return Err(selection_error(
                SelectError::AgentDisabled {
                    agent: choice.agent,
                },
                "enable it or choose another session; nothing was prepared".to_string(),
            ));
        }
    }
    warn_recent_session_writes(context, opened);
    let sessions = snapshots::sessions_tree(
        context,
        opened,
        choice
            .as_ref()
            .map(|choice| (choice.agent, choice.id.clone())),
        tidepack_store::WriteOptions::default().lock_timeout,
    )?;
    let outcome = opened.engine.snap(
        &opened.checkout,
        SnapOptions {
            message: args.message.clone().unwrap_or_else(|| match &args.remote {
                Some(remote) => format!("handoff to {remote}"),
                None => "handoff".to_owned(),
            }),
            method: SnapMethod::Manual,
            sessions,
            allow_empty: false,
        },
        &output::StageLines(context.out.progress),
    )?;
    let head = match outcome {
        SnapOutcome::Created { id, side_ref, .. } => {
            if let Some(side) = &side_ref {
                return Err(Hinted::conflict(
                    format!(
                        "this workspace's snapshots go to {} because another machine owns {}",
                        side.name.as_str(),
                        session.ref_name.as_str()
                    ),
                    "take or pull the ref first, then prepare again",
                )
                .because("owned_elsewhere"));
            }
            id
        }
        SnapOutcome::NoChanges { head } => head,
        SnapOutcome::RefMoved { .. } => {
            return Err(Hinted::conflict(
                "the workspace kept changing while preparing; nothing was prepared",
                "another tidepack process is snapshotting this workspace; run prepare again",
            ));
        }
    };
    guard_snapshot(store, head)?;
    if let Some(choice) = &choice {
        validate_captured_choice(context, opened, head, choice)?;
    }
    let key = session.url.to_string();
    let (_scan, scanned_head) = sync::scan_before_push(
        store,
        &key,
        &session.ref_name,
        &session.secrets_allow,
        &context.out,
    )?;
    if scanned_head != Some(head) {
        return Err(Hinted::conflict(
            "the ref moved while preparing; nothing was recorded",
            "run prepare again",
        ));
    }

    // Read the reviewed remote state without creating anything.
    let expected: RemoteExpect = runtime.block_on(async {
        let result: Result<RemoteExpect> = async {
            match tidepack_transport::push::connect(store, session.remote.as_ref(), false).await {
                Ok(()) => {}
                Err(SyncError::NoRemoteRepo) => {
                    tidepack_transport::check_remote_absent(store, &key, &session.ref_name)?;
                    return Ok(RemoteExpect::Absent);
                }
                Err(error) => return Err(error.into()),
            }
            let found =
                read_remote_ref(store, session.remote.as_ref(), &key, &session.ref_name).await?;
            Ok(match found {
                None => RemoteExpect::Absent,
                Some(state) => {
                    let canonical = tidepack_transport::canonical_remote(&key);
                    store.record_observation(&canonical, &state)?;
                    RemoteExpect::At {
                        version: state.version,
                        fence: state.fence,
                        snapshot: state.snapshot,
                        owner: state.owner.clone(),
                    }
                }
            })
        }
        .await;
        let _ = session.remote.close().await;
        result
    })?;

    let repo_id = store.repo_id();
    let machine_id = opened.engine.machine().id.clone();
    let now = tidepack_store::store::now_ms();
    state::prune_operations(&context.paths, &repo_id, now);
    let op_id = state::new_operation_id()?;
    let key_ids: Vec<String> = key_inventory_ids(&freeze_key_inventory(store)?);
    // Pairing is verified before the plan is recorded: a stale
    // binding (endpoint swapped or its wrap removed) refuses the
    // prepare instead of persisting a plan that claims paired.
    let paired = pairing_local(
        context,
        &repo_id,
        &machine_id,
        &session.remote_name,
        &key,
        &key_ids,
        workspace
            .config
            .remotes
            .get(&session.remote_name)
            .and_then(|section| section.remote_bin.as_deref()),
    )?;
    if let Some(verified) = &paired {
        verify_pairing_recipient_live(verified, &session.remote_name)?;
    }
    let paired_key_id = paired.as_ref().map(|verified| verified.key_id.clone());
    let record = OperationFile {
        v: 3,
        kind: "operation".to_string(),
        repo_id: repo_id.to_string(),
        machine_id: machine_id.clone(),
        id: op_id.clone(),
        direction: Direction::Send,
        created_at_ms: now,
        expires_at_ms: now + 15 * 60 * 1000,
        stage: Stage::Prepared,
        ref_name: session.ref_name.as_str().to_string(),
        snapshot: head.to_string(),
        checkout: CheckoutPath::from_bytes(opened.checkout.path.as_os_str().as_encoded_bytes()),
        session: choice.as_ref().map(|choice| SessionRecord {
            agent: choice.agent.as_str().to_string(),
            id: choice.id.clone(),
        }),
        remote_name: session.remote_name.clone(),
        remote_url: key.clone(),
        key_ids: key_ids.clone(),
        baseline: None,
        policy_digest: Some(policy_digest(
            &session.secrets_allow,
            opened.config.agents.claude,
            opened.config.agents.codex,
            workspace
                .config
                .remotes
                .get(&session.remote_name)
                .and_then(|section| section.remote_bin.as_deref()),
        )),
        pairing_fingerprint: Some(pairing_fingerprint(paired.as_ref())),
        expected: ExpectRecord::from_transport(&expected),
        achieved: None,
        saved_ref: None,
        reason: None,
    };
    state::write_operation_durable(&context.paths, &repo_id, &record.id, &record)?;

    // Human summary and the JSON contract share these facts.
    let snapshot_rec = store.get_snapshot(&head)?;
    let manifest = snapshot_rec
        .sessions
        .and_then(|root| read_captured_files(&opened.engine, store, root).ok())
        .and_then(|files| captured_manifest(&files));
    let total_sessions: usize = manifest
        .as_ref()
        .map_or(0, |m| m.agents.iter().map(|a| a.sessions.len()).sum());
    let out = &context.out;
    out.line(format!(
        "prepared handoff of '{}' to {} (operation {op_id})",
        workspace.name(),
        session.remote_name
    ));
    let remote_line = match &expected {
        RemoteExpect::Absent => format!("  {}     no copy yet", session.remote_name),
        RemoteExpect::At {
            version,
            fence,
            owner,
            ..
        } => format!(
            "  {}     at version {version}, fence {fence}, owned by {}",
            session.remote_name,
            match owner_word(owner, &machine_id) {
                "self" => "this machine",
                "other" => "another machine",
                _ => "no one",
            }
        ),
    };
    let scope_line = match &expected {
        RemoteExpect::Absent => format!("(first copy to {})", session.remote_name),
        RemoteExpect::At {
            snapshot: remote_snap,
            ..
        } => {
            if store.db().snapshot_row(remote_snap)?.is_some() {
                let remote_root = store.get_snapshot(remote_snap)?.root;
                let diffs = diff_trees(
                    store.as_ref(),
                    remote_root,
                    snapshot_rec.root,
                    DiffOptions::default(),
                )?;
                let mut sizes: std::collections::BTreeMap<Vec<u8>, u64> =
                    std::collections::BTreeMap::new();
                for item in opened.engine.walk_tree(snapshot_rec.root) {
                    let (path, entry) = item?;
                    if let Entry::File { size, .. } = entry {
                        sizes.insert(path, size);
                    }
                }
                let bytes: u64 = diffs
                    .iter()
                    .filter_map(|(path, _)| sizes.get(path).copied())
                    .sum();
                format!(
                    "({} changed since {}'s copy, {} to send at most)",
                    output::counted(diffs.len() as u64, "file", "files"),
                    session.remote_name,
                    output::bytes(bytes)
                )
            } else {
                "(remote state recorded; send size not estimated)".to_string()
            }
        }
    };
    out.line(format!(
        "  snapshot   {}  {scope_line}",
        output::short(&head)
    ));
    let (session_settling, session_partial_tail) = session_evidence(context, opened);
    let session_state = if session_partial_tail {
        "last turn may be incomplete"
    } else if session_settling {
        "still being written"
    } else {
        "complete"
    };
    match &choice {
        Some(choice) => {
            let others = total_sessions.saturating_sub(1);
            out.line(format!(
                "  session    {} {}  ({}; {} other session{} travel but won't launch)",
                choice.agent,
                mask_id(&choice.id),
                session_state,
                others,
                if others == 1 { "" } else { "s" }
            ));
        }
        None => {
            out.line(format!(
                "  session    {total_sessions} session{} travel; none selected to launch",
                if total_sessions == 1 { "" } else { "s" }
            ));
        }
    }
    match &paired_key_id {
        Some(paired) => {
            out.line(format!(
                "  readers    {} key{} ({}); this machine is paired with {} (key {})",
                key_ids.len(),
                if key_ids.len() == 1 { "" } else { "s" },
                key_ids.join(", "),
                session.remote_name,
                paired,
            ));
        }
        None => {
            out.line(format!(
                "  readers    {} key{} ({})",
                key_ids.len(),
                if key_ids.len() == 1 { "" } else { "s" },
                key_ids.join(", ")
            ));
        }
    }
    out.line(remote_line);
    out.line(format!(
        "  expires    {} UTC (15 minutes)",
        &output::utc(record.expires_at_ms)[11..16]
    ));
    out.line("review, then run in a terminal:");
    out.line(format!("    tidepack handoff --apply {op_id}"));

    let (remote_state, remote_snapshot, remote_version, remote_fence, remote_owner, remote_reason) =
        match &expected {
            RemoteExpect::Absent => ("absent", None, None, None, "unknown", None),
            RemoteExpect::At {
                version,
                fence,
                snapshot,
                owner,
            } => {
                let word = owner_word(owner, &machine_id);
                if *snapshot == head {
                    (
                        "matches",
                        Some(*snapshot),
                        Some(*version),
                        Some(*fence),
                        word,
                        None,
                    )
                } else if store.db().snapshot_row(snapshot)?.is_none() {
                    (
                        "unknown",
                        Some(*snapshot),
                        Some(*version),
                        Some(*fence),
                        word,
                        Some("remote_head_not_local"),
                    )
                } else if tidepack_transport::is_ancestor(store, *snapshot, head)? {
                    (
                        "behind",
                        Some(*snapshot),
                        Some(*version),
                        Some(*fence),
                        word,
                        None,
                    )
                } else if tidepack_transport::is_ancestor(store, head, *snapshot)? {
                    (
                        "ahead",
                        Some(*snapshot),
                        Some(*version),
                        Some(*fence),
                        word,
                        None,
                    )
                } else {
                    (
                        "diverged",
                        Some(*snapshot),
                        Some(*version),
                        Some(*fence),
                        word,
                        None,
                    )
                }
            }
        };
    let mut prepare_warnings: Vec<&str> = Vec::new();
    if session_settling {
        prepare_warnings.push("session_settling");
    }
    if session_partial_tail {
        prepare_warnings.push("session_partial_tail");
    }
    out.json(&json!({
        "schema_version": 1,
        "operation_id": op_id,
        "state": "prepared",
        "ref": session.ref_name.as_str(),
        "snapshot": head.to_string(),
        "session": choice.as_ref().map(|choice| json!({ "agent": choice.agent.as_str(), "id": choice.id })),
        "remote": {
            "name": session.remote_name,
            "state": remote_state,
            "snapshot": remote_snapshot.map(|id| id.to_string()),
            "version": remote_version,
            "fence": remote_fence,
            "owner": remote_owner,
            "reason": remote_reason,
        },
        "blockers": [],
        "readers": {
            "total": key_ids.len(),
            "ids": key_ids,
            "paired": paired_key_id.is_some(),
            "paired_key_id": paired_key_id,
        },
        "sessions_total": total_sessions,
        "sessions_other": total_sessions.saturating_sub(usize::from(choice.is_some())),
        "session_settling": session_settling,
        "session_partial_tail": session_partial_tail,
        "warnings": prepare_warnings,
        "expires_at_ms": record.expires_at_ms,
        "next_action": "apply",
    }));
    Ok(())
}

/// A pairing binding that passed every local check: complete
/// stage, endpoint and enrolled key present, and the transfer route
/// running the enrollment executable.
struct VerifiedPairing {
    key_id: String,
    recipient: String,
    url: String,
    remote_bin: Option<String>,
}

/// The enrollment executable and the default name one program.
fn normalize_remote_bin(bin: Option<&str>) -> Option<String> {
    bin.filter(|bin| !bin.is_empty() && *bin != "tidepack")
        .map(str::to_owned)
}

/// Local pairing verification (no network): complete stage, endpoint
/// canonically equal, enrolled key in the reviewed inventory, and
/// the transfer route's executable equal to the enrollment one. A
/// missing record is simply unpaired here; callers that reviewed a
/// pairing at prepare detect its disappearance through the record
/// fingerprint, not through this lookup.
fn pairing_local(
    context: &Context,
    repo_id: &RepoId,
    machine_id: &str,
    remote_name: &str,
    remote_url: &str,
    key_ids: &[String],
    transfer_remote_bin: Option<&str>,
) -> Result<Option<VerifiedPairing>> {
    let Some(record) = state::read_pairing(&context.paths, repo_id, machine_id, remote_name)?
    else {
        return Ok(None);
    };
    let new_name_hint = "check the host yourself before trusting a new key, then pair under a new name with `tidepack pair <new-name> --ssh <host>`".to_string();
    let valid = record.stage == "complete"
        && !record.key_id.is_empty()
        && tidepack_transport::canonical_remote(&record.url)
            == tidepack_transport::canonical_remote(remote_url)
        && key_ids.iter().any(|id| id == &record.key_id);
    if !valid {
        return Err(Hinted::conflict(
            format!(
                "the pairing for '{remote_name}' no longer matches this destination; nothing was sent"
            ),
            format!(
                "the destination or its enrolled key changed since pairing; {new_name_hint}, or remove the stale binding before handing off"
            ),
        ));
    }
    if normalize_remote_bin(record.remote_bin.as_deref())
        != normalize_remote_bin(transfer_remote_bin)
    {
        return Err(Hinted::conflict(
            format!(
                "the remote executable for '{remote_name}' changed since pairing; nothing was sent"
            ),
            format!(
                "transfers would run a different program than the enrollment was verified with; restore the paired executable in the remote config, or {new_name_hint}"
            ),
        ));
    }
    Ok(Some(VerifiedPairing {
        key_id: record.key_id,
        recipient: record.recipient,
        url: record.url,
        remote_bin: record.remote_bin,
    }))
}

/// Live recipient verification (network, read-only on the receiver):
/// the binding alone is not enough — the receiver may have
/// regenerated its identity since pairing (same SSH address, new
/// recipient), and the enrolled wrap would not open the store
/// there. The lookup runs the enrollment executable with
/// `--existing-only`, so revalidation creates nothing on the host.
fn verify_pairing_recipient_live(verified: &VerifiedPairing, remote_name: &str) -> Result<()> {
    let new_name_hint = "check the host's new key yourself before trusting it, then pair under a new name with `tidepack pair <new-name> --ssh <host>`".to_string();
    let url = RemoteUrl::parse(&verified.url).map_err(|error| {
        Hinted::conflict(
            format!(
                "the pairing for '{remote_name}' no longer matches this destination; nothing was sent"
            ),
            format!("the paired endpoint is unreadable ({error}); {new_name_hint}"),
        )
    })?;
    let RemoteUrl::Ssh { host, .. } = &url else {
        return Err(Hinted::conflict(
            format!(
                "the pairing for '{remote_name}' no longer matches this destination; nothing was sent"
            ),
            format!("pairing is an SSH trust binding; {new_name_hint}"),
        ));
    };
    let ssh_command = std::env::var("TIDEPACK_SSH_COMMAND")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let argv = tidepack_transport::key_show_argv_existing(
        &url,
        verified.remote_bin.as_deref(),
        ssh_command.as_deref(),
    )
    .map_err(|error| Hinted::error(error.to_string(), "check the paired ssh host"))?;
    let fetched = super::pair::lookup_recipient(&argv, host)?;
    if fetched != verified.recipient {
        return Err(Hinted::conflict(
            format!(
                "the receiver for '{remote_name}' now offers a different key than the one paired; nothing was sent"
            ),
            format!(
                "its identity changed since pairing (the enrolled wrap would not open the store there); {new_name_hint}"
            ),
        ));
    }
    Ok(())
}

/// Fingerprint of the pairing state reviewed at prepare, persisted
/// in the send record. `None` (unpaired) fingerprints the absence
/// itself, so a pairing that appears or vanishes between prepare
/// and apply is drift either way.
fn pairing_fingerprint(paired: Option<&VerifiedPairing>) -> String {
    let input = json!({
        "paired": paired.is_some(),
        "key_id": paired.map(|p| p.key_id.as_str()),
        "recipient": paired.map(|p| p.recipient.as_str()),
        "url": paired.map(|p| tidepack_transport::canonical_remote(&p.url)),
        "remote_bin": paired.and_then(|p| normalize_remote_bin(p.remote_bin.as_deref())),
    });
    hex::encode(blake3::hash(input.to_string().as_bytes()).as_bytes())
}

/// Abort a still-Prepared record from an unlocked validation pass,
/// under a short lock, without regressing a record another worker
/// already moved past Prepared.
fn abort_if_prepared(
    context: &Context,
    repo_id: &RepoId,
    machine_id: &str,
    op_id: &str,
    reason: &str,
) {
    let Ok(_lock) = state::operation_lock(&context.paths, repo_id) else {
        return;
    };
    if let Ok(Some(mut record)) = state::read_operation(&context.paths, repo_id, machine_id, op_id)
        && record.stage == Stage::Prepared
    {
        abort_record(&context.paths, repo_id, &mut record, reason);
    }
}

/// Everything one apply validation pass proves, plus the connection
/// built from the validated route. Publication must go through this
/// exact `remote`/`url` — never a second config discovery.
struct ValidatedSend {
    snapshot_id: ObjectId,
    ref_name: RefName,
    choice: Option<SessionChoice>,
    expected: RemoteExpect,
    remote_name: String,
    remote_url: String,
    url: RemoteUrl,
    remote: Arc<dyn Remote>,
    frozen_keys: Vec<KeyFile>,
    pairing: Option<VerifiedPairing>,
}

/// Revalidate the complete reviewed input set for one Prepared
/// record: stage, creation/expiry window, workspace bytes, every
/// enabled captured file, endpoint and remote binary, scan policy,
/// pairing binding, frozen readers, scan scope and the authenticated
/// remote expectation. Drift aborts the record definite
/// (`inputs_changed`/`remote_moved`/`scan_blocked`); nothing is sent
/// and `Sending` is never persisted by a failing pass. Runs under
/// the operation lock (held by the caller), before and after consent.
fn validate_local_send(
    context: &Context,
    opened: &crate::context::Opened,
    store: &Store,
    repo_id: &RepoId,
    machine_id: &str,
    record: &mut OperationFile,
) -> Result<ValidatedSend> {
    match record.stage {
        Stage::Prepared => {}
        Stage::Sending | Stage::OutcomeUnknown => {
            return Err(Hinted::error(
                "this handoff's outcome is unknown",
                format!(
                    "check with `tidepack operation show {} --refresh` before doing anything else",
                    record.id
                ),
            )
            .because("outcome_unknown"));
        }
        stage => {
            return Err(Hinted::error(
                format!("operation {} is already {:?}", record.id, stage),
                "inspect it with `tidepack operation show`",
            ));
        }
    }
    if record.policy_digest.is_none() {
        return Err(Hinted::error(
            "this prepared handoff predates policy binding; nothing was sent",
            "run `tidepack handoff --prepare` again",
        ));
    }
    if record.pairing_fingerprint.is_none() {
        return Err(Hinted::error(
            "this prepared handoff predates pairing binding; nothing was sent",
            "run `tidepack handoff --prepare` again",
        ));
    }
    let now = tidepack_store::store::now_ms();
    if now < record.created_at_ms {
        return Err(Hinted::error(
            "this prepared handoff is dated in the future; nothing was sent",
            "check this machine's clock, then run the apply again",
        ));
    }
    if now > record.expires_at_ms {
        record.stage = Stage::Expired;
        record.reason = Some("expired".to_string());
        let _ = state::write_operation_durable(&context.paths, repo_id, &record.id, record);
        return Err(Hinted::error(
            "this prepared handoff has expired; nothing was sent",
            "run `tidepack handoff --prepare` again",
        )
        .because("plan_expired"));
    }
    let snapshot_id: ObjectId = record.snapshot.parse().map_err(|_| {
        Hinted::error(
            "the operation record holds a bad snapshot id",
            "inspect it with `tidepack operation show`",
        )
    })?;
    let ref_name = RefName::parse(&record.ref_name).map_err(|error| {
        Hinted::error(
            format!("the operation record holds a bad ref: {error}"),
            "inspect it with `tidepack operation show`",
        )
    })?;
    let choice = record.session.as_ref().and_then(|session| {
        AgentKind::parse(&session.agent).and_then(|kind| SessionChoice::new(kind, &session.id))
    });
    guard_snapshot(store, snapshot_id)?;

    let inputs_changed = |record: &mut OperationFile| {
        abort_record(&context.paths, repo_id, record, "inputs_changed");
    };
    let changed_refusal = || {
        Hinted::conflict(
            "the workspace changed since prepare; nothing was sent",
            "run `tidepack handoff --prepare` again",
        )
        .because("inputs_changed")
    };
    let snapshot_rec = store.get_snapshot(&snapshot_id)?;
    let workspace_changes = diff_with_folder(
        &opened.engine,
        snapshot_rec.root,
        &opened.checkout,
        DiffOptions::default(),
    )?;
    if !workspace_changes.is_empty()
        || opened.checkout.path.as_os_str().as_encoded_bytes()
            != record.checkout.to_bytes().as_slice()
    {
        inputs_changed(record);
        return Err(changed_refusal());
    }
    // Fresh config governs this pass: endpoint, policy and adapter
    // enablement are read now, not from the copy opened before the
    // prompt, so a config edit during consent is drift, not a route.
    let fresh_config = config::discover(&context.start_dir()?)?;
    {
        let owned = adapters(&context.paths);
        let enabled: Vec<&dyn SessionAdapter> = owned
            .iter()
            .filter_map(|adapter| {
                let on = match adapter.agent() {
                    AgentKind::Claude => fresh_config.config.agents.claude,
                    AgentKind::Codex => fresh_config.config.agents.codex,
                };
                on.then(|| adapter.as_ref())
            })
            .collect();
        let hints: Vec<(AgentKind, String)> = choice
            .as_ref()
            .map(|choice| vec![(choice.agent, choice.id.clone())])
            .unwrap_or_default();
        let now_files = tidepack_agents::capture_files(&enabled, &opened.checkout.path, &hints)?;
        let then_files: Vec<CapturedFile> = match snapshot_rec.sessions {
            Some(root) => read_captured_files(&opened.engine, store, root)?,
            None => Vec::new(),
        };
        // Every traveling file counts — the chosen session only picks
        // the launch. Excluding another agent's bytes would release a
        // snapshot the reviewer never saw. Only the manifest is
        // excluded (volatile metadata), and duplicate paths refuse.
        let collect = |files: &[CapturedFile]| {
            let mut map: std::collections::BTreeMap<Vec<u8>, Vec<u8>> =
                std::collections::BTreeMap::new();
            let mut duplicate = false;
            for file in files {
                if file.path == b"manifest.json" {
                    continue;
                }
                if map.insert(file.path.clone(), file.bytes.clone()).is_some() {
                    duplicate = true;
                }
            }
            (map, duplicate)
        };
        let (now_map, now_dup) = collect(now_files.as_deref().unwrap_or_default());
        let (then_map, then_dup) = collect(&then_files);
        if now_dup || then_dup || now_map != then_map {
            inputs_changed(record);
            return Err(changed_refusal());
        }
    }
    let remote_bin: Option<String> = match fresh_config.config.remotes.get(&record.remote_name) {
        Some(section) => {
            let current_url = RemoteUrl::parse(&section.url)
                .map(|url| url.to_string())
                .ok();
            if current_url.as_deref() != Some(record.remote_url.as_str()) {
                inputs_changed(record);
                return Err(Hinted::conflict(
                    "the remote endpoint changed since prepare; nothing was sent",
                    "run `tidepack handoff --prepare` again",
                )
                .because("inputs_changed"));
            }
            section.remote_bin.clone()
        }
        None => {
            inputs_changed(record);
            return Err(Hinted::conflict(
                "the remote is no longer configured; nothing was sent",
                "run `tidepack handoff --prepare` again",
            )
            .because("inputs_changed"));
        }
    };
    let current_policy = policy_digest(
        &fresh_config.config.secrets.allow,
        fresh_config.config.agents.claude,
        fresh_config.config.agents.codex,
        remote_bin.as_deref(),
    );
    if record.policy_digest.as_deref() != Some(current_policy.as_str()) {
        inputs_changed(record);
        return Err(Hinted::conflict(
            "the scan policy changed since prepare; nothing was sent",
            "run `tidepack handoff --prepare` again and review who can decrypt the handoff",
        )
        .because("inputs_changed"));
    }
    let frozen = freeze_key_inventory(store)?;
    if key_inventory_ids(&frozen) != record.key_ids {
        inputs_changed(record);
        return Err(Hinted::conflict(
            "the readers changed since prepare; nothing was sent",
            "run `tidepack handoff --prepare` again and review who can decrypt the handoff",
        )
        .because("inputs_changed"));
    }
    let paired = match pairing_local(
        context,
        repo_id,
        machine_id,
        &record.remote_name,
        &record.remote_url,
        &record.key_ids,
        remote_bin.as_deref(),
    ) {
        Ok(paired) => paired,
        Err(error) => {
            inputs_changed(record);
            return Err(error);
        }
    };
    if pairing_fingerprint(paired.as_ref()) != record.pairing_fingerprint.as_deref().unwrap_or("") {
        inputs_changed(record);
        return Err(Hinted::conflict(
            "the pairing changed since prepare; nothing was sent",
            "run `tidepack handoff --prepare` again and review who can decrypt the handoff",
        )
        .because("inputs_changed"));
    }
    let scanned = sync::scan_before_push(
        store,
        &record.remote_url,
        &ref_name,
        &fresh_config.config.secrets.allow,
        &context.out,
    );
    let scanned_head = match scanned {
        Ok((_, scanned_head)) => scanned_head,
        Err(error) => {
            abort_record(&context.paths, repo_id, record, "scan_blocked");
            return Err(error);
        }
    };
    if scanned_head != Some(snapshot_id) {
        inputs_changed(record);
        return Err(changed_refusal());
    }

    // Build (but do not yet contact) the connection from the
    // validated route. Contact happens in validate_remote_send,
    // outside the operation lock.
    let expected = record.expected.to_transport()?;
    let (url, remote) = sync::remote_for(
        context,
        &fresh_config,
        &record.remote_name,
        store.crypto().clone(),
    )?;
    Ok(ValidatedSend {
        snapshot_id,
        ref_name,
        choice,
        expected,
        remote_name: record.remote_name.clone(),
        remote_url: record.remote_url.clone(),
        url,
        remote,
        frozen_keys: frozen,
        pairing: paired,
    })
}

/// Network half of apply validation, run with no operation lock
/// held: the live recipient lookup (existing identity only, so the
/// receiver is never written) and the authenticated remote
/// expectation check. Definite refusals abort a still-Prepared
/// record under a short lock; nothing is sent here.
fn validate_remote_send(
    context: &Context,
    store: &Store,
    repo_id: &RepoId,
    machine_id: &str,
    runtime: &tokio::runtime::Runtime,
    validated: &ValidatedSend,
    op_id: &str,
) -> Result<()> {
    if let Some(paired) = &validated.pairing
        && let Err(error) = verify_pairing_recipient_live(paired, &validated.remote_name)
    {
        abort_if_prepared(context, repo_id, machine_id, op_id, "inputs_changed");
        return Err(error);
    }
    let remote_check: tidepack_transport::Result<()> = runtime.block_on(async {
        match tidepack_transport::push::connect(store, validated.remote.as_ref(), false).await {
            Ok(()) => {
                let found = read_remote_ref(
                    store,
                    validated.remote.as_ref(),
                    &validated.remote_url,
                    &validated.ref_name,
                )
                .await?;
                if let Some(state) = &found {
                    let canonical = tidepack_transport::canonical_remote(&validated.remote_url);
                    store.record_observation(&canonical, state)?;
                }
                tidepack_transport::check_remote_expect(&validated.expected, found.as_ref())
            }
            Err(SyncError::NoRemoteRepo) => {
                tidepack_transport::check_remote_absent(
                    store,
                    &validated.remote_url,
                    &validated.ref_name,
                )?;
                tidepack_transport::check_remote_expect(&validated.expected, None)
            }
            Err(error) => Err(error),
        }
    });
    match remote_check {
        Ok(()) => Ok(()),
        Err(error @ SyncError::RemoteMoved { .. }) => {
            abort_if_prepared(context, repo_id, machine_id, op_id, "remote_moved");
            Err(error.into())
        }
        Err(error) => Err(error.into()),
    }
}

/// Stage and validity-window gate for a record about to be acted
/// on. Terminal stages are reported as already-that-stage (never
/// through expiry logic, which must not rewrite them); only a
/// Prepared record can expire.
fn check_stage_and_window(
    context: &Context,
    repo_id: &RepoId,
    record: &mut OperationFile,
) -> Result<()> {
    match record.stage {
        Stage::Prepared => {}
        Stage::Sending | Stage::OutcomeUnknown => {
            return Err(Hinted::error(
                "this handoff's outcome is unknown",
                format!(
                    "check with `tidepack operation show {} --refresh` before doing anything else",
                    record.id
                ),
            )
            .because("outcome_unknown"));
        }
        stage => {
            return Err(Hinted::error(
                format!("operation {} is already {:?}", record.id, stage),
                "inspect it with `tidepack operation show`",
            ));
        }
    }
    let now = tidepack_store::store::now_ms();
    if now < record.created_at_ms {
        return Err(Hinted::error(
            "this prepared handoff is dated in the future; nothing was sent",
            "check this machine's clock, then run the apply again",
        ));
    }
    if now > record.expires_at_ms {
        record.stage = Stage::Expired;
        record.reason = Some("expired".to_string());
        let _ = state::write_operation_durable(&context.paths, repo_id, &record.id, record);
        return Err(Hinted::error(
            "this prepared handoff has expired; nothing was sent",
            "run `tidepack handoff --prepare` again",
        )
        .because("plan_expired"));
    }
    Ok(())
}

/// Whether the immutable inputs of two reads of the same record
/// still describe the reviewed handoff.
fn same_immutable_inputs(a: &OperationFile, b: &OperationFile) -> bool {
    a.remote_name == b.remote_name
        && a.remote_url == b.remote_url
        && a.snapshot == b.snapshot
        && a.ref_name == b.ref_name
        && a.checkout == b.checkout
        && a.session == b.session
        && a.key_ids == b.key_ids
        && a.policy_digest == b.policy_digest
        && a.pairing_fingerprint == b.pairing_fingerprint
        && a.expected == b.expected
        && a.created_at_ms == b.created_at_ms
        && a.expires_at_ms == b.expires_at_ms
}

fn apply_handoff(context: &Context, op_id: &str) -> Result<()> {
    let workspace = config::discover(&context.start_dir()?)?;
    let opened = context.open()?;
    let store = opened.engine.store();
    let repo_id = store.repo_id();
    let machine_id = opened.engine.machine().id.clone();
    let runtime = sync::runtime()?;
    let _entered = runtime.enter();

    // Before the prompt: local validation under the operation lock, network
    // validation (pairing lookup, remote read) with no lock held,
    // then the prompt. Nothing has been sent by then.
    struct Reviewed {
        snapshot_id: ObjectId,
        ref_name: RefName,
        choice: Option<SessionChoice>,
        remote_name: String,
        remote_url: String,
        prompt: String,
        /// The record exactly as read for the prompt. Revalidation
        /// compares every immutable input against this snapshot, so
        /// consent cannot be transferred to a different record
        /// (e.g. destination edited in the file during the prompt).
        immutable: OperationFile,
    }
    let reviewed: Reviewed = {
        let (validated, immutable) = {
            let _lock = state::operation_lock(&context.paths, &repo_id)?;
            let Some(mut record) =
                state::read_operation(&context.paths, &repo_id, &machine_id, op_id)?
            else {
                return Err(Hinted::error(
                    format!("no operation {op_id} on this machine"),
                    "check the id from the prepare output",
                ));
            };
            if record.direction != Direction::Send {
                return Err(Hinted::error(
                    "that operation is a resume record, not a prepared handoff",
                    "inspect it with `tidepack operation show`",
                ));
            }
            let immutable = record.clone();
            let validated =
                validate_local_send(context, &opened, store, &repo_id, &machine_id, &mut record)?;
            (validated, immutable)
        };
        validate_remote_send(
            context,
            store,
            &repo_id,
            &machine_id,
            &runtime,
            &validated,
            op_id,
        )?;
        let prompt = format!(
            "send snapshot {} of '{}' to {} and give up ownership? [y/N] ",
            output::short(&validated.snapshot_id),
            workspace.name(),
            validated.remote_name
        );
        Reviewed {
            snapshot_id: validated.snapshot_id,
            ref_name: validated.ref_name,
            choice: validated.choice,
            remote_name: validated.remote_name.clone(),
            remote_url: validated.remote_url.clone(),
            prompt,
            immutable,
        }
    };

    // Consent: no locks held.
    match crate::confirm::confirm(&reviewed.prompt) {
        Ok(true) => {}
        Ok(false) => {
            let _lock = state::operation_lock(&context.paths, &repo_id)?;
            if let Some(mut record) =
                state::read_operation(&context.paths, &repo_id, &machine_id, op_id)?
                && record.stage == Stage::Prepared
            {
                abort_record(&context.paths, &repo_id, &mut record, "declined");
            }
            return Err(Hinted::error(
                "apply declined; nothing was sent",
                "run `tidepack handoff --prepare` again when ready",
            ));
        }
        Err(error) if error.downcast_ref::<crate::confirm::NoTerminal>().is_some() => {
            return Err(Hinted::usage(
                "no terminal available to confirm sending",
                format!("run this in a terminal: tidepack handoff --apply {op_id}"),
            )
            .because("needs_terminal"));
        }
        Err(error) => return Err(error),
    }

    // After consent: local revalidation under the lock,
    // network revalidation unlocked, then a final short lock that
    // rechecks stage, immutable inputs and the expiry window
    // immediately before persisting `Sending`. A plan that lapses
    // during the network wait expires here, unsent; a record another
    // terminal already released is reported as released, never as
    // expired or "nothing was sent".
    let validated =
        {
            let validated_local = {
                let _lock = state::operation_lock(&context.paths, &repo_id)?;
                let Some(mut record) =
                    state::read_operation(&context.paths, &repo_id, &machine_id, op_id)?
                else {
                    return Err(Hinted::error(
                        format!("no operation {op_id} on this machine"),
                        "check the id from the prepare output",
                    ));
                };
                if record.direction != Direction::Send {
                    return Err(Hinted::error(
                        "that operation is a resume record, not a prepared handoff",
                        "inspect it with `tidepack operation show`",
                    ));
                }
                check_stage_and_window(context, &repo_id, &mut record)?;
                if !same_immutable_inputs(&record, &reviewed.immutable) {
                    abort_record(&context.paths, &repo_id, &mut record, "inputs_changed");
                    return Err(Hinted::conflict(
                    "the prepared handoff changed while waiting for confirmation; nothing was sent",
                    "run `tidepack handoff --prepare` again and review the destination it shows",
                ).because("inputs_changed"));
                }
                validate_local_send(context, &opened, store, &repo_id, &machine_id, &mut record)?
            };
            validate_remote_send(
                context,
                store,
                &repo_id,
                &machine_id,
                &runtime,
                &validated_local,
                op_id,
            )?;
            // Final commit: no network, no prompt — just the authoritative
            // recheck and the intent write, under one short lock.
            {
                let _lock = state::operation_lock(&context.paths, &repo_id)?;
                let Some(mut record) =
                    state::read_operation(&context.paths, &repo_id, &machine_id, op_id)?
                else {
                    return Err(Hinted::error(
                        format!("no operation {op_id} on this machine"),
                        "check the id from the prepare output",
                    ));
                };
                check_stage_and_window(context, &repo_id, &mut record)?;
                if !same_immutable_inputs(&record, &reviewed.immutable) {
                    abort_record(&context.paths, &repo_id, &mut record, "inputs_changed");
                    return Err(Hinted::conflict(
                    "the prepared handoff changed while waiting for confirmation; nothing was sent",
                    "run `tidepack handoff --prepare` again and review the destination it shows",
                ).because("inputs_changed"));
                }
                record.stage = Stage::Sending;
                state::write_operation_durable(&context.paths, &repo_id, &record.id, &record)?;
            }
            validated_local
        };
    let frozen_keys = validated.frozen_keys;
    let url = validated.url;
    let remote = validated.remote;
    tidepack_store::failpoint("handoff.after_sending_intent");

    // Publication with no locks held, through the exact
    // connection revalidated above — no second config discovery can
    // reroute the bytes or the bookkeeping after consent.
    let machine = opened.engine.machine();
    let target = SyncTarget {
        remote_name: &reviewed.remote_url,
        ref_name: &reviewed.ref_name,
        machine_id: &machine.id,
        machine_name: &machine.name,
    };
    let result = runtime.block_on(async {
        let pushed = push_classified(
            store,
            remote.clone(),
            &target,
            PushOptions {
                release: true,
                expected_head: Some(validated.snapshot_id),
                expected_remote: Some(validated.expected.clone()),
                key_files: Some(frozen_keys),
                ..PushOptions::default()
            },
        )
        .await;
        let _ = remote.close().await;
        pushed
    });

    // Record the outcome under the operation lock, never regressing a
    // record a refresh already reconciled past Sending.
    let mark_sending = |stage: Stage, reason: Option<&str>| -> Result<()> {
        let _lock = state::operation_lock(&context.paths, &repo_id)?;
        if let Some(mut record) =
            state::read_operation(&context.paths, &repo_id, &machine_id, op_id)?
            && record.stage == Stage::Sending
        {
            record.stage = stage;
            record.reason = reason.map(str::to_owned);
            state::write_operation_durable(&context.paths, &repo_id, &record.id, &record)?;
        }
        Ok(())
    };
    match result {
        Ok(report) => {
            tidepack_store::failpoint("handoff.after_cas_before_record");
            {
                let _lock = state::operation_lock(&context.paths, &repo_id)?;
                if let Some(mut record) =
                    state::read_operation(&context.paths, &repo_id, &machine_id, op_id)?
                    && record.stage == Stage::Sending
                {
                    record.stage = Stage::Released;
                    record.achieved = Some(Achieved {
                        version: report.version,
                        fence: report.fence,
                    });
                    record.reason = None;
                    state::write_operation_durable(&context.paths, &repo_id, &record.id, &record)?;
                }
            }
            emit_handoff_success(
                context,
                &HandoffSuccess {
                    first_line: format!(
                        "released '{}' to {} (snapshot {}, {} sent)",
                        workspace.name(),
                        reviewed.remote_name,
                        output::short(&reviewed.snapshot_id),
                        output::bytes(report.bytes_sent)
                    ),
                    remote_name: &reviewed.remote_name,
                    url: &url,
                    url_key: &reviewed.remote_url,
                    ref_name: &reviewed.ref_name,
                    repository: repo_id,
                    snapshot_id: reviewed.snapshot_id,
                    bytes_sent: report.bytes_sent,
                    released: report.released,
                    fence: report.fence,
                    side_ref: None,
                    choice: reviewed.choice.as_ref(),
                    expect_snapshot: Some(reviewed.snapshot_id),
                    extra: vec![("operation_id", json!(op_id))],
                },
            );
            Ok(())
        }
        Err(failure) => {
            if let Some((version, fence)) = failure.achieved {
                // The CAS landed; only local recording failed. Journal
                // the release, then report the local failure for
                // repair — never a blind retry.
                let _lock = state::operation_lock(&context.paths, &repo_id)?;
                if let Some(mut record) =
                    state::read_operation(&context.paths, &repo_id, &machine_id, op_id)?
                    && record.stage == Stage::Sending
                {
                    record.stage = Stage::Released;
                    record.achieved = Some(Achieved { version, fence });
                    record.reason = None;
                    state::write_operation_durable(&context.paths, &repo_id, &record.id, &record)?;
                }
                return Err(Hinted::error(
                    "the handoff was sent but this machine could not record it locally",
                    format!(
                        "check with `tidepack operation show {op_id} --refresh` to reconcile the record, and `tidepack pull` to repair this machine's local record"
                    ),
                ).because("recorded_remotely"));
            }
            let cas_may_have_sent = failure.cas_may_have_sent;
            match failure.error {
                error @ SyncError::RemoteMoved { .. } => {
                    mark_sending(Stage::Aborted, Some("remote_moved"))?;
                    Err(error.into())
                }
                error @ SyncError::HeadMoved { .. } => {
                    mark_sending(Stage::Aborted, Some("inputs_changed"))?;
                    Err(error.into())
                }
                error @ (SyncError::Fenced { .. }
                | SyncError::Diverged { .. }
                | SyncError::Conflict { .. }
                | SyncError::LeaseLost
                | SyncError::RemoteChangedDuringPush { .. }) => {
                    mark_sending(Stage::Aborted, Some("conflict"))?;
                    Err(error.into())
                }
                error @ (SyncError::RemoteTampered { .. }
                | SyncError::RemoteRolledBack { .. }
                | SyncError::CorruptRemote { .. }
                | SyncError::RemoteIncomplete { .. }) => Err(error.into()),
                error if cas_may_have_sent => {
                    mark_sending(Stage::OutcomeUnknown, Some("reply_lost"))?;
                    let _ = error;
                    Err(Hinted::error(
                        format!(
                            "the handoff was sent but {}'s answer was lost; ownership may or may not have moved",
                            reviewed.remote_name
                        ),
                        format!(
                            "check with `tidepack operation show {op_id} --refresh`; do not run the handoff again until it says what happened"
                        ),
                    ).because("outcome_unknown"))
                }
                error => {
                    // Definitively before the CAS: close the plan so a
                    // fresh prepare can start clean.
                    mark_sending(Stage::Aborted, Some("conflict"))?;
                    Err(error.into())
                }
            }
        }
    }
}

/// The snapshot a one-shot handoff moves.
struct HandoffSnapshot {
    head: ObjectId,
    side_ref: Option<String>,
    choice: Option<SessionChoice>,
}

/// Snapshot the workspace for a one-shot handoff: check the chosen
/// conversation, warn about a session still being written, and refuse a
/// checkout that cannot stand alone.
fn snapshot_for_handoff(
    context: &Context,
    opened: &crate::context::Opened,
    args: &HandoffArgs,
) -> Result<HandoffSnapshot> {
    let choice = session_choice(&args.agent, &args.session)?;
    if let Some(choice) = &choice {
        let enabled = match choice.agent {
            AgentKind::Claude => opened.config.agents.claude,
            AgentKind::Codex => opened.config.agents.codex,
        };
        if !enabled {
            return Err(selection_error(
                SelectError::AgentDisabled {
                    agent: choice.agent,
                },
                "enable it or choose another session; nothing was handed off".to_string(),
            ));
        }
    }
    warn_recent_session_writes(context, opened);

    let sessions = snapshots::sessions_tree(
        context,
        opened,
        choice
            .as_ref()
            .map(|choice| (choice.agent, choice.id.clone())),
        tidepack_store::WriteOptions::default().lock_timeout,
    )?;
    let outcome = opened.engine.snap(
        &opened.checkout,
        SnapOptions {
            message: args.message.clone().unwrap_or_else(|| match &args.remote {
                Some(remote) => format!("handoff to {remote}"),
                None => "handoff".to_owned(),
            }),
            method: SnapMethod::Manual,
            sessions,
            allow_empty: false,
        },
        &output::StageLines(context.out.progress),
    )?;
    let mut side_ref_name: Option<String> = None;
    let head = match outcome {
        SnapOutcome::Created { id, side_ref, .. } => {
            if let Some(side) = &side_ref {
                side_ref_name = Some(side.name.to_string());
                context.out.warn(format!(
                    "this workspace was handed off already; saved as {}",
                    side.name.as_str()
                ));
            }
            id
        }
        SnapOutcome::NoChanges { head } => head,
        SnapOutcome::RefMoved { .. } => {
            return Err(Hinted::conflict(
                "the workspace kept changing while saving it for handoff; nothing was handed off",
                "another tidepack process is snapshotting this workspace; run `tidepack handoff` again",
            ));
        }
    };

    guard_snapshot(opened.engine.store(), head)?;
    if let Some(choice) = &choice {
        validate_captured_choice(context, opened, head, choice)?;
    }
    Ok(HandoffSnapshot {
        head,
        side_ref: side_ref_name,
        choice,
    })
}

/// The newest snapshot of `ref_name` this machine took over from a
/// handoff into its own store. Every handoff scans before it releases, so
/// the line up to there needs no second scan. A claim of a ref nobody had
/// released proves nothing: that work may have started here, unscanned.
fn last_received(
    context: &Context,
    repo_id: &RepoId,
    machine_id: &str,
    ref_name: &RefName,
) -> Result<Option<ObjectId>> {
    Ok(state::list_operations(&context.paths, repo_id, machine_id)?
        .into_iter()
        .filter(|record| {
            record.direction == Direction::Receive
                && record.remote_url.is_empty()
                && record.ref_name == ref_name.as_str()
                && matches!(
                    record.stage,
                    Stage::Claimed | Stage::Restored | Stage::Imported
                )
                && matches!(
                    record.expected,
                    ExpectRecord::At { fence, owner: None, .. } if fence > 0
                )
        })
        .max_by_key(|record| record.created_at_ms)
        .and_then(|record| record.snapshot.parse().ok()))
}

/// `tidepack handoff --here`: this machine's own store is the other
/// machine's remote, so the release is a local compare-and-swap (ADR
/// 0028). Nothing is sent; the other machine fetches with `resume`.
fn release_here(context: &Context, args: &HandoffArgs) -> Result<()> {
    let workspace = config::discover(&context.start_dir()?)?;
    guard_live(&workspace.root)?;
    let opened = context.open_workspace(workspace, false)?;
    let store = opened.engine.store();
    let machine = opened.engine.machine();
    let ref_name = match &args.ref_name {
        Some(text) => RefName::parse(text).map_err(|error| {
            Hinted::error(
                format!("'{text}' is not a ref name: {error}"),
                "use lower-case letters, digits, '.', '_', '-' and '/'",
            )
        })?,
        None => opened.checkout.ref_name.clone(),
    };
    if ref_name.is_side() {
        return Err(Hinted::conflict(
            "a side ref has no owner to release",
            "hand off the ref it belongs to",
        ));
    }
    // Read first: iterating the call itself would hold the index lock
    // that each lookup in the loop needs.
    let remotes = store.db().seen_remotes()?;
    for url in remotes {
        if tidepack_transport::index::seen_remote_ref(store, &url, &ref_name)?.is_some() {
            return Err(Hinted::conflict(
                format!("{ref_name} is synced with {url}, which decides who owns it; nothing was released"),
                "hand off to that remote instead: `tidepack handoff <remote>` (see `tidepack remote list`)",
            )
            .because("synced_elsewhere"));
        }
    }

    let HandoffSnapshot {
        head,
        side_ref,
        choice,
    } = snapshot_for_handoff(context, &opened, args)?;
    let current = store.db().read_ref(&ref_name, store.crypto())?;
    let not_ours = |owner: Option<&str>| {
        Hinted::conflict(
            match owner {
                Some(name) => format!("{ref_name} is owned by {name}; nothing was released"),
                None => {
                    format!("{ref_name} was handed off already, and this machine has newer work")
                }
            },
            match &side_ref {
                Some(side) => format!(
                    "this machine's work is kept as {side}; `tidepack resume` here takes {ref_name} back once its owner hands it off"
                ),
                None => format!(
                    "`tidepack resume` here takes {ref_name} back once its owner hands it off"
                ),
            },
        )
    };
    let Some(current) = current else {
        return Err(SyncError::NoLocalRef {
            name: ref_name.to_string(),
        }
        .into());
    };
    let released_before = current.owner.is_none() && current.fence > 0;
    match current.owner.as_deref() {
        Some(owner) if owner != machine.id => {
            let name = current.owner_name.as_deref().map(output::one_line);
            return Err(not_ours(Some(name.as_deref().unwrap_or("another machine")))
                .because("owned_elsewhere"));
        }
        None if side_ref.is_some() => return Err(not_ours(None).because("handed_off")),
        _ => {}
    }

    let moved = || {
        Hinted::conflict(
            format!("{ref_name} moved while it was being handed off; nothing was released"),
            "another tidepack process is snapshotting this workspace; run it again",
        )
        .because("ref_moved")
    };
    if current.snapshot != head {
        return Err(moved());
    }

    let fence = if released_before {
        // Already fetchable, and nothing newer is in it.
        current.fence
    } else {
        // The release lets the other machine fetch this line, so it is scanned
        // like a push, from the last snapshot that came from over there.
        let mut allow = opened.config.secrets.allow.clone();
        allow.extend(args.allow_secret.iter().cloned());
        let base = last_received(context, &store.repo_id(), &machine.id, &ref_name)?;
        let (_scan, scanned) =
            sync::scan_line(store, &ref_name, base, &allow, "handoff", &context.out)?;
        if scanned != Some(head) {
            return Err(moved());
        }
        let fence = current.fence + 1;
        // Expecting the version read above: a claim or a snapshot that
        // landed since then wins, and this release changes nothing.
        let outcome = store.begin_write()?.commit(CommitRequest {
            ref_update: Some(RefUpdate {
                name: ref_name.clone(),
                expect_version: Some(current.version),
                new_snapshot: head,
                ownership: Some(Ownership {
                    fence,
                    owner: None,
                    owner_name: None,
                    lease_ms: DEFAULT_LEASE_MS,
                }),
            }),
            ..CommitRequest::default()
        })?;
        if let CommitOutcome::RefConflict { .. } = outcome {
            return Err(moved());
        }
        fence
    };

    let pickup = pickup_args(store.repo_id(), &ref_name, None, choice.as_ref(), None);
    let out = &context.out;
    out.line(format!(
        "handed off '{}' here (snapshot {}); nothing was sent",
        workspace_display_name(&opened),
        output::short(&head)
    ));
    out.line("on the machine that sent it here over ssh, run:");
    out.line(format!("    {}", pickup.display));
    out.line("(any other machine also needs --from ssh://<this machine>)");
    out.json(&json!({
        "remote": null,
        "url": null,
        "ref": ref_name.as_str(),
        "snapshot": head.to_string(),
        "bytes_sent": 0,
        "released": true,
        "fence": fence,
        "side_ref": null,
        "resume_command": pickup.display,
        "repository": store.repo_id().to_string(),
        "resume_argv": pickup.argv,
        "needs_location": false,
    }));
    Ok(())
}

/// `tidepack handoff <remote>`: warn about a just-touched session file,
/// snapshot, scan, push with the release riding on the push's own
/// compare-and-swap, and print how to resume on the other side.
fn legacy_handoff(context: &Context, args: HandoffArgs) -> Result<()> {
    let workspace = config::discover(&context.start_dir()?)?;
    guard_live(&workspace.root)?;
    let runtime = sync::runtime()?;
    let _entered = runtime.enter();
    let sync_args = crate::cli::SyncArgs {
        remote: args.remote.clone(),
        ref_name: args.ref_name.clone(),
    };
    let session = sync::start(context, &sync_args)?;
    let opened = &session.opened;
    let HandoffSnapshot {
        head,
        side_ref: side_ref_name,
        choice,
    } = snapshot_for_handoff(context, opened, &args)?;

    let key = session.url.to_string();
    let mut allow = session.secrets_allow.clone();
    allow.extend(args.allow_secret.iter().cloned());
    let (_scan, scanned_head) = sync::scan_before_push(
        opened.engine.store(),
        &key,
        &session.ref_name,
        &allow,
        &context.out,
    )?;
    // A snapshot of this workspace can move its ref after the handoff
    // saved its own head. The layout and session checks above describe
    // `head`, so publishing any other head would bypass them. Stop before
    // anything leaves this machine; the newer local head is kept.
    if scanned_head != Some(head) {
        return Err(Hinted::conflict(
            "the workspace changed while it was being saved for handoff; the checked snapshot is not the one that would be published",
            "another tidepack process snapshotted this workspace, or it was handed off already; run `tidepack handoff` again",
        ));
    }

    let engine = &opened.engine;
    let target = SyncTarget {
        remote_name: &key,
        ref_name: &session.ref_name,
        machine_id: &engine.machine().id,
        machine_name: &engine.machine().name,
    };
    let report = runtime.block_on(async {
        let result = push(
            engine.store(),
            session.remote.clone(),
            &target,
            PushOptions {
                release: true,
                expected_head: scanned_head,
                ..PushOptions::default()
            },
        )
        .await;
        let _ = session.remote.close().await;
        result
    })?;

    let name = workspace_display_name(opened);
    let snapshot_id = report.snapshot.unwrap_or(head);
    emit_handoff_success(
        context,
        &HandoffSuccess {
            first_line: format!(
                "handed off '{name}' to {} (snapshot {}, {} sent)",
                session.remote_name,
                output::short(&snapshot_id),
                output::bytes(report.bytes_sent)
            ),
            remote_name: &session.remote_name,
            url: &session.url,
            url_key: &key,
            ref_name: &session.ref_name,
            repository: opened.engine.store().repo_id(),
            snapshot_id,
            bytes_sent: report.bytes_sent,
            released: report.released,
            fence: report.fence,
            side_ref: side_ref_name.clone(),
            choice: choice.as_ref(),
            expect_snapshot: None,
            extra: Vec::new(),
        },
    );
    Ok(())
}

struct HandoffSuccess<'a> {
    first_line: String,
    remote_name: &'a str,
    url: &'a RemoteUrl,
    url_key: &'a str,
    ref_name: &'a RefName,
    repository: RepoId,
    snapshot_id: ObjectId,
    bytes_sent: u64,
    released: bool,
    fence: u64,
    side_ref: Option<String>,
    choice: Option<&'a SessionChoice>,
    expect_snapshot: Option<ObjectId>,
    extra: Vec<(&'static str, Value)>,
}

fn emit_handoff_success(context: &Context, success: &HandoffSuccess<'_>) {
    let pickup = pickup_args(
        success.repository,
        success.ref_name,
        Some(success.url),
        success.choice,
        success.expect_snapshot,
    );
    let out = &context.out;
    out.line(success.first_line.clone());
    // An ssh:// remote without a custom store is the machine that resumes;
    // a folder, a bucket or SSH storage is only where the work waits.
    if pickup.needs_location {
        out.line(
            "on the other machine run (replace RECEIVER_URL with a URL it can reach the store at):",
        );
    } else if matches!(success.url, RemoteUrl::Ssh { .. }) {
        out.line(format!("on {} run:", success.remote_name));
    } else {
        out.line("on the other machine run:");
    }
    out.line(format!("    {}", pickup.display));
    match success.url {
        RemoteUrl::File { .. } => out.line(
            "(this assumes the other machine mounts the same path; if not, change only the --from URL)",
        ),
        RemoteUrl::S3 { .. } => {
            out.line("(the other machine needs its own credentials for this bucket)")
        }
        RemoteUrl::Ssh { .. } => {}
    }
    if let Some(side) = &success.side_ref {
        out.line(format!("this machine's own snapshot is kept as {side}"));
    }
    let mut object = json!({
        "remote": success.remote_name,
        "url": success.url_key,
        "ref": success.ref_name.as_str(),
        "snapshot": success.snapshot_id.to_string(),
        "bytes_sent": success.bytes_sent,
        "released": success.released,
        "fence": success.fence,
        "side_ref": success.side_ref,
        "resume_command": pickup.display,
        "repository": success.repository.to_string(),
        "resume_argv": pickup.argv,
        "needs_location": pickup.needs_location,
    })
    .as_object()
    .cloned()
    .unwrap_or_default();
    for (name, value) in &success.extra {
        object.insert((*name).to_string(), value.clone());
    }
    out.json(&Value::Object(object));
}

/// What a fresh receiver runs to pick this workspace up.
struct Pickup {
    argv: Option<Vec<String>>,
    needs_location: bool,
    display: String,
}

/// Build the receiver's argument vector from validated pieces. The
/// receiver's own default SSH store needs no `--from`; a shared file or
/// S3 location repeats the sender's URL; custom SSH storage has no
/// known receiver route, so the vector is `None` and the display line
/// is a template holding `RECEIVER_URL`, never an executable command.
/// `None` is a release in this machine's own store: the other machine
/// resumes over the remote it already has.
fn pickup_args(
    repo_id: RepoId,
    ref_name: &RefName,
    url: Option<&RemoteUrl>,
    choice: Option<&SessionChoice>,
    expect_snapshot: Option<ObjectId>,
) -> Pickup {
    let render = |words: &[String]| {
        std::iter::once("tidepack".to_string())
            .chain(words.iter().cloned())
            .map(|word| shell_word(&word))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut base = vec![
        "resume".to_string(),
        repo_id.to_string(),
        "--ref".to_string(),
        ref_name.as_str().to_owned(),
    ];
    if let Some(choice) = choice {
        base.push("--agent".to_string());
        base.push(choice.agent.as_str().to_string());
        // A leading-dash id must ride as --session=<id>: as a separate
        // word clap would read it as a flag, quoting notwithstanding.
        if choice.id.starts_with('-') {
            base.push(format!("--session={}", choice.id));
        } else {
            base.push("--session".to_string());
            base.push(choice.id.clone());
        }
    }
    if let Some(expect) = expect_snapshot {
        base.push("--expect-snapshot".to_string());
        base.push(expect.to_string());
    }
    match url {
        None | Some(RemoteUrl::Ssh { root: None, .. }) => {
            let display = render(&base);
            Pickup {
                argv: Some(base),
                needs_location: false,
                display,
            }
        }
        Some(RemoteUrl::Ssh { root: Some(_), .. }) => {
            let mut template = base;
            template.push("--from".to_string());
            template.push("RECEIVER_URL".to_string());
            let display = render(&template);
            Pickup {
                argv: None,
                needs_location: true,
                display,
            }
        }
        Some(url @ (RemoteUrl::File { .. } | RemoteUrl::S3 { .. })) => {
            let mut argv = base;
            argv.push("--from".to_string());
            argv.push(url.to_string());
            let display = render(&argv);
            Pickup {
                argv: Some(argv),
                needs_location: false,
                display,
            }
        }
    }
}

fn workspace_display_name(opened: &crate::context::Opened) -> String {
    opened.config.workspace.name.clone().unwrap_or_else(|| {
        opened
            .checkout
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    })
}

/// Warn when a captured session file changed moments ago: the agent may
/// still be writing it, and the snapshot holds only complete lines.
fn warn_recent_session_writes(context: &Context, opened: &crate::context::Opened) {
    let (settling, partial_tail) = super::ready::session_observations(context, opened);
    if settling {
        context.out.warn(
            "an agent session file changed in the last 10 seconds; the \
             agent may still be running, and the handoff snapshot \
             holds only complete lines so far",
        );
    }
    if partial_tail {
        context.out.warn(
            "an agent session file ends mid-line; its last turn may \
             not be on disk yet, and the snapshot holds only complete \
             lines so far",
        );
    }
}

/// Live session-evidence flags for the prepare report: whether any
/// enabled candidate file is settling, and whether any ends
/// mid-line. The captured snapshot holds complete lines only, so a
/// partial tail is uncertainty the guided workflow must surface.
fn session_evidence(context: &Context, opened: &crate::context::Opened) -> (bool, bool) {
    super::ready::session_observations(context, opened)
}

/// Captured-candidate session files of enabled agents modified after
/// `since`. Listing only: discovery never writes to the store.
pub(crate) fn session_files_newer_than(
    context: &Context,
    opened: &crate::context::Opened,
    since: std::time::SystemTime,
) -> usize {
    let mut newer = 0;
    for adapter in adapters(&context.paths) {
        let enabled = match adapter.agent() {
            AgentKind::Claude => opened.config.agents.claude,
            AgentKind::Codex => opened.config.agents.codex,
        };
        if !enabled {
            continue;
        }
        let Ok(groups) = adapter.discover(&opened.checkout.path) else {
            continue;
        };
        for group in &groups {
            for rel in &group.files {
                let path = group.root.join(OsStr::from_bytes(rel));
                let Ok(modified) = fs::metadata(&path).and_then(|m| m.modified()) else {
                    continue;
                };
                if modified > since {
                    newer += 1;
                }
            }
        }
    }
    newer
}

// ---------------------------------------------------------------------
// Resume

struct ResumeOutcome {
    name: String,
    folder: PathBuf,
    snapshot: ObjectId,
    commands: Vec<Vec<String>>,
    warnings: Vec<String>,
    json: Value,
    launch_argv: Option<Vec<String>>,
}

pub fn resume_command(context: &Context, args: ResumeArgs) -> Result<()> {
    let outcome = resume_inner(context, &args)?;
    let out = &context.out;
    // The folder's own name: the snapshot's may be another machine's
    // folder name.
    let name = outcome.folder.file_name().map_or_else(
        || outcome.name.clone(),
        |name| name.to_string_lossy().into_owned(),
    );
    out.line(format!(
        "resumed '{}' at {} (snapshot {})",
        name,
        outcome.folder.display(),
        output::short(&outcome.snapshot)
    ));
    for command in &outcome.commands {
        out.line(format!(
            "cd {} && {}",
            shell_word(&outcome.folder.to_string_lossy()),
            command
                .iter()
                .map(|word| shell_word(word))
                .collect::<Vec<_>>()
                .join(" ")
        ));
    }
    out.json(&outcome.json);
    for warning in &outcome.warnings {
        out.warn(warning.clone());
    }
    if args.launch
        && let Some(command) = &outcome.launch_argv
    {
        use std::os::unix::process::CommandExt;
        let mut proc = ProcCommand::new(&command[0]);
        proc.args(&command[1..]).current_dir(&outcome.folder);
        // Every store handle is closed by now (the inner work returned
        // only paths and words), so replacing this process cannot strand
        // a lock with the agent.
        let _error = proc.exec();
        let line = command
            .iter()
            .map(|word| shell_word(word))
            .collect::<Vec<_>>()
            .join(" ");
        return Err(Hinted::error(
            format!("could not launch `{line}`"),
            "the workspace was restored; run that command in the folder yourself",
        ));
    }
    Ok(())
}

fn shell_word(text: &str) -> String {
    if !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-".contains(c))
    {
        text.to_owned()
    } else {
        tidepack_transport::url::shell_quote(text)
    }
}

fn identity_path(context: &Context) -> PathBuf {
    context.paths.config_dir().join("identity.txt")
}

fn identity_guidance(
    context: &Context,
    repo_id: RepoId,
    error: impl std::fmt::Display,
) -> anyhow::Error {
    if context.global.unlock_file.is_some() {
        return Hinted::error(
            format!("the supplied unlock file cannot open repository {repo_id}: {error}"),
            "use the enrolled recovery key or passphrase for this repository",
        );
    }
    Hinted::error(
        format!(
            "this machine's identity ({}) cannot open the store for repository {repo_id}: {error}",
            identity_path(context).display()
        ),
        "copy the identity file from a machine that can open it, use `--unlock-file FILE` with the recovery \
         key, or run `tidepack key add --passphrase` on a machine that can open the store first",
    ).because("key_not_enrolled")
}

pub(crate) fn open_store_hinted(
    context: &Context,
    repo_id: RepoId,
    identities: &[Box<dyn age::Identity>],
) -> Result<Store> {
    Store::open(&context.paths, repo_id, identities)
        .map_err(|error| identity_guidance(context, repo_id, error))
}

struct FoundStore {
    repo_id: RepoId,
    name: String,
}

/// Every store under this machine's home that the identity can open,
/// plus the ids of those it cannot.
fn scan_local_stores(
    context: &Context,
    identities: &[Box<dyn age::Identity>],
) -> (Vec<FoundStore>, Vec<RepoId>) {
    let mut found = Vec::new();
    let mut unopenable = Vec::new();
    let Ok(entries) = fs::read_dir(context.paths.home()) else {
        return (found, unopenable);
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(repo_id) = name.parse::<RepoId>() else {
            continue;
        };
        match Store::open(&context.paths, repo_id, identities) {
            Ok(store) => found.push(FoundStore {
                repo_id,
                name: store.config().workspace_name.clone(),
            }),
            Err(_) => unopenable.push(repo_id),
        }
    }
    (found, unopenable)
}

fn list_choices(found: &[FoundStore], unopenable: &[RepoId]) -> String {
    let mut lines: Vec<String> = found
        .iter()
        .map(|store| format!("  {} ({})", store.name, store.repo_id))
        .collect();
    lines.extend(
        unopenable
            .iter()
            .map(|id| format!("  a store this key cannot open ({id})")),
    );
    if lines.is_empty() {
        "  (none)".to_owned()
    } else {
        lines.join("\n")
    }
}

fn find_local_store(
    context: &Context,
    identities: &[Box<dyn age::Identity>],
    query: Option<&str>,
) -> Result<FoundStore> {
    let (found, unopenable) = scan_local_stores(context, identities);
    let matches: Vec<&FoundStore> = found
        .iter()
        .filter(|store| match query {
            None => true,
            Some(q) => store.name == q || store.repo_id.to_string().starts_with(q),
        })
        .collect();
    if matches.len() == 1 && (query.is_some() || found.len() == 1) {
        return Ok(FoundStore {
            repo_id: matches[0].repo_id,
            name: matches[0].name.clone(),
        });
    }
    if matches.len() > 1 {
        let listing = list_choices(
            &matches
                .iter()
                .map(|m| FoundStore {
                    repo_id: m.repo_id,
                    name: m.name.clone(),
                })
                .collect::<Vec<_>>(),
            &[],
        );
        return Err(Hinted::error(
            format!(
                "several stores on this machine match{}:\n{listing}",
                query.map_or_else(String::new, |q| format!(" '{q}'"))
            ),
            "say which with `tidepack resume <workspace>` or the repository id",
        ));
    }
    // No match.
    if let Some(q) = query {
        if let Some(id) = unopenable.iter().find(|id| id.to_string().starts_with(q)) {
            return Err(identity_guidance(
                context,
                *id,
                "no key file here opens with this identity",
            ));
        }
        return Err(Hinted::error(
            format!(
                "no store on this machine matches '{q}':\n{}",
                list_choices(&found, &unopenable)
            ),
            "pull it first with `tidepack resume <name> --from <url>`, or check the name",
        )
        .because("no_store"));
    }
    if found.is_empty() && unopenable.len() == 1 {
        return Err(identity_guidance(
            context,
            unopenable[0],
            "no key file here opens with this identity",
        ));
    }
    Err(Hinted::error(
        format!("no store to resume:\n{}", list_choices(&found, &unopenable)),
        "pull one first with `tidepack resume <name> --from <url>`",
    )
    .because("no_store"))
}

pub(crate) fn connect_remote(
    url: &RemoteUrl,
    crypto: Option<Arc<RepoCrypto>>,
    remote_bin: Option<String>,
) -> Result<Arc<dyn Remote>> {
    let options = ConnectOptions {
        ssh_command: std::env::var("TIDEPACK_SSH_COMMAND")
            .ok()
            .filter(|value| !value.trim().is_empty()),
        remote_bin,
        local_bin: Some(std::env::current_exe().context("cannot find this tidepack binary")?),
        crypto,
    };
    Ok(connect(url, &options)?)
}

/// How `resume --from` learns which repository a remote holds: from the
/// bucket config object, from a folder listing, or from a repository id
/// given as the workspace argument (an ssh remote cannot be listed).
fn discover_repo_id(
    context: &Context,
    url: &RemoteUrl,
    query: Option<&str>,
    identities: &[Box<dyn age::Identity>],
    runtime: &tokio::runtime::Runtime,
) -> Result<RepoId> {
    match url {
        RemoteUrl::S3 { .. } => {
            let remote = S3Remote::from_url(url, None)?;
            let found = runtime
                .block_on(remote.repo_id_at_prefix())?
                .ok_or_else(|| {
                    Hinted::error(
                        "no Tidepack repository config in that bucket prefix",
                        "push a workspace there first, or check the bucket and prefix",
                    )
                })?;
            if let Some(q) = query
                && let Ok(wanted) = q.parse::<RepoId>()
                && wanted != found
            {
                return Err(Hinted::error(
                    format!("no repository {wanted} in that bucket prefix"),
                    "check the repository id, or push that workspace there first",
                ));
            }
            Ok(found)
        }
        RemoteUrl::File { root } => {
            let mut candidates: Vec<RepoId> = Vec::new();
            if let Ok(entries) = fs::read_dir(root) {
                for entry in entries.flatten() {
                    if entry.path().is_dir()
                        && let Some(name) = entry.file_name().to_str()
                        && let Ok(id) = name.parse::<RepoId>()
                    {
                        candidates.push(id);
                    }
                }
            }
            candidates.sort_by_key(|id| id.to_string());
            let several = |ids: &[RepoId]| {
                Hinted::error(
                    format!(
                        "several repositories under {}:\n{}",
                        root.display(),
                        ids.iter()
                            .map(|id| format!("  {id}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    ),
                    "give the full repository id: `tidepack resume <id> --from <url>`",
                )
            };
            if let Some(q) = query {
                // A full id from a pickup command must match exactly,
                // even when the remote holds exactly one repository.
                if let Ok(wanted) = q.parse::<RepoId>() {
                    return if candidates.contains(&wanted) {
                        Ok(wanted)
                    } else {
                        Err(Hinted::error(
                            format!("no repository {wanted} under {}", root.display()),
                            "push a workspace there first, or check the repository id",
                        ))
                    };
                }
                // A human name (where this machine can open the store)
                // or an unambiguous id prefix still selects a repository.
                // A query that matches nothing never falls back to a lone
                // candidate, and several matches never take the first.
                let mut matched: Vec<RepoId> = Vec::new();
                for id in &candidates {
                    let by_name = Store::open(&context.paths, *id, identities)
                        .is_ok_and(|store| store.config().workspace_name == q);
                    if (by_name || id.to_string().starts_with(q)) && !matched.contains(id) {
                        matched.push(*id);
                    }
                }
                return match matched.as_slice() {
                    [one] => Ok(*one),
                    [] => Err(if candidates.is_empty() {
                        Hinted::error(
                            format!("no repository under {}", root.display()),
                            "push a workspace there first, or check the path",
                        )
                    } else {
                        Hinted::error(
                            format!("no repository matching '{q}' under {}", root.display()),
                            "give the full repository id: `tidepack resume <id> --from <url>`, \
                             or check the name",
                        )
                    }),
                    many => Err(several(many)),
                };
            }
            match candidates.as_slice() {
                [one] => Ok(*one),
                [] => Err(Hinted::error(
                    format!("no repository under {}", root.display()),
                    "push a workspace there first, or check the path",
                )),
                many => Err(several(many)),
            }
        }
        RemoteUrl::Ssh { .. } => match query.and_then(|q| q.parse::<RepoId>().ok()) {
            Some(id) => Ok(id),
            None => Err(Hinted::error(
                "the repository id on an ssh remote cannot be listed from here",
                "run `tidepack resume <workspace>` on that machine, or give the \
                 repository id from `tidepack log` on a machine that has the store",
            )),
        },
    }
}

/// Open the local store for `repo_id`, creating it from the remote's
/// sealed config and key files first when this machine has none.
fn open_or_create_store(
    context: &Context,
    url: &RemoteUrl,
    repo_id: RepoId,
    identities: &[Box<dyn age::Identity>],
    runtime: &tokio::runtime::Runtime,
) -> Result<Store> {
    let dirs = StoreDirs::new(&context.paths, repo_id);
    let existed = dirs.root().is_dir();
    if existed {
        // A key file added on another machine since this store was made
        // reaches this machine from the remote before opening.
        if let Ok(remote) = connect_remote(url, None, None) {
            let fetched = runtime.block_on(async {
                let result: tidepack_transport::Result<Vec<tidepack_store::KeyFile>> = async {
                    let info = remote.hello(repo_id).await?;
                    if info.exists {
                        Ok(remote.key_files().await?)
                    } else {
                        Ok(Vec::new())
                    }
                }
                .await;
                let _ = remote.close().await;
                result
            });
            if let Ok(key_files) = fetched
                && let Some(storage) = StorageSide::open(dirs.clone(), repo_id)?
            {
                for key_file in key_files {
                    storage.put_key_file(&key_file)?;
                }
            }
        }
    }
    if !existed {
        let remote = connect_remote(url, None, None)?;
        let (sealed_config, key_files) = runtime.block_on(async {
            let fetched = async {
                let info = remote.hello(repo_id).await?;
                if !info.exists {
                    return Err(Hinted::error(
                        "that remote holds no copy of this repository",
                        "push it there first with `tidepack push`",
                    ));
                }
                let sealed = remote.sealed_config().await?;
                let keys = remote.key_files().await?;
                Ok::<_, anyhow::Error>((sealed, keys))
            }
            .await;
            let _ = remote.close().await;
            fetched
        })?;
        StorageSide::init(dirs, repo_id, &sealed_config, &key_files).map_err(|error| {
            Hinted::error(
                format!("cannot create the local store from the remote: {error}"),
                "check the store folder is writable",
            )
        })?;
    }
    open_store_hinted(context, repo_id, identities)
}

/// With no `--from`: a source remote is any remote this workspace's
/// config names (or this store has synced with) that currently holds the
/// ref. Of several, the one with the highest fence wins: every handoff
/// and claim raises the fence where it happens, so a plain backup push
/// never outranks the remote the last handoff went through. Ties keep
/// config order. `None` means this local store itself is the source of
/// truth.
fn discover_source_url(
    context: &Context,
    store: &Store,
    repo_id: RepoId,
    ref_name: &RefName,
    runtime: &tokio::runtime::Runtime,
) -> Option<(RemoteUrl, Option<String>)> {
    let mut candidates: Vec<(RemoteUrl, Option<String>)> = Vec::new();
    if let Ok(workspace) = config::discover(&context.start_dir().ok()?)
        && workspace.config.repo_id().ok() == Some(repo_id)
    {
        for section in workspace.config.remotes.values() {
            if let Ok(url) = RemoteUrl::parse(&section.url) {
                candidates.push((url, section.remote_bin.clone()));
            }
        }
    }
    if let Ok(seen) = store.db().seen_remotes() {
        for text in seen {
            if let Ok(url) = RemoteUrl::parse(&text)
                && !candidates
                    .iter()
                    .any(|(have, _)| have.to_string() == url.to_string())
            {
                candidates.push((url, None));
            }
        }
    }
    let hidden = HiddenRef(hidden_ref_name(&store.crypto().keys, ref_name));
    let mut best: Option<(u64, (RemoteUrl, Option<String>))> = None;
    for (url, remote_bin) in candidates {
        let Ok(remote) = connect_remote(&url, Some(store.crypto().clone()), remote_bin.clone())
        else {
            continue;
        };
        let fence = runtime.block_on(async {
            let found = async {
                let info = remote.hello(repo_id).await?;
                if !info.exists {
                    return Ok::<_, tidepack_transport::SyncError>(None);
                }
                Ok(remote.read_ref(&hidden).await?.map(|held| held.fence))
            }
            .await;
            let _ = remote.close().await;
            found.ok().flatten()
        });
        if let Some(fence) = fence
            && best.as_ref().is_none_or(|(top, _)| fence > *top)
        {
            best = Some((fence, (url, remote_bin)));
        }
    }
    best.map(|(_, source)| source)
}

/// Claim a ref whose truth lives in this store (the ssh-remote case):
/// the same fence bump and lease a remote claim would do.
fn claim_local(
    store: &Store,
    name: &RefName,
    machine: &Machine,
    force: bool,
    expect: Option<&tidepack_transport::RemoteExpect>,
) -> Result<ObjectId> {
    let state = store.db().read_ref(name, store.crypto())?.ok_or_else(|| {
        Hinted::error(
            format!("ref '{name}' is not in this store yet"),
            "pull it from a remote first, or take a snapshot here",
        )
    })?;
    if let Some(expect) = expect {
        let matches = match expect {
            tidepack_transport::RemoteExpect::Absent => false,
            tidepack_transport::RemoteExpect::At {
                version,
                fence,
                snapshot,
                owner,
            } => {
                state.version == *version
                    && state.fence == *fence
                    && state.snapshot == *snapshot
                    && state.owner.as_deref() == owner.as_deref()
            }
        };
        if !matches {
            return Err(Hinted::conflict(
                format!("ref '{name}' changed since it was selected; nothing was claimed"),
                "run `tidepack resume` again",
            )
            .because("ref_moved"));
        }
    }
    let expires = store
        .db()
        .ref_lease_expires_ms(name, store.crypto())?
        .unwrap_or_default();
    let live_other = state.owner.is_some()
        && state.owner.as_deref() != Some(machine.id.as_str())
        && expires.is_some_and(|at| at > tidepack_store::store::now_ms());
    if live_other && !force {
        return Err(Hinted::conflict(
            format!(
                "{} is owned by {}, whose lease has not run out",
                name.as_str(),
                state.owner_name.as_deref().unwrap_or("another machine")
            ),
            "`tidepack resume --force` takes it anyway, and that machine's later \
             pushes go to a side ref",
        )
        .because("owned_elsewhere"));
    }
    let ownership = Ownership {
        fence: state.fence + 1,
        owner: Some(machine.id.clone()),
        owner_name: Some(machine.name.clone()),
        lease_ms: DEFAULT_LEASE_MS,
    };
    // CAS against the reviewed version, not a later local read.
    let expect_version = match expect {
        Some(tidepack_transport::RemoteExpect::At { version, .. }) => *version,
        _ => state.version,
    };
    let outcome = store.begin_write()?.commit(CommitRequest {
        ref_update: Some(RefUpdate {
            name: name.clone(),
            expect_version: Some(expect_version),
            new_snapshot: state.snapshot,
            ownership: Some(ownership),
        }),
        ..CommitRequest::default()
    })?;
    match outcome {
        CommitOutcome::Committed { .. } => Ok(state.snapshot),
        CommitOutcome::RefConflict { .. } => Err(Hinted::conflict(
            format!("ref '{name}' moved since it was selected; nothing was claimed"),
            "run `tidepack resume` again",
        )
        .because("ref_moved")),
    }
}

/// Whether a folder can take a resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FolderState {
    /// Missing (and creatable) or empty.
    Free,
    /// Holds files.
    Busy,
    /// Missing, and this user cannot create it, as with a path under
    /// another user's home.
    Unwritable,
}

/// Where a resume restores into: `--to`, else this repo's existing
/// checkout, else the snapshot's recorded folder when it is free. When
/// that folder cannot be created on this machine, a folder of the same
/// name in the current folder, as `git clone` would.
fn choose_folder(
    to: Option<PathBuf>,
    checkout: Option<PathBuf>,
    snapshot_ws: &Path,
    here: &Path,
    state: &dyn Fn(&Path) -> FolderState,
) -> Result<PathBuf> {
    if let Some(to) = to {
        return Ok(to);
    }
    if let Some(checkout) = checkout {
        return Ok(checkout);
    }
    match state(snapshot_ws) {
        FolderState::Free => Ok(snapshot_ws.to_path_buf()),
        FolderState::Busy => Err(Hinted::error(
            format!(
                "no folder to resume into: {} exists and is not empty",
                snapshot_ws.display()
            ),
            "choose one with --to <dir>",
        )),
        FolderState::Unwritable => {
            let nearby = snapshot_ws.file_name().map(|name| here.join(name));
            match nearby {
                Some(nearby) if state(&nearby) == FolderState::Free => Ok(nearby),
                _ => Err(Hinted::error(
                    format!(
                        "no folder to resume into: {} can't be created on this machine",
                        snapshot_ws.display()
                    ),
                    "choose one with --to <dir>",
                )),
            }
        }
    }
}

fn folder_state(path: &Path) -> FolderState {
    match fs::read_dir(path) {
        Ok(mut entries) => {
            if entries.next().is_none() {
                FolderState::Free
            } else {
                FolderState::Busy
            }
        }
        Err(_) if path.exists() => FolderState::Busy,
        Err(_) => {
            // The nearest folder that exists decides whether we can
            // create the rest.
            let writable = path
                .ancestors()
                .skip(1)
                .find(|ancestor| ancestor.is_dir())
                .is_some_and(|ancestor| {
                    rustix::fs::access(ancestor, rustix::fs::Access::WRITE_OK).is_ok()
                });
            if writable {
                FolderState::Free
            } else {
                FolderState::Unwritable
            }
        }
    }
}

/// An unfinished receive record this resume continues instead of
/// starting over: its authority state decides whether the claim is
/// still owed, and its bound baseline guards the destination.
struct DiscoveredReceive {
    record: OperationFile,
    bound: DestinationBaseline,
    saved_ref: Option<RefName>,
    folder_assumed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaimStanding {
    /// The exact claimed successor is on the authority.
    Claimed,
    /// The authority still shows the reviewed tuple: claim is owed.
    NotYet,
    /// Anything else: ownership or route drifted since the record.
    Drifted,
}

fn claim_standing(
    record: &OperationFile,
    machine_id: &str,
    version: u64,
    fence: u64,
    snapshot: ObjectId,
    owner: Option<&str>,
) -> ClaimStanding {
    match record.expected.standing(
        &record.snapshot,
        Some(Some(machine_id)),
        version,
        fence,
        &snapshot.to_string(),
        owner,
    ) {
        state::ExpectStanding::Successor => ClaimStanding::Claimed,
        state::ExpectStanding::Expected => ClaimStanding::NotYet,
        state::ExpectStanding::Other => ClaimStanding::Drifted,
    }
}

/// The record stays open: what is wrong may still be put right.
fn drift_refusal(record: &OperationFile, what: &str) -> anyhow::Error {
    Hinted::conflict(
        format!(
            "an earlier resume ({}) cannot continue safely: {what}",
            record.id
        ),
        format!(
            "inspect it with `tidepack operation show {}`, or resume into another folder with --to; nothing new was claimed",
            record.id
        ),
    )
}

/// Close a receive record that can no longer be continued, so the next
/// resume of the same folder starts over instead of meeting it again.
fn close_receive(
    context: &Context,
    repo_id: &RepoId,
    machine_id: &str,
    op_id: &str,
    reason: &str,
) -> Result<()> {
    let _lock = state::operation_lock(&context.paths, repo_id)?;
    let Some(mut record) = state::read_operation(&context.paths, repo_id, machine_id, op_id)?
    else {
        return Ok(());
    };
    if matches!(record.stage, Stage::Imported | Stage::Aborted) {
        return Ok(());
    }
    record.stage = Stage::Aborted;
    record.reason = Some(reason.to_string());
    state::write_operation_durable(&context.paths, repo_id, op_id, &record)
}

/// The ref moved on since `record` was written: close it and refuse
/// this once, so nothing is claimed on the strength of an old plan.
fn close_moved_receive(
    context: &Context,
    repo_id: &RepoId,
    machine_id: &str,
    record: &OperationFile,
) -> Result<anyhow::Error> {
    close_receive(context, repo_id, machine_id, &record.id, "remote_moved")?;
    Ok(Hinted::conflict(
        format!(
            "an earlier resume ({}) was closed: ref '{}' has moved since it started; nothing new was claimed",
            record.id, record.ref_name
        ),
        "run `tidepack resume` again to start over from the current snapshot",
    ))
}

/// Find the one unfinished receive record this resume continues, if
/// any. Matches on machine (envelope), repository, ref, destination
/// folder, authority endpoint (or local receipt), and — for local
/// receipts — the exact snapshot. A folder-matching record whose
/// authority or snapshot drifted refuses with its evidence instead
/// of falling through to a second save, pull or claim.
fn discover_unfinished_receive(
    context: &Context,
    repo_id: &RepoId,
    machine_id: &str,
    ref_name: &RefName,
    source_url: Option<&RemoteUrl>,
    local_snapshot: Option<ObjectId>,
    folder_candidates: &[PathBuf],
) -> Result<Option<DiscoveredReceive>> {
    let folder_bytes: Vec<Vec<u8>> = folder_candidates
        .iter()
        .map(|path| path.as_os_str().as_encoded_bytes().to_vec())
        .collect();
    let folder_assumed = folder_bytes.is_empty();
    let mut matches: Vec<OperationFile> = Vec::new();
    let mut conflicts: Vec<OperationFile> = Vec::new();
    for record in state::list_operations(&context.paths, repo_id, machine_id)? {
        if record.direction != Direction::Receive
            || !matches!(
                record.stage,
                Stage::Claiming | Stage::Claimed | Stage::Restored
            )
            || record.ref_name != ref_name.as_str()
        {
            continue;
        }
        let folder_match = folder_assumed
            || folder_bytes
                .iter()
                .any(|bytes| bytes.as_slice() == record.checkout.to_bytes().as_slice());
        if !folder_match {
            continue;
        }
        let authority_matches = if record.remote_url.is_empty() {
            source_url.is_none()
        } else {
            source_url.is_some_and(|url| {
                tidepack_transport::canonical_remote(&url.to_string())
                    == tidepack_transport::canonical_remote(&record.remote_url)
            })
        };
        let snapshot_matches = match source_url {
            None => local_snapshot.is_some_and(|id| id.to_string() == record.snapshot),
            Some(_) => true,
        };
        if authority_matches && snapshot_matches {
            matches.push(record);
        } else {
            conflicts.push(record);
        }
    }
    if matches.is_empty() {
        let Some(record) = conflicts.into_iter().next() else {
            return Ok(None);
        };
        if record.remote_url.is_empty() && source_url.is_none() {
            return Err(close_moved_receive(context, repo_id, machine_id, &record)?);
        }
        let route = if record.remote_url.is_empty() {
            "it claimed from this machine's own store, not a remote".to_string()
        } else {
            format!(
                "it claims from {0}; continue it with `--from {0}`",
                shell_word(&record.remote_url)
            )
        };
        return Err(drift_refusal(&record, &route));
    }
    if matches.len() > 1 {
        let ids: Vec<&str> = matches.iter().map(|record| record.id.as_str()).collect();
        return Err(Hinted::conflict(
            format!(
                "several unfinished resumes match this destination: {}",
                ids.join(", ")
            ),
            "choose one by naming its folder with --to, or resume into a new folder",
        ));
    }
    let Some(record) = matches.pop() else {
        return Ok(None);
    };
    let Some(baseline) = &record.baseline else {
        return Err(drift_refusal(
            &record,
            "its record carries no destination baseline to verify against",
        ));
    };
    let folder = PathBuf::from(OsStr::from_bytes(&record.checkout.to_bytes()));
    let Some(bound) = DestinationBaseline::from_record(&folder, baseline) else {
        return Err(drift_refusal(
            &record,
            "its destination baseline no longer parses",
        ));
    };
    Ok(Some(DiscoveredReceive {
        saved_ref: record
            .saved_ref
            .as_deref()
            .and_then(|text| RefName::parse(text).ok()),
        record,
        bound,
        folder_assumed,
    }))
}

fn resume_inner(context: &Context, args: &ResumeArgs) -> Result<ResumeOutcome> {
    let mut op_id: Option<String> = None;
    let result = resume_inner_go(context, args, &mut op_id);
    match result {
        Err(error) => match op_id {
            Some(op_id) => Err(crate::exit::with_appended_hint(
                error,
                &format!(
                    "operation {op_id}: inspect it with `tidepack operation show {op_id} --refresh`"
                ),
            )),
            None => Err(error),
        },
        other => other,
    }
}

/// Which adapters may launch on this destination. A registered
/// checkout's own trusted config decides; a fresh target uses the
/// defaults. Incoming snapshot config never authorizes a launch.
fn destination_agent_flags(folder: &Path, rows: &[CheckoutRow]) -> (bool, bool) {
    let registered = rows
        .iter()
        .any(|row| row.path == folder.as_os_str().as_encoded_bytes());
    if !registered {
        return (true, true);
    }
    match config::load(&folder.join(config::CONFIG_FILE)) {
        Ok(config) => (config.agents.claude, config.agents.codex),
        Err(_) => (true, true),
    }
}

fn resume_inner_go(
    context: &Context,
    args: &ResumeArgs,
    op_id_out: &mut Option<String>,
) -> Result<ResumeOutcome> {
    let runtime = sync::runtime()?;
    let _entered = runtime.enter();
    let ref_name = match &args.ref_name {
        Some(text) => RefName::parse(text).map_err(|error| {
            Hinted::error(
                format!("'{text}' is not a ref name: {error}"),
                "use lower-case letters, digits, '.', '_', '-' and '/'",
            )
        })?,
        None => RefName::parse("main")?,
    };
    let expect_snapshot_id: Option<ObjectId> = args
        .expect_snapshot
        .as_deref()
        .map(|text| text.parse())
        .transpose()
        .map_err(|_| {
            Hinted::usage(
                "--expect-snapshot needs a full snapshot id",
                "copy the 64-digit id from the pickup command",
            )
        })?;
    let identities = context.unlock_identities()?;
    let source: Option<(RemoteUrl, Option<String>)>;
    let store: Store;
    let repo_id: RepoId;
    if let Some(from) = &args.from {
        let url = RemoteUrl::parse(from).map_err(|error| {
            Hinted::error(
                error.to_string(),
                "write ssh://[user@]host[:port][/path], file:///abs/path or s3://bucket/prefix",
            )
        })?;
        repo_id = discover_repo_id(
            context,
            &url,
            args.workspace.as_deref(),
            &identities,
            &runtime,
        )?;
        store = open_or_create_store(context, &url, repo_id, &identities, &runtime)?;
        source = Some((url, None));
    } else {
        let found = find_local_store(context, &identities, args.workspace.as_deref())?;
        repo_id = found.repo_id;
        store = open_store_hinted(context, repo_id, &identities)?;
        source = discover_source_url(context, &store, repo_id, &ref_name, &runtime);
    }
    let machine_file = config::machine(context.paths.config_dir())?;
    let machine = Machine {
        id: machine_file.id,
        name: machine_file.name,
    };
    let store = Arc::new(store);
    let engine = Engine::new(store.clone(), machine.clone());
    let _resuming = state::resume_lock(&context.paths, &repo_id)?;

    let checkout_rows = store.db().list_checkouts()?;
    let existing_checkout = checkout_rows
        .iter()
        .find(|row| row.ref_name == ref_name)
        .or_else(|| checkout_rows.first())
        .map(|row| PathBuf::from(OsStr::from_bytes(&row.path)));
    let to_abs = args
        .to
        .as_ref()
        .map(|to| context.target_folder(to))
        .transpose()?;
    let here = context.start_dir()?;
    // The local authority's tuple, read once. A remote pull below replaces
    // it with the authority's own tuple from the same authenticated read
    // that selected the snapshot; neither is ever refreshed from a later
    // read.
    let local_state = store.db().read_ref(&ref_name, store.crypto())?;
    let mut selected = local_state.as_ref().map(|r| r.snapshot);
    let mut pulled_expect =
        local_state
            .as_ref()
            .map(|state| tidepack_transport::RemoteExpect::At {
                version: state.version,
                fence: state.fence,
                snapshot: state.snapshot,
                owner: state.owner.clone(),
            });
    // An unfinished receive for this destination continues here,
    // before any second save, pull or claim: its baseline and saved
    // ref carry over, and its authority state decides the claim.
    let mut folder_candidates: Vec<PathBuf> = Vec::new();
    if let Some(folder) = to_abs.as_ref().or(existing_checkout.as_ref()) {
        folder_candidates.push(folder.clone());
    } else if source.is_none()
        && let Some(state) = &local_state
    {
        let local_snapshot = store.get_snapshot(&state.snapshot)?;
        folder_candidates.push(PathBuf::from(OsStr::from_bytes(
            &local_snapshot.workspace_path,
        )));
    }
    let discovered = discover_unfinished_receive(
        context,
        &repo_id,
        &machine.id,
        &ref_name,
        source.as_ref().map(|(url, _)| url),
        local_state.as_ref().map(|state| state.snapshot),
        &folder_candidates,
    )?;

    let specified = to_abs.as_ref().or(existing_checkout.as_ref());
    let mut saved_ref = None;
    let mut destination: Option<DestinationBaseline> = None;
    if let Some(discovered) = &discovered {
        saved_ref = discovered.saved_ref.clone();
        destination = Some(discovered.bound.clone());
    } else if let Some(folder) = specified {
        let row = checkout_rows
            .iter()
            .find(|row| row.path == folder.as_os_str().as_encoded_bytes());
        validate_target_folder(folder, row.is_some())?;
        if let Some(row) = row
            && folder.is_dir()
        {
            // Preserve the dirty checkout and bind what it matched
            // before any pull: the baseline every later check uses.
            let saved = save_resume_checkout(context, &engine, folder, &row.ref_name)?;
            saved_ref = saved.saved_ref;
            if let Some(name) = &saved_ref {
                context
                    .out
                    .warn(format!(
                        "this folder's unsaved changes were kept as {name}; compare with `tidepack diff {name}`"
                    ));
            }
            destination = Some(DestinationBaseline {
                folder: folder.clone(),
                row: Some(row.clone()),
                root: Some(saved.baseline),
                root_identity: root_identity(folder),
            });
        } else {
            destination = Some(bind_new_target(folder, row.cloned()));
        }
    }

    if let Some((url, remote_bin)) = &source {
        let remote = connect_remote(url, Some(store.crypto().clone()), remote_bin.clone())?;
        let key = url.to_string();
        let target = SyncTarget {
            remote_name: &key,
            ref_name: &ref_name,
            machine_id: &machine.id,
            machine_name: &machine.name,
        };
        let pulled = runtime.block_on(async {
            let result = pull(&store, remote.as_ref(), &target).await;
            let _ = remote.close().await;
            result
        })?;
        selected = Some(pulled.snapshot);
        pulled_expect = Some(tidepack_transport::RemoteExpect::At {
            version: pulled.state.version,
            fence: pulled.state.fence,
            snapshot: pulled.state.snapshot,
            owner: pulled.state.owner.clone(),
        });
    }

    // The selected snapshot must be the one this store now holds. A
    // local head ahead of the remote (an up-to-date pull) has already
    // kept its own line, so claiming would target a snapshot this store
    // does not have as its ref: stop before ownership moves.
    if let Some(snapshot_id) = selected
        && store
            .db()
            .read_ref(&ref_name, store.crypto())?
            .map(|state| state.snapshot)
            != Some(snapshot_id)
    {
        return Err(Hinted::conflict(
            format!(
                "local ref '{ref_name}' is not at the selected snapshot {}; nothing was claimed",
                output::short(&snapshot_id)
            ),
            "push the local head, or remove the extra local snapshot, then resume again",
        ));
    }

    // Refuse a snapshot that cannot stand alone before either claim
    // path: no ownership is taken and nothing is restored. A store
    // downloaded above may remain.
    if let Some(snapshot_id) = selected {
        guard_snapshot(&store, snapshot_id)?;
    }

    if let Some(want) = expect_snapshot_id
        && selected != Some(want)
    {
        return Err(Hinted::conflict(
            format!(
                "this snapshot ({}) is not the reviewed snapshot ({})",
                selected.map_or_else(|| "none".to_string(), |id| output::short(&id)),
                output::short(&want)
            ),
            "ask the sender for fresh pickup instructions; nothing was claimed",
        ));
    }

    // Decide the launch and classify session destinations before
    // either claim branch: an invalid choice, an ambiguous --launch,
    // or a known import conflict leaves ownership untouched.
    let choice = session_choice(&args.agent, &args.session)?;
    let mut session_plan = LaunchPlan::default();
    let mut session_commands: Vec<Vec<String>> = Vec::new();
    let mut captured_files: Vec<CapturedFile> = Vec::new();
    let session_manifest: Option<Manifest>;
    let mut session_warnings: Vec<String> = Vec::new();
    let mut resume_folder: Option<PathBuf> = None;
    if let Some(snapshot_id) = selected {
        let incoming = store.get_snapshot(&snapshot_id)?;
        let snapshot_ws = PathBuf::from(OsStr::from_bytes(&incoming.workspace_path));
        let folder = choose_folder(
            to_abs.clone(),
            existing_checkout.clone(),
            &snapshot_ws,
            &here,
            &folder_state,
        )?;
        resume_folder = Some(folder.clone());
        if let Some(discovered) = &discovered
            && discovered.folder_assumed
            && (folder.as_os_str().as_encoded_bytes()
                != discovered.record.checkout.to_bytes().as_slice()
                || snapshot_id.to_string() != discovered.record.snapshot)
        {
            return Err(drift_refusal(
                &discovered.record,
                &format!(
                    "it started in {}; continue it with --to and that folder",
                    discovered.record.checkout.path
                ),
            ));
        }
        if destination
            .as_ref()
            .is_none_or(|bound| bound.folder != folder)
        {
            let row = checkout_rows
                .iter()
                .find(|row| row.path == folder.as_os_str().as_encoded_bytes())
                .cloned();
            destination = Some(bind_new_target(&folder, row));
        }
        if !args.no_sessions {
            if let Some(root) = incoming.sessions {
                captured_files = read_captured_files(&engine, &store, root)?;
            }
            session_manifest = captured_manifest(&captured_files);
            let owned = adapters(&context.paths);
            let adapter_refs: Vec<&dyn SessionAdapter> =
                owned.iter().map(|adapter| adapter.as_ref()).collect();
            // Launch candidates come only from adapters this
            // destination enables (D3); imports below still use every
            // adapter, per the documented import policy.
            let (dest_claude, dest_codex) = destination_agent_flags(&folder, &checkout_rows);
            let launch_refs: Vec<&dyn SessionAdapter> = owned
                .iter()
                .filter(|adapter| match adapter.agent() {
                    AgentKind::Claude => dest_claude,
                    AgentKind::Codex => dest_codex,
                })
                .map(|adapter| adapter.as_ref())
                .collect();
            if let Some(manifest) = &session_manifest {
                let hint = format!(
                    "list what it has with `tidepack show {}`; nothing was claimed",
                    output::short(&snapshot_id)
                );
                session_plan =
                    launch_plan(manifest, choice.as_ref(), &launch_refs, &captured_files)
                        .map_err(|error| selection_error(error, hint))?;
                if args.launch
                    && choice.is_none()
                    && session_plan.argv.is_none()
                    && session_plan.candidates > 1
                {
                    return Err(ambiguous_launch_error(&session_plan));
                }
                if choice.is_none() && session_plan.candidates > 1 {
                    session_warnings.push(ambiguous_warning(&session_plan));
                }
                // Displayed suggestions derive from the same validated
                // choice as launch_argv (E03): an explicit choice is
                // the only command; otherwise each validated adapter
                // preference, never the manifest's raw last id.
                if choice.is_some() {
                    if let Some(argv) = &session_plan.argv {
                        session_commands.push(argv.clone());
                    }
                } else {
                    for (kind, id) in tidepack_agents::launchable_sessions(
                        manifest,
                        &captured_files,
                        &launch_refs,
                    ) {
                        if let Some(adapter) =
                            launch_refs.iter().find(|adapter| adapter.agent() == kind)
                        {
                            session_commands.push(adapter.resume_command(&id));
                        }
                    }
                }
            } else if let Some(choice) = &choice {
                return Err(selection_error(
                    SelectError::NotInSnapshot {
                        agent: choice.agent,
                        id: choice.id.clone(),
                    },
                    format!(
                        "list what it has with `tidepack show {}`; nothing was claimed",
                        output::short(&snapshot_id)
                    ),
                ));
            }
            if args.launch && session_plan.argv.is_none() {
                return Err(Hinted::error(
                    "no launchable session in this snapshot; nothing was claimed",
                    "omit --launch to restore files only, or choose a session with --agent/--session",
                ));
            }
            if args.launch {
                let launch_kind = choice
                    .as_ref()
                    .map(|choice| choice.agent)
                    .or_else(|| session_plan.pairs.first().map(|pair| pair.0));
                if let Some(kind) = launch_kind
                    && let Some(adapter) = owned.iter().find(|adapter| adapter.agent() == kind)
                    && !adapter.program_present()
                {
                    return Err(Hinted::error(
                        format!(
                            "the {kind} agent is not installed on this machine; nothing was claimed"
                        ),
                        "install it there, or omit --launch to restore files only",
                    ));
                }
            }
            // Classify every adapter's destinations from the captured
            // files, not the manifest: a missing or malformed manifest
            // must not skip the check. Unsupported targets refuse even
            // under --force.
            let preflight = preflight_targets(&adapter_refs, &captured_files, &incoming, &folder)?;
            refuse_preflight(&preflight, args.force, false)?;
        }
    } else if let Some(choice) = &choice {
        return Err(selection_error(
            SelectError::NotInSnapshot {
                agent: choice.agent,
                id: choice.id.clone(),
            },
            "push a snapshot to resume first; nothing was claimed".to_string(),
        ));
    }

    // Work out the restore before claiming: losses of excluded files
    // refuse here, and a brand-new target's folder is created empty so
    // its identity can be bound.
    let mut bound = destination.clone();
    if selected.is_some()
        && let Some(bound) = &mut bound
        && bound.root.is_none()
        && bound.root_identity.is_none()
    {
        fs::create_dir_all(&bound.folder)?;
        bound.root_identity = root_identity(&bound.folder);
    }
    if let (Some(snapshot_id), Some(bound)) = (selected, &bound) {
        let incoming = store.get_snapshot(&snapshot_id)?;
        let checkout = resume_checkout(&bound.folder, &ref_name);
        let plan = plan_restore(&engine, &checkout, incoming.root)?;
        let losses = plan.out_of_scope_losses();
        if !losses.is_empty() {
            return Err(Hinted::error(
                format!(
                    "existing excluded files would be deleted by this resume: {}",
                    losses
                        .iter()
                        .map(|path| String::from_utf8_lossy(path).into_owned())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                "move those files away, then resume again; nothing was claimed or overwritten",
            ));
        }
    }

    // The tuple selected above is the authority's own tuple: the remote
    // record the pull opened for a remote source, or the local record
    // read once for a direct local receipt. A selected snapshot without
    // that tuple cannot be claimed safely.
    if selected.is_some() && pulled_expect.is_none() {
        return Err(Hinted::conflict(
            format!("ref '{ref_name}' has no authenticated tuple to claim; nothing was claimed"),
            "run `tidepack resume` again",
        ));
    }

    // Receive-side record: durable Claiming intent before the claim.
    // A discovered unfinished resume reuses its record and baseline.
    let mut receive_record: Option<String> = None;
    if let Some(discovered) = &discovered {
        receive_record = Some(discovered.record.id.clone());
    } else if let (Some(snapshot_id), Some(folder), Some(expect)) =
        (selected, &resume_folder, &pulled_expect)
    {
        let op_id = state::new_operation_id()?;
        let (remote_name, remote_url) = match &source {
            Some((url, _)) => (url.display_host(), url.to_string()),
            None => (String::new(), String::new()),
        };
        let now = tidepack_store::store::now_ms();
        let record = OperationFile {
            v: 2,
            kind: "operation".to_string(),
            repo_id: repo_id.to_string(),
            machine_id: machine.id.clone(),
            id: op_id.clone(),
            direction: Direction::Receive,
            created_at_ms: now,
            expires_at_ms: now,
            stage: Stage::Claiming,
            ref_name: ref_name.as_str().to_string(),
            snapshot: snapshot_id.to_string(),
            checkout: CheckoutPath::from_bytes(folder.as_os_str().as_encoded_bytes()),
            session: choice.as_ref().map(|choice| SessionRecord {
                agent: choice.agent.as_str().to_string(),
                id: choice.id.clone(),
            }),
            remote_name,
            remote_url,
            key_ids: Vec::new(),
            pairing_fingerprint: None,
            policy_digest: None,
            baseline: bound.as_ref().map(|bound| bound.to_record()),
            expected: ExpectRecord::from_transport(expect),
            achieved: None,
            saved_ref: saved_ref.as_ref().map(|saved| saved.as_str().to_string()),
            reason: None,
        };
        state::write_operation_durable(&context.paths, &repo_id, &op_id, &record)?;
        receive_record = Some(op_id.clone());
    }
    *op_id_out = receive_record.clone();
    let save_receive =
        |stage: Stage, achieved: Option<Achieved>, reason: Option<&str>| -> Result<()> {
            if let Some(op_id) = &receive_record {
                let _lock = state::operation_lock(&context.paths, &repo_id)?;
                let mut current =
                    state::read_operation(&context.paths, &repo_id, &machine.id, op_id)?
                        .ok_or_else(|| anyhow::anyhow!("receive record vanished"))?;
                current.stage = stage;
                if achieved.is_some() {
                    current.achieved = achieved;
                }
                if reason.is_some() {
                    current.reason = reason.map(str::to_owned);
                }
                state::write_operation_durable(&context.paths, &repo_id, op_id, &current)?;
            }
            Ok(())
        };

    // Once the record cannot be continued it is closed, so the next
    // resume starts over instead of meeting the same refusal forever.
    let close = |reason: &str| -> Result<()> {
        match &receive_record {
            Some(op_id) => close_receive(context, &repo_id, &machine.id, op_id, reason),
            None => Ok(()),
        }
    };
    // A bound checkout can be saved again by a fresh resume; a new or
    // empty target cannot, so its record stays open until the late files
    // are moved away.
    let saves_again = bound.as_ref().is_some_and(|bound| bound.root.is_some());

    // A discovered resume whose claim already landed on the authority
    // skips the CAS entirely (no second ownership transition). Decided
    // before the folder is checked: what the folder is checked against
    // depends on whether the claim landed.
    let already_claimed = if let Some(discovered) = &discovered {
        let standing = match &pulled_expect {
            Some(RemoteExpect::At {
                version,
                fence,
                snapshot,
                owner,
            }) => claim_standing(
                &discovered.record,
                &machine.id,
                *version,
                *fence,
                *snapshot,
                owner.as_deref(),
            ),
            _ => ClaimStanding::Drifted,
        };
        match standing {
            ClaimStanding::Claimed => true,
            ClaimStanding::NotYet if discovered.record.stage == Stage::Claiming => false,
            ClaimStanding::NotYet => {
                return Err(drift_refusal(
                    &discovered.record,
                    "it recorded a claim the authority does not show",
                ));
            }
            ClaimStanding::Drifted => {
                *op_id_out = None;
                return Err(close_moved_receive(
                    context,
                    &repo_id,
                    &machine.id,
                    &discovered.record,
                )?);
            }
        }
    } else {
        false
    };
    let restored_before = discovered
        .as_ref()
        .is_some_and(|found| found.record.stage == Stage::Restored);

    // The folder must still match the baseline bound before the pull. A
    // claimed resume may already hold a partial restore, which the
    // guarded apply re-verifies entry by entry, and a restored one is
    // compared with the snapshot it restored.
    if restored_before {
        if let (Some(bound), Some(snapshot_id)) = (&bound, selected) {
            let checkout = resume_checkout(&bound.folder, &ref_name);
            match verify_baseline(&engine, &checkout, Some(snapshot_id), bound.root_identity) {
                Ok(()) => {}
                Err(RestoreError::DestinationChanged { paths }) => {
                    close("inputs_changed")?;
                    return Err(Hinted::conflict(
                        format!(
                            "the folder was edited after an earlier resume restored it, and its sessions were not imported: {}",
                            shown_paths(&paths)
                        ),
                        "stop the editor and run `tidepack resume` again; it saves the edits on a side ref first",
                    ));
                }
                Err(other) => return Err(anyhow::Error::new(other)),
            }
        }
    } else if !already_claimed
        && let Some(bound) = &bound
        && let Err(error) = verify_destination(&engine, &store, &ref_name, bound, &saved_ref, false)
    {
        if saves_again && crate::exit::exit_code(&error) == 3 {
            close("inputs_changed")?;
        }
        return Err(error);
    }

    if already_claimed {
        // Journaled as Claimed by the post-claim block below.
    } else if let Some((url, remote_bin)) = &source {
        let remote = connect_remote(url, Some(store.crypto().clone()), remote_bin.clone())?;
        let key = url.to_string();
        let target = SyncTarget {
            remote_name: &key,
            ref_name: &ref_name,
            machine_id: &machine.id,
            machine_name: &machine.name,
        };
        let claimed = match runtime.block_on(async {
            let result = change_owner(
                &store,
                remote.as_ref(),
                &target,
                tidepack_store::OwnerChange::Claim {
                    lease_ms: DEFAULT_LEASE_MS,
                },
                args.force,
                pulled_expect.as_ref(),
            )
            .await;
            let _ = remote.close().await;
            result
        }) {
            Ok(claimed) => claimed,
            Err(SyncError::Published { version, fence, .. }) => {
                // The claim landed; only local recording failed.
                // Journal the claim, then stop safely for repair.
                save_receive(Stage::Claimed, Some(Achieved { version, fence }), None)?;
                tidepack_store::failpoint("resume.after_claim_before_restore");
                return Err(Hinted::error(
                    "the ref was claimed on the remote but this machine could not record it locally",
                    "run `tidepack resume` again to continue without claiming again",
                ));
            }
            Err(error) => {
                // A definite refusal ends this attempt. A continued
                // record may have an earlier claim still in flight, so
                // it stays open for the next read to settle.
                let reason = match &error {
                    SyncError::OwnedElsewhere { .. } => Some("conflict"),
                    SyncError::Conflict { .. } | SyncError::Fenced { .. }
                        if discovered.is_none() =>
                    {
                        Some("conflict")
                    }
                    SyncError::RemoteMoved { .. } if discovered.is_none() => Some("remote_moved"),
                    _ => None,
                };
                if let Some(reason) = reason {
                    close(reason)?;
                }
                return Err(error.into());
            }
        };
        anyhow::ensure!(
            Some(claimed.state.snapshot) == selected,
            "remote ref changed between pull and claim; run resume again"
        );
    } else {
        let claimed = claim_local(
            &store,
            &ref_name,
            &machine,
            args.force,
            pulled_expect.as_ref(),
        );
        let claimed = match claimed {
            Ok(claimed) => claimed,
            Err(error) => {
                // A local claim is one transaction: a conflict is final.
                if crate::exit::exit_code(&error) == 3 {
                    close("conflict")?;
                }
                return Err(error);
            }
        };
        anyhow::ensure!(
            Some(claimed) == selected,
            "local ref changed during resume; run resume again"
        );
    }

    if let Some(op_id) = &receive_record {
        // Journal the claim only from Claiming: a discovered record
        // already at Claimed/Restored keeps its stage (and its
        // achieved tuple) untouched.
        let stage_now = state::read_operation(&context.paths, &repo_id, &machine.id, op_id)?
            .map(|record| record.stage);
        if stage_now == Some(Stage::Claiming) {
            let achieved = store
                .db()
                .read_ref(&ref_name, store.crypto())?
                .map(|state| Achieved {
                    version: state.version,
                    fence: state.fence,
                });
            save_receive(Stage::Claimed, achieved, None)?;
        }
        tidepack_store::failpoint("resume.after_claim_before_restore");
    }

    let state = store
        .db()
        .read_ref(&ref_name, store.crypto())?
        .ok_or_else(|| {
            Hinted::error(
                format!("ref '{ref_name}' has no snapshot to resume"),
                "push it from a machine that has it first",
            )
        })?;
    anyhow::ensure!(
        Some(state.snapshot) == selected,
        "local ref changed after claim; run resume again"
    );
    let snapshot = store.get_snapshot(&state.snapshot)?;
    let snapshot_ws = PathBuf::from(OsStr::from_bytes(&snapshot.workspace_path));
    let folder = match &resume_folder {
        Some(folder) => folder.clone(),
        None => choose_folder(
            to_abs,
            existing_checkout.clone(),
            &snapshot_ws,
            &here,
            &folder_state,
        )?,
    };
    let is_checkout = existing_checkout.as_ref() == Some(&folder)
        || checkout_rows
            .iter()
            .any(|row| row.path == folder.as_os_str().as_encoded_bytes());
    let checkout = resume_checkout(&folder, &ref_name);
    // And again before anything is replaced: an edit landing between
    // the claim and the restore stops here, with the folder untouched.
    // A continued claim may hold a partial restore, so its folder is
    // owed to the plan instead; a restored one was checked above.
    if !already_claimed
        && let Some(bound) = &bound
        && let Err(error) = verify_destination(&engine, &store, &ref_name, bound, &saved_ref, true)
    {
        if saves_again && crate::exit::exit_code(&error) == 3 {
            close("inputs_changed")?;
        }
        return Err(error);
    }
    // A discovered continuation owns its bound folder already (it may
    // hold a partial restore and no checkout row yet); fresh-target
    // emptiness validation applies only to new destinations.
    if discovered.is_none() {
        validate_target_folder(&folder, is_checkout)?;
    }
    if !folder.exists() {
        fs::create_dir_all(&folder)?;
    }
    if !restored_before {
        let plan = plan_restore(&engine, &checkout, snapshot.root)?;
        let restored = match &bound {
            Some(bound) => apply_restore_guarded(
                &engine,
                &checkout,
                &plan,
                &RestoreOptions {
                    force: false,
                    durable: false,
                },
                bound.root,
                bound.root_identity,
            ),
            None => apply_restore(
                &engine,
                &checkout,
                &plan,
                &RestoreOptions {
                    force: false,
                    durable: false,
                },
            ),
        };
        match restored {
            Ok(_) => {}
            Err(RestoreError::Preserved { path, recovery }) => {
                let hint = bound.as_ref().map_or_else(
                    || "inspect the kept entry, then resume again".to_string(),
                    |bound| destination_hint(bound, &saved_ref),
                );
                return Err(Hinted::conflict(
                    format!(
                        "{path} changed during restore; its previous contents were kept at {recovery}"
                    ),
                    hint,
                ));
            }
            Err(RestoreError::DestinationChanged { paths }) => {
                if saves_again {
                    close("inputs_changed")?;
                }
                return Err(match &bound {
                    Some(bound) => destination_conflict(&paths, bound, &saved_ref, true),
                    None => anyhow::Error::new(RestoreError::DestinationChanged { paths }),
                });
            }
            Err(other) => return Err(anyhow::Error::new(other)),
        }
    }
    let row_before = checkout_rows
        .iter()
        .find(|row| row.path == folder.as_os_str().as_encoded_bytes());
    {
        let txn = store.begin_write()?;
        anyhow::ensure!(
            store.db().read_ref(&ref_name, store.crypto())?.as_ref() == Some(&state),
            "the resumed ref changed during restore; run resume again"
        );
        let key = folder.as_os_str().as_encoded_bytes();
        anyhow::ensure!(
            store.db().checkout(key)?.as_ref() == row_before,
            "the destination checkout changed during resume; retry"
        );
        if row_before.is_some_and(|r| r.ref_name == ref_name) {
            txn.abort()?;
        } else {
            txn.commit(CommitRequest {
                checkout: Some(CheckoutRow {
                    path: key.to_vec(),
                    ref_name: ref_name.clone(),
                    created_at: row_before
                        .map_or_else(tidepack_store::store::now_ms, |r| r.created_at),
                }),
                ..CommitRequest::default()
            })?;
        }
    }

    save_receive(Stage::Restored, None, None)?;
    tidepack_store::failpoint("resume.after_restore_before_import");

    let mut warnings: Vec<String> = Vec::new();
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut written_sessions: Vec<Vec<u8>> = Vec::new();
    let mut launch_argv: Option<Vec<String>> = None;
    if !args.no_sessions {
        let imported = import_sessions(
            context,
            &snapshot,
            &folder,
            args.force,
            &SessionImport {
                captured: &captured_files,
                plan: &session_plan,
                warnings: &session_warnings,
                commands: &session_commands,
            },
        )?;
        commands = imported.commands;
        warnings = imported.warnings;
        written_sessions = imported.written;
        launch_argv = imported.launch_argv;
        save_receive(Stage::Imported, None, None)?;
    } else if receive_record.is_some() {
        // Files-only receipt is a terminal outcome, imports skipped.
        save_receive(Stage::Imported, None, Some("sessions_skipped"))?;
    }

    let name = snapshot_workspace_name(&snapshot);
    let json = json!({
        "workspace": name,
        "operation_id": receive_record.clone(),
        "saved_ref":saved_ref.as_ref().map(RefName::as_str),
        "repository": repo_id.to_string(),
        "ref": ref_name.as_str(),
        "snapshot": state.snapshot.to_string(),
        "folder": output::path_json(folder.as_os_str().as_encoded_bytes()),
        "commands": commands
            .iter()
            .map(|c| {
                c.iter()
                    .map(|word| shell_word(word))
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect::<Vec<_>>(),
        "sessions_written": written_sessions.iter().map(|p| output::path_json(p)).collect::<Vec<_>>(),
        "warnings": warnings,
        "launch_argv": launch_argv,
        "session_choice": choice
            .as_ref()
            .map(|choice| json!({ "agent": choice.agent.as_str(), "id": choice.id })),
    });
    Ok(ResumeOutcome {
        name,
        folder,
        snapshot: state.snapshot,
        commands,
        warnings,
        json,
        launch_argv,
    })
}

/// What the resume destination held when this attempt bound it: the
/// checkout row, the saved baseline snapshot when the folder was an
/// existing checkout, and the folder's directory identity. `root` is
/// `None` for a new or empty target, where no in-scope path may exist.
#[derive(Debug, Clone)]
struct DestinationBaseline {
    folder: PathBuf,
    row: Option<CheckoutRow>,
    root: Option<ObjectId>,
    root_identity: Option<(u64, u64)>,
}

fn root_identity(folder: &Path) -> Option<(u64, u64)> {
    fs::metadata(folder)
        .ok()
        .map(|meta| (meta.dev(), meta.ino()))
}

fn bind_new_target(folder: &Path, row: Option<CheckoutRow>) -> DestinationBaseline {
    DestinationBaseline {
        folder: folder.to_path_buf(),
        row,
        root: None,
        root_identity: root_identity(folder),
    }
}

impl DestinationBaseline {
    fn to_record(&self) -> state::BaselineRecord {
        state::BaselineRecord {
            snapshot: self.root.map(|id| id.to_string()),
            root_id: self.root_identity,
            row: self.row.as_ref().map(Into::into),
        }
    }

    fn from_record(folder: &Path, record: &state::BaselineRecord) -> Option<Self> {
        Some(Self {
            folder: folder.to_path_buf(),
            row: match &record.row {
                Some(row) => Some(row.checkout_row()?),
                None => None,
            },
            root: match &record.snapshot {
                Some(snapshot) => Some(snapshot.parse().ok()?),
                None => None,
            },
            root_identity: record.root_id,
        })
    }
}

fn shown_paths(paths: &[Vec<u8>]) -> String {
    paths
        .iter()
        .take(3)
        .map(|path| output::path(path))
        .collect::<Vec<_>>()
        .join(", ")
}

fn destination_conflict(
    paths: &[Vec<u8>],
    bound: &DestinationBaseline,
    saved_ref: &Option<RefName>,
    claimed: bool,
) -> anyhow::Error {
    let shown = shown_paths(paths);
    let message = if claimed {
        format!(
            "the destination changed after it was saved; ownership was claimed but the folder was not restored: {shown}"
        )
    } else {
        format!("the destination changed after it was saved; nothing was claimed: {shown}")
    };
    let hint = destination_hint(bound, saved_ref);
    Hinted::conflict(message, hint)
}

fn destination_hint(bound: &DestinationBaseline, saved_ref: &Option<RefName>) -> String {
    if bound.root.is_some() {
        match saved_ref {
            Some(name) => format!(
                "the saved checkout is on {name}; stop the editor and run `tidepack resume` again to save the late edits first"
            ),
            None => "stop the editor and run `tidepack resume` again to save the late edits first"
                .to_string(),
        }
    } else {
        "move the late files away, or empty the folder, then resume again".to_string()
    }
}

/// Re-read the checkout row bound for `bound` and compare the folder
/// strictly with its baseline. A mismatch refuses before publication.
fn verify_destination(
    engine: &Engine,
    store: &Store,
    ref_name: &RefName,
    bound: &DestinationBaseline,
    saved_ref: &Option<RefName>,
    claimed: bool,
) -> Result<()> {
    let checkout = resume_checkout(&bound.folder, ref_name);
    let key = bound.folder.as_os_str().as_encoded_bytes();
    let db_row = store.db().checkout(key)?;
    // A row bound as absent may legitimately appear by the tool's own
    // post-restore commit when a crashed attempt is continued; the
    // strict content comparison below is what guards the bytes.
    let row_ok = db_row.as_ref() == bound.row.as_ref()
        || (bound.row.is_none() && db_row.as_ref().is_some_and(|row| row.ref_name == *ref_name));
    if !row_ok {
        return Err(destination_conflict(
            &[b".".to_vec()],
            bound,
            saved_ref,
            claimed,
        ));
    }
    match verify_baseline(engine, &checkout, bound.root, bound.root_identity) {
        Ok(()) => Ok(()),
        Err(RestoreError::DestinationChanged { paths }) => {
            Err(destination_conflict(&paths, bound, saved_ref, claimed))
        }
        Err(other) => Err(anyhow::Error::new(other)),
    }
}

fn resume_checkout(folder: &Path, ref_name: &RefName) -> Checkout {
    let rules = config::discover(folder)
        .map(|found| found.config.scan_rules())
        .unwrap_or_default();
    Checkout {
        path: folder.to_path_buf(),
        ref_name: ref_name.clone(),
        rules,
    }
}

fn save_resume_checkout(
    context: &Context,
    engine: &Engine,
    folder: &Path,
    prior: &RefName,
) -> Result<SavedCheckout> {
    let workspace = config::load(&folder.join(config::CONFIG_FILE))?;
    anyhow::ensure!(
        workspace.repo_id()? == engine.store().repo_id(),
        "destination belongs to a different workspace"
    );
    let sessions = snapshots::capture_sessions_tree(
        context,
        engine.store(),
        folder,
        &workspace.agents,
        None,
        tidepack_store::WriteOptions::default().lock_timeout,
    )?;
    let checkout = Checkout {
        path: folder.to_owned(),
        ref_name: prior.clone(),
        rules: workspace.scan_rules(),
    };
    let baseline = match engine.save_checkout(
        &checkout,
        SnapOptions {
            message: "auto: before resume".into(),
            method: SnapMethod::Manual,
            sessions,
            allow_empty: false,
        },
    )? {
        SnapOutcome::NoChanges { head } => SavedCheckout {
            saved_ref: None,
            baseline: head,
        },
        SnapOutcome::Created { id, side_ref, .. } => SavedCheckout {
            saved_ref: side_ref.map(|side| side.name),
            baseline: id,
        },
        SnapOutcome::RefMoved { .. } => {
            return Err(Hinted::conflict(
                "destination changed while saving the checkout",
                "run resume again",
            ));
        }
    };
    Ok(baseline)
}

/// What saving a dirty destination produced: the side ref it went to,
/// when it did not move the destination's own ref, and the snapshot
/// the folder now matches byte for byte.
struct SavedCheckout {
    saved_ref: Option<RefName>,
    baseline: ObjectId,
}

fn snapshot_workspace_name(snapshot: &Snapshot) -> String {
    Path::new(OsStr::from_bytes(&snapshot.workspace_path))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn validate_target_folder(folder: &Path, is_checkout: bool) -> Result<()> {
    match fs::symlink_metadata(folder) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(meta) if !meta.is_dir() => Err(Hinted::error(
            format!("{} exists and is not a folder", folder.display()),
            "choose a folder with --to <dir>",
        )),
        Ok(_) if is_checkout => Ok(()),
        Ok(_) => {
            let empty = fs::read_dir(folder).is_ok_and(|mut entries| entries.next().is_none());
            if empty {
                Ok(())
            } else {
                Err(Hinted::error(
                    format!(
                        "{} is not empty and is not a checkout of this repository",
                        folder.display()
                    ),
                    "choose an empty folder with --to <dir>, or remove the folder first",
                ))
            }
        }
    }
}

#[derive(Default)]
struct ImportOutcome {
    commands: Vec<Vec<String>>,
    warnings: Vec<String>,
    written: Vec<Vec<u8>>,
    launch_argv: Option<Vec<String>>,
}

struct SessionImport<'a> {
    captured: &'a [CapturedFile],
    plan: &'a LaunchPlan,
    warnings: &'a [String],
    commands: &'a [Vec<String>],
}

fn import_sessions(
    context: &Context,
    snapshot: &Snapshot,
    folder: &Path,
    force: bool,
    import: &SessionImport<'_>,
) -> Result<ImportOutcome> {
    let captured = import.captured;
    let plan = import.plan;
    let all = adapters(&context.paths);
    let commands: Vec<Vec<String>> = import.commands.to_vec();
    let mut warnings: Vec<String> = import.warnings.to_vec();
    let mut written: Vec<Vec<u8>> = Vec::new();
    // Reclassify every adapter before the first write. Deterministic
    // pre-claim preflight already handled the ordinary case; this
    // closes the window between that check and the import and keeps a
    // refused adapter from leaving an earlier adapter half-imported.
    let adapter_refs: Vec<&dyn SessionAdapter> =
        all.iter().map(|adapter| adapter.as_ref()).collect();
    let preflight = preflight_targets(&adapter_refs, captured, snapshot, folder)?;
    refuse_preflight(&preflight, force, true)?;
    for adapter in &all {
        let kind = adapter.agent();
        let prefix: &[u8] = match kind {
            AgentKind::Claude => b"claude/",
            AgentKind::Codex => b"codex/",
        };
        let files: Vec<CapturedFile> = captured
            .iter()
            .filter(|file| file.path.starts_with(prefix))
            .cloned()
            .collect();
        if files.is_empty() {
            continue;
        }
        let report = adapter.import(
            &files,
            &snapshot.workspace_path,
            folder,
            &ImportOpts { force },
        )?;
        warnings.extend(report.warnings);
        written.extend(report.written);
    }
    Ok(ImportOutcome {
        commands,
        warnings,
        written,
        launch_argv: plan.argv.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_folder_choice_table() {
        let state = |path: &Path| match path.to_str().unwrap() {
            "/home/alice/ws" | "/home/me/ws" => FolderState::Free,
            "/home/bob/ws" | "/home/me/busy" => FolderState::Unwritable,
            _ => FolderState::Busy,
        };
        let here = Path::new("/home/me");
        type FolderRow<'a> = (
            Option<PathBuf>,
            Option<PathBuf>,
            &'a Path,
            Result<PathBuf, ()>,
        );
        let rows: Vec<FolderRow> = vec![
            (
                Some(PathBuf::from("/chosen")),
                Some(PathBuf::from("/checkout")),
                Path::new("/home/alice/ws"),
                Ok(PathBuf::from("/chosen")),
            ),
            (
                None,
                Some(PathBuf::from("/checkout")),
                Path::new("/home/alice/ws"),
                Ok(PathBuf::from("/checkout")),
            ),
            (
                None,
                None,
                Path::new("/home/alice/ws"),
                Ok(PathBuf::from("/home/alice/ws")),
            ),
            // Another user's home: the same name in the current folder.
            (
                None,
                None,
                Path::new("/home/bob/ws"),
                Ok(PathBuf::from("/home/me/ws")),
            ),
            // The recorded folder holds files: the user must choose.
            (None, None, Path::new("/home/alice/busy"), Err(())),
            // Neither the recorded folder nor ./busy is free.
            (None, None, Path::new("/srv/busy"), Err(())),
        ];
        for (to, checkout, snapshot_ws, expected) in rows {
            assert_eq!(
                choose_folder(to, checkout, snapshot_ws, here, &state).map_err(|_| ()),
                expected,
                "{}",
                snapshot_ws.display()
            );
        }
    }

    #[test]
    fn pickup_args_table() {
        let repo: RepoId = "7c1e0d9a4b2f48e6a1c3d5e7f9b0a2c4".parse().unwrap();
        let reference = RefName::parse("main").unwrap();
        let base = vec![
            "resume".to_string(),
            repo.to_string(),
            "--ref".to_string(),
            "main".to_string(),
        ];
        let rows: Vec<(RemoteUrl, Option<Vec<String>>, bool, String)> = vec![
            (
                RemoteUrl::Ssh {
                    user: Some("me".to_string()),
                    host: "devbox".to_string(),
                    port: None,
                    root: None,
                },
                Some(base.clone()),
                false,
                format!("tidepack resume {repo} --ref main"),
            ),
            (
                RemoteUrl::Ssh {
                    user: None,
                    host: "devbox".to_string(),
                    port: None,
                    root: Some("/srv/store".to_string()),
                },
                None,
                true,
                format!("tidepack resume {repo} --ref main --from RECEIVER_URL"),
            ),
            (
                RemoteUrl::File {
                    root: PathBuf::from("/mnt/shared/tidepack"),
                },
                Some(
                    base.iter()
                        .cloned()
                        .chain([
                            "--from".to_string(),
                            "file:///mnt/shared/tidepack".to_string(),
                        ])
                        .collect(),
                ),
                false,
                format!("tidepack resume {repo} --ref main --from 'file:///mnt/shared/tidepack'"),
            ),
            (
                RemoteUrl::S3 {
                    bucket: "bucket".to_string(),
                    prefix: "prefix".to_string(),
                },
                Some(
                    base.iter()
                        .cloned()
                        .chain(["--from".to_string(), "s3://bucket/prefix".to_string()])
                        .collect(),
                ),
                false,
                format!("tidepack resume {repo} --ref main --from 's3://bucket/prefix'"),
            ),
        ];
        for (url, argv, needs_location, display) in rows {
            let pickup = pickup_args(repo, &reference, Some(&url), None, None);
            assert_eq!(pickup.argv, argv, "{url}");
            assert_eq!(pickup.needs_location, needs_location, "{url}");
            assert_eq!(pickup.display, display, "{url}");
        }

        // A choice rides along after --ref on every route.
        let choice = SessionChoice::new(AgentKind::Codex, "cx-1").unwrap();
        let url = RemoteUrl::Ssh {
            user: None,
            host: "devbox".to_string(),
            port: None,
            root: Some("/srv/store".to_string()),
        };
        let pickup = pickup_args(repo, &reference, Some(&url), Some(&choice), None);
        assert_eq!(pickup.argv, None);
        assert!(pickup.needs_location);
        assert_eq!(
            pickup.display,
            format!(
                "tidepack resume {repo} --ref main --agent codex --session cx-1 --from RECEIVER_URL"
            )
        );

        // A leading-dash session id rides as one --session=<id> word.
        let dash = SessionChoice::new(AgentKind::Claude, "-dash").unwrap();
        let url = RemoteUrl::Ssh {
            user: None,
            host: "devbox".to_string(),
            port: None,
            root: None,
        };
        let pickup = pickup_args(repo, &reference, Some(&url), Some(&dash), None);
        assert_eq!(
            pickup.argv,
            Some(
                base.iter()
                    .cloned()
                    .chain([
                        "--agent".to_string(),
                        "claude".to_string(),
                        "--session=-dash".to_string(),
                    ])
                    .collect::<Vec<_>>()
            )
        );
        assert_eq!(
            pickup.display,
            format!("tidepack resume {repo} --ref main --agent claude '--session=-dash'")
        );
    }
}
