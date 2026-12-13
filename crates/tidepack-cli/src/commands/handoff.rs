//! `tidepack handoff` and `tidepack resume`: move a workspace and its
//! agent session to another machine. Handoff releases ownership on
//! the way out. Resume claims it on arrival.

use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command as ProcCommand;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde_json::{Value, json};
use tidepack_agents::{
    AgentKind, CapturedFile, ImportOpts, LaunchPlan, Manifest, SelectError, SessionAdapter,
    SessionChoice, Verdict, adapters, launch_plan,
};
use tidepack_core::{Entry, ObjectId, RefName, Snapshot};
use tidepack_engine::{Checkout, Engine, Machine, SnapMethod, SnapOptions, SnapOutcome};
use tidepack_restore::{
    GitLayout, RestoreOptions, apply_restore, live_layout, plan_restore, snapshot_layout,
};
use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::{
    CheckoutRow, CommitOutcome, CommitRequest, HiddenRef, Ownership, RefUpdate, RepoCrypto, RepoId,
    StorageSide, Store, StoreDirs, hidden_ref_name,
};
use tidepack_transport::url::ConnectOptions;
use tidepack_transport::{
    PushOptions, Remote, RemoteUrl, S3Remote, SyncTarget, change_owner, connect, pull, push,
};

use super::snapshots;
use super::sync;
use crate::cli::{HandoffArgs, ResumeArgs};
use crate::config;
use crate::context::Context;
use crate::exit::{Hinted, portable_refusal};
use crate::output;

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
    launch_plan(&manifest, Some(choice), &enabled).map_err(|error| selection_error(error, hint))?;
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
    Hinted::error(message, hint)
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
}

fn ambiguous_warning(plan: &LaunchPlan) -> String {
    format!(
        "this snapshot has sessions for {}; choose with --agent/--session to launch one",
        pair_list(plan)
    )
}

fn preflight_conflicts(
    adapters_list: &[&dyn SessionAdapter],
    captured: &[CapturedFile],
    snapshot: &Snapshot,
    folder: &Path,
) -> Result<Vec<String>> {
    let mut conflicts = Vec::new();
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
            if verdict == Verdict::Conflict {
                conflicts.push(format!(
                    "{}{}",
                    String::from_utf8_lossy(prefix),
                    String::from_utf8_lossy(&rel)
                ));
            }
        }
    }
    Ok(conflicts)
}

