//! `tidepack remote`, `push`, `pull` and `serve`.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use serde_json::json;
use tidepack_core::RefName;
use tidepack_transport::url::check_remote_bin;
use tidepack_transport::{
    ConnectOptions, PullOutcome, PushOptions, Remote, RemoteUrl, ServeError, ServeOptions,
    SyncTarget, connect, pull, push, serve,
};

use crate::cli::{RemoteCommand, ServeArgs, SyncArgs};
use crate::config::{self, CONFIG_FILE, RemoteSection};
use crate::context::Context;
use crate::exit::Hinted;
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
                    "write ssh://[user@]host[:port][/path] or file:///abs/path",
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
            config::add_remote(&file, &name, &parsed.to_string(), remote_bin.as_deref())?;
            out.line(format!("added remote {name}: {parsed}"));
            out.json(&json!({ "name": name, "url": parsed.to_string() }));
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
            out.json(&json!({ "remotes": list }));
        }
        RemoteCommand::Remove { name } => {
            if !workspace.config.remotes.contains_key(&name) {
                return Err(no_such_remote(&name));
            }
            config::remove_remote(&file, &name)?;
            out.line(format!("removed remote {name}"));
            out.json(&json!({ "removed": name }));
        }
    }
    Ok(())
}

fn check_remote_name(name: &str) -> Result<()> {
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
}

/// The remote a command names, or the only one there is.
fn pick_remote(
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
            "add one with `tidepack remote add <name> ssh://host`",
        )),
        (Some(_), Some(_)) => Err(Hinted::error(
            "this workspace has several remotes; say which",
            "list them with `tidepack remote list`",
        )),
    }
}

/// Everything push and pull need: the open workspace, the remote, the ref.
struct Session {
    opened: crate::context::Opened,
    url: RemoteUrl,
    remote: Arc<dyn Remote>,
    remote_name: String,
    ref_name: RefName,
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("cannot start the async runtime")
}

fn start(context: &Context, args: &SyncArgs) -> Result<Session> {
    let workspace = config::discover(&context.start_dir()?)?;
    let (remote_name, section) = pick_remote(&workspace.config.remotes, args.remote.as_deref())?;
    let url = RemoteUrl::parse(&section.url).map_err(|error| {
        Hinted::error(
            format!("remote {remote_name}: {error}"),
            format!("fix its url in {CONFIG_FILE}, or remove and add it again"),
        )
    })?;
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
    let options = ConnectOptions {
        ssh_command: std::env::var("TIDEPACK_SSH_COMMAND")
            .ok()
            .filter(|value| !value.trim().is_empty()),
        remote_bin: section.remote_bin.clone(),
        local_bin: Some(std::env::current_exe().context("cannot find this tidepack binary")?),
    };
    let remote = connect(&url, &options)?;
    Ok(Session {
        opened,
        url,
        remote,
        remote_name,
        ref_name,
    })
}

pub fn push_command(context: &Context, args: SyncArgs) -> Result<()> {
    let runtime = runtime()?;
    let _entered = runtime.enter();
    let session = start(context, &args)?;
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
            PushOptions::default(),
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
