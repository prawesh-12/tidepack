//! `tidepack remote`, `push`, `pull` and `serve`.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use serde_json::json;
use tidepack_core::RefName;
use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::{OwnerChange, RepoCrypto};
use tidepack_transport::url::check_remote_bin;
use tidepack_transport::{
    ConnectOptions, PullOutcome, PushOptions, Remote, RemoteUrl, ServeError, ServeOptions,
    SyncTarget, change_owner, connect, list_remote_refs, pull, push, serve,
};

use tidepack_core::ObjectId;
use tidepack_scan::{AllowList, Finding, scan_snapshots};

use crate::cli::{PushArgs, RefsArgs, RemoteCommand, ServeArgs, SyncArgs, TakeArgs};
use crate::config::{self, CONFIG_FILE, RemoteSection};
use crate::context::Context;
use crate::exit::{Because, Hinted};
use crate::output;

pub fn remote(context: &Context, command: RemoteCommand) -> Result<()> {
    let workspace = config::discover(&context.start_dir()?)?;
    let file = workspace.root.join(CONFIG_FILE);
    let out = &context.out;
    match command {
        RemoteCommand::Add {
            name,
            url,
            remote_bin,
        } => {
            check_remote_name(&name)?;
            let parsed = RemoteUrl::parse(&url).map_err(|error| {
                Hinted::error(
                    error.to_string(),
                    "write ssh://[user@]host[:port][/path], file:///abs/path or s3://bucket/prefix",
                )
            })?;
            if let Some(remote_bin) = &remote_bin {
                check_remote_bin(remote_bin)
                    .map_err(|error| Hinted::error(error.to_string(), "give a plain path"))?;
            }
            if workspace.config.remotes.contains_key(&name) {
                return Err(Hinted::error(
                    format!("there is already a remote named '{name}'"),
                    format!("remove it first with `tidepack remote remove {name}`"),
                ));
            }
            config::add_remote(
                &file,
                context.paths.state_dir(),
                &name,
                &parsed.to_string(),
                remote_bin.as_deref(),
            )?;
            out.line(format!("added remote {name}: {parsed}"));
            let saved =
                super::snapshots::save_settings_edit(context, &format!("add remote {name}"));
            report_settings_snapshot(out, saved);
            out.json(&json!({
                "name": name,
                "url": parsed.to_string(),
                "snapshot": saved.map(|id| id.to_string()),
            }));
        }
        RemoteCommand::List => {
            let mut list = Vec::new();
            for (name, section) in &workspace.config.remotes {
                out.line(format!("{name}\t{}", section.url));
                list.push(json!({
                    "name": name,
                    "url": section.url,
                    "remote_bin": section.remote_bin,
                }));
            }
            if list.is_empty() {
                out.line(
                    "no remotes yet. Add a machine with `tidepack pair <name> --ssh <host>`, or a bucket or folder with `tidepack remote add <name> <url>`",
                );
            }
            out.json(&json!({ "remotes": list }));
        }
        RemoteCommand::Remove { name } => {
            if !workspace.config.remotes.contains_key(&name) {
                return Err(no_such_remote(&name));
            }
            config::remove_remote(&file, context.paths.state_dir(), &name)?;
            out.line(format!("removed remote {name}"));
            let saved =
                super::snapshots::save_settings_edit(context, &format!("remove remote {name}"));
            report_settings_snapshot(out, saved);
            out.json(&json!({ "removed": name, "snapshot": saved.map(|id| id.to_string()) }));
        }
    }
    Ok(())
}

/// Say which snapshot saved a settings edit, when one did.
pub(crate) fn report_settings_snapshot(out: &output::Out, saved: Option<ObjectId>) {
    if let Some(id) = saved {
        out.line(format!(
            "saved the change to {CONFIG_FILE} as snapshot {}",
            output::short(&id)
        ));
    }
}

pub(crate) fn check_remote_name(name: &str) -> Result<()> {
    let valid = (1..=32).contains(&name.len())
        && name
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if valid {
        Ok(())
    } else {
        Err(Hinted::error(
            format!("'{name}' can't name a remote"),
            "use up to 32 letters, digits, '-' and '_', starting with a letter or digit",
        ))
    }
}