/// `tidepack handoff <remote>`: warn about a just-touched session file,
/// snapshot, scan, push with the release riding on the push's own
/// compare-and-swap, and print how to resume on the other side.
pub fn handoff_command(context: &Context, args: HandoffArgs) -> Result<()> {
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
            message: args.message.unwrap_or_default(),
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
    let repository = opened.engine.store().repo_id();
    let pickup = pickup_args(repository, &session.ref_name, &session.url, choice.as_ref());
    let out = &context.out;
    out.line(format!(
        "handed off '{name}' to {} (snapshot {}, {} sent)",
        session.remote_name,
        output::short(&snapshot_id),
        output::bytes(report.bytes_sent)
    ));
    if pickup.needs_location {
        out.line(format!(
            "on {} run (replace RECEIVER_URL with a URL {} can reach the store at):",
            session.remote_name, session.remote_name
        ));
    } else {
        out.line(format!("on {} run:", session.remote_name));
    }
    out.line(format!("    {}", pickup.display));
    match &session.url {
        RemoteUrl::File { .. } => out.line(format!(
            "(this assumes {} mounts the same path; if not, change only the --from URL)",
            session.remote_name
        )),
        RemoteUrl::S3 { .. } => out.line(format!(
            "({} needs its own credentials for this bucket)",
            session.remote_name
        )),
        RemoteUrl::Ssh { .. } => {}
    }
    if let Some(side) = &side_ref_name {
        out.line(format!("this machine's own snapshot is kept as {side}"));
    }
    out.json(&json!({
        "remote": session.remote_name,
        "url": key,
        "ref": session.ref_name.as_str(),
        "snapshot": snapshot_id.to_string(),
        "bytes_sent": report.bytes_sent,
        "released": report.released,
        "fence": report.fence,
        "side_ref": side_ref_name,
        "resume_command": pickup.display,
        "repository": repository.to_string(),
        "resume_argv": pickup.argv,
        "needs_location": pickup.needs_location,
    }));
    Ok(())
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
fn pickup_args(
    repo_id: RepoId,
    ref_name: &RefName,
    url: &RemoteUrl,
    choice: Option<&SessionChoice>,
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
        base.push("--session".to_string());
        base.push(choice.id.clone());
    }
    match url {
        RemoteUrl::Ssh { root: None, .. } => {
            let display = render(&base);
            Pickup {
                argv: Some(base),
                needs_location: false,
                display,
            }
        }
        RemoteUrl::Ssh { root: Some(_), .. } => {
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
        RemoteUrl::File { .. } | RemoteUrl::S3 { .. } => {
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
    let since = std::time::SystemTime::now() - Duration::from_secs(10);
    if session_files_newer_than(context, opened, since) > 0 {
        context.out.warn(
            "an agent session file changed in the last 10 seconds; the \
             agent may still be running, and the handoff snapshot \
             holds only complete lines so far",
        );
    }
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
    out.line(format!(
        "resumed '{}' at {} (snapshot {})",
        outcome.name,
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
    )
}

fn open_store_hinted(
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
        ));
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
    ))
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
/// ref. `None` means this local store itself is the source of truth.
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
    for (url, remote_bin) in candidates {
        let Ok(remote) = connect_remote(&url, Some(store.crypto().clone()), remote_bin.clone())
        else {
            continue;
        };
        let holds = runtime.block_on(async {
            let found = async {
                let info = remote.hello(repo_id).await?;
                if !info.exists {
                    return Ok::<bool, tidepack_transport::SyncError>(false);
                }
                Ok(remote.read_ref(&hidden).await?.is_some())
            }
            .await;
            let _ = remote.close().await;
            found.unwrap_or(false)
        });
        if holds {
            return Some((url, remote_bin));
        }
    }
    None
}

/// Claim a ref whose truth lives in this store (the ssh-remote case):
/// the same fence bump and lease a remote claim would do.
fn claim_local(store: &Store, name: &RefName, machine: &Machine, force: bool) -> Result<ObjectId> {
    let state = store.db().read_ref(name, store.crypto())?.ok_or_else(|| {
        Hinted::error(
            format!("ref '{name}' is not in this store yet"),
            "pull it from a remote first, or take a snapshot here",
        )
    })?;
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
        ));
    }
    let ownership = Ownership {
        fence: state.fence + 1,
        owner: Some(machine.id.clone()),
        owner_name: Some(machine.name.clone()),
        lease_ms: DEFAULT_LEASE_MS,
    };
    let outcome = store.begin_write()?.commit(CommitRequest {
        ref_update: Some(RefUpdate {
            name: name.clone(),
            expect_version: Some(state.version),
            new_snapshot: state.snapshot,
            ownership: Some(ownership),
        }),
        ..CommitRequest::default()
    })?;
    match outcome {
        CommitOutcome::Committed { .. } => Ok(state.snapshot),
        CommitOutcome::RefConflict { .. } => Err(Hinted::conflict(
            format!("ref '{name}' moved while it was being claimed"),
            "run `tidepack resume` again",
        )),
    }
}

/// Where a resume restores into: `--to`, else this repo's existing
/// checkout, else the snapshot's recorded folder when it is usable.
fn choose_folder(
    to: Option<PathBuf>,
    checkout: Option<PathBuf>,
    snapshot_ws: &Path,
    usable: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf> {
    if let Some(to) = to {
        return Ok(to);
    }
    if let Some(checkout) = checkout {
        return Ok(checkout);
    }
    if usable(snapshot_ws) {
        return Ok(snapshot_ws.to_path_buf());
    }
    Err(Hinted::error(
        format!(
            "no folder to resume into: {} exists and is not empty",
            snapshot_ws.display()
        ),
        "choose one with --to <dir>",
    ))
}

fn folder_usable(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => !path.exists(),
    }
}