fn no_such_remote(name: &str) -> anyhow::Error {
    Hinted::error(
        format!("there is no remote named '{name}'"),
        "list them with `tidepack remote list`",
    )
    .because("no_remote")
}

/// The remote a command names, or the only one there is.
pub(crate) fn pick_remote(
    remotes: &std::collections::BTreeMap<String, RemoteSection>,
    name: Option<&str>,
) -> Result<(String, RemoteSection)> {
    if let Some(name) = name {
        return remotes
            .get(name)
            .map(|section| (name.to_owned(), section.clone()))
            .ok_or_else(|| no_such_remote(name));
    }
    let mut all = remotes.iter();
    match (all.next(), all.next()) {
        (Some((name, section)), None) => Ok((name.clone(), section.clone())),
        (None, _) => Err(Hinted::error(
            "this workspace has no remotes",
            "add a machine with `tidepack pair <name> --ssh <host>`, or a bucket or folder with `tidepack remote add <name> <url>`",
        )
        .because("no_remote")),
        (Some(_), Some(_)) => Err(Hinted::error(
            "this workspace has several remotes; say which",
            "list them with `tidepack remote list`",
        )
        .because("several_remotes")),
    }
}

/// Everything push and pull need: the open workspace, the remote, the ref.
pub(crate) struct Session {
    pub(crate) opened: crate::context::Opened,
    pub(crate) url: RemoteUrl,
    pub(crate) remote: Arc<dyn Remote>,
    pub(crate) remote_name: String,
    pub(crate) ref_name: RefName,
    pub(crate) secrets_allow: Vec<String>,
}

pub(crate) fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")
}

pub(crate) fn start(context: &Context, args: &SyncArgs) -> Result<Session> {
    let workspace = config::discover(&context.start_dir()?)?;
    let (remote_name, _section) = pick_remote(&workspace.config.remotes, args.remote.as_deref())?;
    let opened = context.open()?;
    let ref_name = match &args.ref_name {
        Some(text) => RefName::parse(text).map_err(|error| {
            Hinted::error(
                format!("'{text}' is not a ref name: {error}"),
                "use lower-case letters, digits, '.', '_', '-' and '/'",
            )
        })?,
        None => opened.checkout.ref_name.clone(),
    };
    let (url, remote) = remote_for(
        context,
        &workspace,
        &remote_name,
        opened.engine.store().crypto().clone(),
    )?;
    Ok(Session {
        opened,
        url,
        remote,
        remote_name,
        ref_name,
        secrets_allow: workspace.config.secrets.allow.clone(),
    })
}

/// Connect to the named configured remote. Callers pass an explicit name;
/// the only-remote fall-back lives in `pick_remote`, used by sync entry
/// points, never by inspection commands.
pub(crate) fn remote_for(
    _context: &Context,
    workspace: &config::Workspace,
    name: &str,
    crypto: Arc<RepoCrypto>,
) -> Result<(RemoteUrl, Arc<dyn Remote>)> {
    let section = workspace
        .config
        .remotes
        .get(name)
        .ok_or_else(|| no_such_remote(name))?;
    let url = RemoteUrl::parse(&section.url).map_err(|error| {
        Hinted::error(
            format!("remote {name}: {error}"),
            format!("fix its url in {CONFIG_FILE}, or remove and add it again"),
        )
    })?;
    let remote = connect_url(_context, &url, crypto, section.remote_bin.clone())?;
    Ok((url, remote))
}

/// Connect to an already-parsed remote URL (used by `remote_for` and by
/// operation refresh, which follows the record's own endpoint).
pub(crate) fn connect_url(
    _context: &Context,
    url: &RemoteUrl,
    crypto: Arc<RepoCrypto>,
    remote_bin: Option<String>,
) -> Result<Arc<dyn Remote>> {
    let options = ConnectOptions {
        ssh_command: std::env::var("TIDEPACK_SSH_COMMAND")
            .ok()
            .filter(|value| !value.trim().is_empty()),
        remote_bin,
        local_bin: Some(std::env::current_exe().context("cannot find this tidepack binary")?),
        crypto: Some(crypto),
    };
    Ok(connect(url, &options)?)
}