fn resume_inner(context: &Context, args: &ResumeArgs) -> Result<ResumeOutcome> {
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
    let identities = context.unlock_identities()?;
    let source: Option<(RemoteUrl, Option<String>)>;
    let store: Store;
    let repo_id: RepoId;
    if let Some(from) = &args.from {
        let url = RemoteUrl::parse(from).map_err(|error| {
            Hinted::error(
                format!("{from:?} is not a remote URL: {error}"),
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

    let checkout_rows = store.db().list_checkouts()?;
    let existing_checkout = checkout_rows
        .iter()
        .find(|row| row.ref_name == ref_name)
        .or_else(|| checkout_rows.first())
        .map(|row| PathBuf::from(OsStr::from_bytes(&row.path)));
    let to_abs = args
        .to
        .as_ref()
        .map(|to| context.start_dir().map(|dir| dir.join(to)))
        .transpose()?;
    let mut selected = store
        .db()
        .read_ref(&ref_name, store.crypto())?
        .map(|r| r.snapshot);
    let specified = to_abs.as_ref().or(existing_checkout.as_ref());
    let mut saved_ref = None;
    if let Some(folder) = specified {
        let row = checkout_rows
            .iter()
            .find(|row| row.path == folder.as_os_str().as_encoded_bytes());
        validate_target_folder(folder, row.is_some())?;
        if let Some(row) = row
            && folder.is_dir()
        {
            saved_ref = save_resume_checkout(context, &engine, folder, &row.ref_name)?;
            if let Some(name) = &saved_ref {
                context
                    .out
                    .warn(format!("saved previous checkout on {name}"));
            }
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
    }

    // Refuse a snapshot that cannot stand alone before either claim
    // path: no ownership is taken and nothing is restored. A store
    // downloaded above may remain.
    if let Some(snapshot_id) = selected {
        guard_snapshot(&store, snapshot_id)?;
    }

    // Decide the launch and classify session destinations before
    // either claim branch: an invalid choice, an ambiguous --launch,
    // or a known import conflict leaves ownership untouched.
    let choice = session_choice(&args.agent, &args.session)?;
    let mut session_plan = LaunchPlan::default();
    let mut captured_files: Vec<CapturedFile> = Vec::new();
    let mut session_manifest: Option<Manifest> = None;
    let mut session_warnings: Vec<String> = Vec::new();
    let mut resume_folder: Option<PathBuf> = None;
    if let Some(snapshot_id) = selected {
        let incoming = store.get_snapshot(&snapshot_id)?;
        let snapshot_ws = PathBuf::from(OsStr::from_bytes(&incoming.workspace_path));
        let folder = choose_folder(
            to_abs.clone(),
            existing_checkout.clone(),
            &snapshot_ws,
            &folder_usable,
        )?;
        resume_folder = Some(folder.clone());
        if !args.no_sessions {
            if let Some(root) = incoming.sessions {
                captured_files = read_captured_files(&engine, &store, root)?;
            }
            session_manifest = captured_manifest(&captured_files);
            let owned = adapters(&context.paths);
            let adapter_refs: Vec<&dyn SessionAdapter> =
                owned.iter().map(|adapter| adapter.as_ref()).collect();
            match &session_manifest {
                Some(manifest) => {
                    let hint = format!(
                        "list what it has with `tidepack show {}`; nothing was claimed",
                        output::short(&snapshot_id)
                    );
                    session_plan = launch_plan(manifest, choice.as_ref(), &adapter_refs)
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
                    if !args.force {
                        let conflicts = preflight_conflicts(
                            &adapter_refs,
                            &captured_files,
                            &incoming,
                            &folder,
                        )?;
                        if !conflicts.is_empty() {
                            return Err(Hinted::conflict(
                                format!(
                                    "existing session files differ from the imported ones: {}",
                                    conflicts.join(", ")
                                ),
                                "nothing was claimed or overwritten; resume with --force \
                                 to back them up, or move them away",
                            ));
                        }
                    }
                }
                None => {
                    if let Some(choice) = &choice {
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
                }
            }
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

    if let Some((url, remote_bin)) = &source {
        let remote = connect_remote(url, Some(store.crypto().clone()), remote_bin.clone())?;
        let key = url.to_string();
        let target = SyncTarget {
            remote_name: &key,
            ref_name: &ref_name,
            machine_id: &machine.id,
            machine_name: &machine.name,
        };
        let claimed = runtime.block_on(async {
            let result = change_owner(
                &store,
                remote.as_ref(),
                &target,
                tidepack_store::OwnerChange::Claim {
                    lease_ms: DEFAULT_LEASE_MS,
                },
                args.force,
            )
            .await;
            let _ = remote.close().await;
            result
        })?;
        anyhow::ensure!(
            Some(claimed.state.snapshot) == selected,
            "remote ref changed between pull and claim; run resume again"
        );
    } else {
        let claimed = claim_local(&store, &ref_name, &machine, args.force)?;
        anyhow::ensure!(
            Some(claimed) == selected,
            "local ref changed during resume; run resume again"
        );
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
            &folder_usable,
        )?,
    };
    let is_checkout = existing_checkout.as_ref() == Some(&folder)
        || checkout_rows
            .iter()
            .any(|row| row.path == folder.as_os_str().as_encoded_bytes());
    validate_target_folder(&folder, is_checkout)?;

    let rules = config::discover(&folder)
        .map(|found| found.config.scan_rules())
        .unwrap_or_default();
    let checkout = Checkout {
        path: folder.clone(),
        ref_name: ref_name.clone(),
        rules,
    };
    if !folder.exists() {
        fs::create_dir_all(&folder)?;
    }
    let plan = plan_restore(&engine, &checkout, snapshot.root)?;
    apply_restore(
        &engine,
        &checkout,
        &plan,
        &RestoreOptions {
            force: false,
            durable: false,
        },
    )?;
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
                manifest: &session_manifest,
                plan: &session_plan,
                warnings: &session_warnings,
            },
        )?;
        commands = imported.commands;
        warnings = imported.warnings;
        written_sessions = imported.written;
        launch_argv = imported.launch_argv;
    }

    let name = snapshot_workspace_name(&snapshot);
    let json = json!({
        "workspace": name,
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

fn save_resume_checkout(
    context: &Context,
    engine: &Engine,
    folder: &Path,
    prior: &RefName,
) -> Result<Option<RefName>> {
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
    match engine.save_checkout(
        &checkout,
        SnapOptions {
            message: "auto: before resume".into(),
            method: SnapMethod::Manual,
            sessions,
            allow_empty: false,
        },
    )? {
        SnapOutcome::NoChanges { .. } => Ok(None),
        SnapOutcome::Created {
            side_ref: Some(side),
            ..
        } => Ok(Some(side.name)),
        _ => Err(Hinted::conflict(
            "destination changed while saving the checkout",
            "run resume again",
        )),
    }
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
    manifest: &'a Option<Manifest>,
    plan: &'a LaunchPlan,
    warnings: &'a [String],
}

fn import_sessions(
    context: &Context,
    snapshot: &Snapshot,
    folder: &Path,
    force: bool,
    import: &SessionImport<'_>,
) -> Result<ImportOutcome> {
    let captured = import.captured;
    let manifest = import.manifest;
    let plan = import.plan;
    let all = adapters(&context.paths);
    let mut commands = Vec::new();
    let mut warnings: Vec<String> = import.warnings.to_vec();
    let mut written: Vec<Vec<u8>> = Vec::new();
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
        if let Some(entry) = manifest.as_ref().and_then(|m| m.agent(kind))
            && entry.format == "known"
            && let Some(id) = &entry.last_session_id
        {
            commands.push(adapter.resume_command(id));
        }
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
        let usable = |path: &Path| path == Path::new("/home/alice/ws");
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
        ];
        for (to, checkout, snapshot_ws, expected) in rows {
            assert_eq!(
                choose_folder(to, checkout, snapshot_ws, &usable).map_err(|_| ()),
                expected
            );
        }
        // The recorded folder exists and is not usable, with no checkout:
        // the user must choose.
        assert!(choose_folder(None, None, Path::new("/home/alice/busy"), &usable).is_err());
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
            let pickup = pickup_args(repo, &reference, &url, None);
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
        let pickup = pickup_args(repo, &reference, &url, Some(&choice));
        assert_eq!(pickup.argv, None);
        assert!(pickup.needs_location);
        assert_eq!(
            pickup.display,
            format!(
                "tidepack resume {repo} --ref main --agent codex --session cx-1 --from RECEIVER_URL"
            )
        );
    }
}