/// Scan what this push would send, against what the remote last had.
/// Allowed findings are noted; blocked ones stop the push (exit 5) with
/// redacted output only. Returns the outcome for the success report.
pub fn scan_before_push(
    store: &tidepack_store::Store,
    remote_key: &str,
    ref_name: &RefName,
    allow_patterns: &[String],
    out: &crate::output::Out,
) -> Result<(tidepack_scan::ScanOutcome, Option<ObjectId>)> {
    let seen = tidepack_transport::index::seen_remote_ref(store, remote_key, ref_name)?;
    scan_line(
        store,
        ref_name,
        seen.map(|seen| seen.snapshot),
        allow_patterns,
        "push",
        out,
    )
}

/// Scan a ref's line back to (not including) `base`, the newest snapshot
/// the other side already has, or to the beginning. `what` names the
/// command a finding stops.
pub fn scan_line(
    store: &tidepack_store::Store,
    name: &RefName,
    base: Option<ObjectId>,
    allow_patterns: &[String],
    what: &str,
    out: &crate::output::Out,
) -> Result<(tidepack_scan::ScanOutcome, Option<ObjectId>)> {
    let allow = AllowList::new(allow_patterns).map_err(|error| {
        Hinted::error(
            error.to_string(),
            "fix the glob in --allow-secret or [secrets] allow",
        )
    })?;
    let local = store.db().read_ref(name, store.crypto())?;
    let Some(local) = local else {
        return Err(tidepack_transport::SyncError::NoLocalRef {
            name: name.to_string(),
        }
        .into());
    };
    let scanned_head = local.snapshot;
    let chain =
        tidepack_transport::walk::chain_until(store, local.snapshot, |id| Ok(Some(id) == base))?;
    let base = match base {
        Some(id) if store.db().snapshot_row(&id)?.is_some() => Some(id),
        _ => None,
    };
    let outcome = scan_snapshots(store, base, &chain, &allow)?;
    for finding in &outcome.allowed {
        out.warn(format!(
            "{} allowed by the secret allow list",
            finding.line_text()
        ));
    }
    if outcome.is_blocked() {
        if out.json {
            out.json(&json!({
                "blocked": true,
                "findings": outcome.blocked.iter().map(finding_json).collect::<Vec<_>>(),
                "allowed_secrets": outcome.allowed.iter().map(finding_json).collect::<Vec<_>>(),
            }));
        }
        let mut message = format!(
            "{what} blocked: {} possible secret{} in files about to leave this machine",
            outcome.blocked.len(),
            plural(outcome.blocked.len())
        );
        for finding in &outcome.blocked {
            message.push_str(&format!("\n  {}", finding.line_text()));
        }
        let mut paths: Vec<&[u8]> = Vec::new();
        for finding in &outcome.blocked {
            if !paths.contains(&finding.path.as_slice()) {
                paths.push(&finding.path);
            }
        }
        let allows: Vec<String> = paths
            .iter()
            .map(|path| {
                format!(
                    "--allow-secret '{}'",
                    output::path(path).replace('\'', "'\\''")
                )
            })
            .collect();
        return Err(Hinted::blocked(
            message,
            format!(
                "remove them and snap again, or allow with {} (a path glob allows every secret at that path; a finding fingerprint from --json allows only that exact finding)",
                allows.join(" ")
            ),
        ));
    }
    Ok((outcome, Some(scanned_head)))
}

fn finding_json(finding: &Finding) -> serde_json::Value {
    let mut entry = output::path_json(&finding.path);
    entry["line"] = json!(finding.line);
    entry["rule"] = json!(finding.rule);
    entry["preview"] = json!(finding.preview);
    entry["length"] = json!(finding.len);
    entry["fingerprint"] = json!(finding.fingerprint);
    entry
}

pub fn push_command(context: &Context, args: PushArgs) -> Result<()> {
    let runtime = runtime()?;
    let _entered = runtime.enter();
    let sync_args = SyncArgs {
        remote: args.remote,
        ref_name: args.ref_name,
    };
    let session = start(context, &sync_args)?;
    // The secret scan runs before a single pack is sent.
    let mut allow = session.secrets_allow.clone();
    allow.extend(args.allow_secret.iter().cloned());
    let (scan, scanned_head) = scan_before_push(
        session.opened.engine.store(),
        &session.url.to_string(),
        &session.ref_name,
        &allow,
        &context.out,
    )?;
    let engine = &session.opened.engine;
    // Keyed by the URL, so a renamed remote keeps what was seen of it.
    let key = session.url.to_string();
    let target = SyncTarget {
        remote_name: &key,
        ref_name: &session.ref_name,
        machine_id: &engine.machine().id,
        machine_name: &engine.machine().name,
    };
    let result = runtime.block_on(async {
        let result = push(
            engine.store(),
            session.remote.clone(),
            &target,
            PushOptions {
                expected_head: scanned_head,
                ..PushOptions::default()
            },
        )
        .await;
        let _ = session.remote.close().await;
        result
    });
    let report = result?;
    let out = &context.out;
    let name = session.ref_name.as_str();
    if report.up_to_date {
        out.line(format!("{} already has {name}", session.remote_name));
    } else {
        out.line(format!(
            "pushed {name} to {}: {} snapshot{}, {} sent in {} pack{} ({} objects)",
            session.remote_name,
            report.snapshots,
            plural(report.snapshots),
            output::bytes(report.bytes_sent),
            report.packs_sent,
            plural(report.packs_sent),
            report.objects_sent,
        ));
    }
    out.json(&json!({
        "remote": session.remote_name,
        "url": key,
        "ref": name,
        "snapshot": report.snapshot.map(|id| id.to_string()),
        "up_to_date": report.up_to_date,
        "version": report.version,
        "snapshots": report.snapshots,
        "packs_sent": report.packs_sent,
        "whole_packs": report.whole_packs,
        "objects_sent": report.objects_sent,
        "bytes_sent": report.bytes_sent,
        "trees_visited": report.trees_visited,
        "allowed_secrets": scan.allowed.iter().map(finding_json).collect::<Vec<_>>(),
    }));
    Ok(())
}

pub fn pull_command(context: &Context, args: SyncArgs) -> Result<()> {
    let runtime = runtime()?;
    let _entered = runtime.enter();
    let session = start(context, &args)?;
    let engine = &session.opened.engine;
    let key = session.url.to_string();
    let target = SyncTarget {
        remote_name: &key,
        ref_name: &session.ref_name,
        machine_id: &engine.machine().id,
        machine_name: &engine.machine().name,
    };
    let result = runtime.block_on(async {
        let result = pull(engine.store(), session.remote.as_ref(), &target).await;
        let _ = session.remote.close().await;
        result
    });
    let report = result?;
    let out = &context.out;
    let name = session.ref_name.as_str();
    let short = output::short(&report.snapshot);
    let (outcome, side_ref) = match &report.outcome {
        PullOutcome::UpToDate => {
            out.line(format!("{name} is up to date with {}", session.remote_name));
            ("up_to_date", None)
        }
        PullOutcome::Created => {
            out.line(format!(
                "{name} is now {short}, from {}",
                session.remote_name
            ));
            ("created", None)
        }
        PullOutcome::FastForward { from } => {
            out.line(format!(
                "{name} moved from {} to {short}",
                output::short(from)
            ));
            ("fast_forward", None)
        }
        PullOutcome::Diverged { side_ref, local } => {
            out.line(format!(
                "{name} is now {short}, from {}; this machine's {} is kept as {}",
                session.remote_name,
                output::short(local),
                side_ref.as_str()
            ));
            ("diverged", Some(side_ref.as_str().to_owned()))
        }
    };
    if report.outcome != PullOutcome::UpToDate {
        out.line(format!(
            "fetched {} snapshot{}, {} ({} objects); the folder is unchanged: `tidepack restore {name}` to use it",
            report.snapshots,
            plural(report.snapshots),
            output::bytes(report.bytes_fetched),
            report.objects_fetched
        ));
    }
    out.json(&json!({
        "remote": session.remote_name,
        "url": key,
        "ref": name,
        "snapshot": report.snapshot.to_string(),
        "outcome": outcome,
        "side_ref": side_ref,
        "snapshots": report.snapshots,
        "objects_fetched": report.objects_fetched,
        "bytes_fetched": report.bytes_fetched,
    }));
    Ok(())
}

/// `tidepack take`: claim the ref on the remote for this machine.
pub fn take_command(context: &Context, args: TakeArgs) -> Result<()> {
    let runtime = runtime()?;
    let _entered = runtime.enter();
    let sync_args = SyncArgs {
        remote: args.remote,
        ref_name: args.ref_name,
    };
    let session = start(context, &sync_args)?;
    let engine = &session.opened.engine;
    let key = session.url.to_string();
    let target = SyncTarget {
        remote_name: &key,
        ref_name: &session.ref_name,
        machine_id: &engine.machine().id,
        machine_name: &engine.machine().name,
    };
    let result = runtime.block_on(async {
        let result = change_owner(
            engine.store(),
            session.remote.as_ref(),
            &target,
            OwnerChange::Claim {
                lease_ms: DEFAULT_LEASE_MS,
            },
            args.force,
            None,
        )
        .await;
        let _ = session.remote.close().await;
        result
    });
    let report = result?;
    let out = &context.out;
    let name = session.ref_name.as_str();
    match report.previous_owner_name.as_deref() {
        Some(previous) if previous != engine.machine().name => out.line(format!(
            "took {name} on {} from {}; its later pushes go to a side ref",
            session.remote_name,
            output::path(previous.as_bytes())
        )),
        _ => out.line(format!(
            "this machine now owns {name} on {}",
            session.remote_name
        )),
    }
    out.json(&json!({
        "remote": session.remote_name,
        "url": key,
        "ref": name,
        "snapshot": report.state.snapshot.to_string(),
        "version": report.state.version,
        "fence": report.state.fence,
        "owner_name": report.state.owner_name,
        "previous_owner_name": report.previous_owner_name,
    }));
    Ok(())
}

/// `tidepack refs`: every ref with its owner, on a remote or here;
/// `tidepack refs delete <name>`: remove one local ref.
pub fn refs_command(context: &Context, args: RefsArgs) -> Result<()> {
    let out = &context.out;
    if args.remote.as_deref() == Some("delete") {
        let Some(name_text) = args.name else {
            return Err(Hinted::error(
                "`refs delete` needs the ref's name".to_owned(),
                "usage: tidepack refs delete <name> (list them with tidepack refs)",
            ));
        };
        let name = RefName::parse(&name_text).map_err(|error| {
            Hinted::error(
                format!("'{name_text}' is not a ref name: {error}"),
                "list refs with tidepack refs",
            )
        })?;
        let opened = context.open()?;
        if opened.checkout.ref_name == name {
            return Err(Hinted::error(
                format!("cannot delete {name}: this workspace is on it"),
                "run refs delete from a workspace on another ref; its snapshots stay until gc",
            ));
        }
        let store = opened.engine.store();
        if !store.delete_ref(&name)? {
            return Err(Hinted::error(
                format!("no ref named {name} in this store"),
                "list refs with tidepack refs",
            ));
        }
        out.line(format!(
            "deleted ref {name}; snapshots it pointed at stay until gc forgets them"
        ));
        out.json(&json!({ "deleted": name.as_str() }));
        return Ok(());
    }
    if args.name.is_some() {
        return Err(Hinted::error(
            "refs takes a remote name, or `delete <name>`".to_owned(),
            "usage: tidepack refs [remote], or tidepack refs delete <name>",
        ));
    }
    let Some(remote_name) = args.remote else {
        let opened = context.open()?;
        let store = opened.engine.store();
        let mut refs = store.db().list_refs(store.crypto())?;
        refs.sort_by(|a, b| a.name.cmp(&b.name));
        let mut list = Vec::new();
        for state in &refs {
            out.line(ref_line(state, None));
            list.push(ref_json(state, None));
        }
        out.json(&json!({ "remote": null, "refs": list }));
        return Ok(());
    };
    let runtime = runtime()?;
    let _entered = runtime.enter();
    let session = start(
        context,
        &SyncArgs {
            remote: Some(remote_name),
            ref_name: None,
        },
    )?;
    let key = session.url.to_string();
    let store = session.opened.engine.store();
    let result = runtime.block_on(async {
        let result = list_remote_refs(store, session.remote.as_ref(), &key).await;
        let _ = session.remote.close().await;
        result
    });
    let mut list = Vec::new();
    for listed in result? {
        out.line(ref_line(&listed.state, listed.lease_expires_ms));
        list.push(ref_json(&listed.state, listed.lease_expires_ms));
    }
    out.json(&json!({ "remote": session.remote_name, "url": key, "refs": list }));
    Ok(())
}

fn ref_line(state: &tidepack_store::RefState, lease_expires_ms: Option<u64>) -> String {
    let owner = match (&state.owner, &state.owner_name) {
        (Some(_), name) => {
            let name = name.as_deref().map_or_else(
                || "another machine".to_owned(),
                |name| output::path(name.as_bytes()),
            );
            match lease_expires_ms {
                Some(until) => format!("owned by {name} until {}", output::utc(until)),
                None => format!("owned by {name}"),
            }
        }
        (None, _) if state.fence > 0 => "handed off, not claimed yet".to_owned(),
        (None, _) => "no owner".to_owned(),
    };
    format!(
        "{}\t{}\tversion {}\tfence {}\t{owner}",
        state.name.as_str(),
        output::short(&state.snapshot),
        state.version,
        state.fence
    )
}

fn ref_json(state: &tidepack_store::RefState, lease_expires_ms: Option<u64>) -> serde_json::Value {
    json!({
        "name": state.name.as_str(),
        "snapshot": state.snapshot.to_string(),
        "version": state.version,
        "fence": state.fence,
        "owner": state.owner,
        "owner_name": state.owner_name,
        "lease_expires_ms": lease_expires_ms,
    })
}

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

/// `tidepack serve --stdio`. Loads no key, no identity and no workspace:
/// only the store root and, if it exists, this machine's id.
pub fn serve_command(context: &Context, args: ServeArgs) -> Result<()> {
    if !args.stdio {
        return Err(Hinted::error(
            "serve only speaks over stdin and stdout",
            "run `tidepack serve --stdio`; ssh runs it this way",
        ));
    }
    let root = match &args.root {
        Some(root) => expand_home(root)?,
        None => context.paths.home().to_path_buf(),
    };
    let machine_id = machine_id(context);
    let options = ServeOptions {
        root,
        read_only: args.read_only,
        machine_id,
    };
    let mut input = std::io::stdin().lock();
    let mut output = std::io::BufWriter::new(std::io::stdout().lock());
    match serve(&mut input, &mut output, &options) {
        Ok(()) => Ok(()),
        Err(ServeError::Protocol(message)) => Err(Hinted::error(
            format!("the client broke the protocol: {message}"),
            "the client may be a different tidepack version; upgrade the older side",
        )),
        Err(error) => Err(error.into()),
    }
}

/// This machine's id from `machine.toml`, without creating the file.
fn machine_id(context: &Context) -> Option<String> {
    let text = fs::read_to_string(context.paths.config_dir().join("machine.toml")).ok()?;
    let machine: config::MachineFile = toml::from_str(&text).ok()?;
    Some(machine.id)
}

/// `~` and `~/…` are the home folder; anything else must be absolute.
fn expand_home(root: &str) -> Result<PathBuf> {
    let home = || {
        std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
            Hinted::error(
                format!("--root {root} needs HOME, which is not set"),
                "give an absolute path",
            )
        })
    };
    let path = if root == "~" {
        home()?
    } else if let Some(rest) = root.strip_prefix("~/") {
        home()?.join(rest)
    } else {
        PathBuf::from(root)
    };
    if !path.is_absolute() {
        return Err(Hinted::error(
            format!("--root {root} is not an absolute path"),
            "give an absolute path, or one starting with ~/",
        ));
    }
    Ok(path)
}
