//! `tidepack init`.

use std::fs::OpenOptions;
use std::io::Write;

use anyhow::{Context as _, Result};
use serde_json::json;
use tidepack_chunk::ChunkParams;
use tidepack_core::ObjectId;
use tidepack_engine::{SnapMethod, SnapOptions, SnapOutcome, SnapStats};
use tidepack_store::store::now_ms;
use tidepack_store::{CheckoutRow, CommitRequest, InitParams, Store};

use crate::cli::InitArgs;
use crate::commands::hooks;
use crate::commands::key::parse_recipient;
use crate::commands::snapshots::{report_capture_warnings, sessions_tree};
use crate::config::{CONFIG_FILE, initial_config};
use crate::context::{Context, main_ref};
use crate::exit::{Because as _, Hinted};
use crate::output::{self, StageLines};

pub fn run(context: &Context, args: InitArgs) -> Result<()> {
    let folder = context.start_dir()?;
    let folder = folder
        .canonicalize()
        .with_context(|| format!("cannot open {}", folder.display()))?;
    let config_path = folder.join(CONFIG_FILE);
    if config_path.exists() {
        if args.name.is_some() || !args.recipient.is_empty() {
            return Err(Hinted::error(
                format!(
                    "{} is already a Tidepack workspace; --name and --recipient only apply to a new one",
                    folder.display()
                ),
                "grant access with `tidepack key add <recipient>`; the name is in .tidepack.toml",
            ));
        }
        return run_again(context, &folder, args.no_hooks);
    }

    let identity = context.identity()?;
    let mut recipients: Vec<Box<dyn age::Recipient + Send>> = vec![Box::new(identity.to_public())];
    for text in &args.recipient {
        recipients.push(parse_recipient(text)?);
    }
    let name = args.name.unwrap_or_else(|| {
        folder
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "workspace".to_owned())
    });

    let store = Store::init(
        &context.paths,
        InitParams {
            workspace_name: name.clone(),
            chunk: ChunkParams::default(),
            recipients,
        },
    )
    .context("cannot create the store")?;
    let repo_id = store.repo_id();

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&config_path)
        .with_context(|| format!("cannot write {}", config_path.display()))?;
    file.write_all(initial_config(repo_id, &name, &args.recipient).as_bytes())?;
    file.sync_all()?;

    let checkout_key = folder.as_os_str().as_encoded_bytes().to_vec();
    store.begin_write()?.commit(CommitRequest {
        snapshot: None,
        ref_update: None,
        stat_cache: Vec::new(),
        checkout: Some(CheckoutRow {
            path: checkout_key,
            ref_name: main_ref()?,
            created_at: now_ms(),
        }),
        ..CommitRequest::default()
    })?;

    drop(store);

    // Hooks first, so the files they add are part of the first snapshot
    // and `status` right after init reports nothing.
    let hooks = if args.no_hooks {
        Vec::new()
    } else {
        hooks::install_for_used_agents(context)
    };
    let (snapshot, stats) = first_snapshot(context)?;

    context.out.line(format!(
        "initialized workspace '{name}' (repository {repo_id}, encrypted)"
    ));
    report(
        context,
        &Setup {
            folder: &folder,
            repo_id: &repo_id.to_string(),
            name: &name,
            created: true,
            first: Some((snapshot, stats)),
            head: snapshot,
            hooks: &hooks,
            no_hooks: args.no_hooks,
        },
    );
    Ok(())
}

/// `init` in a folder that is already a workspace: add any missing hook
/// and the first snapshot if there is none, and change nothing else, so
/// running it twice is safe.
fn run_again(context: &Context, folder: &std::path::Path, no_hooks: bool) -> Result<()> {
    let (dirs, repo_id) = context.store_location()?;
    if !dirs.root().exists() {
        // Usually a `.tidepack.toml` that came with a clone.
        return Err(Hinted::error(
            format!(
                "{CONFIG_FILE} here names repository {repo_id}, whose store isn't on this machine"
            ),
            format!(
                "to get its snapshots, run `tidepack resume {repo_id} --from <remote>`; to start a new store here, move {CONFIG_FILE} away and run `tidepack init`"
            ),
        )
        .because("no_store"));
    }
    let (repo_id, name, head) = {
        let opened = context.open()?;
        let name = opened
            .config
            .workspace
            .name
            .clone()
            .or_else(|| {
                folder
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "workspace".to_owned());
        (opened.config.repo_id()?.to_string(), name, opened.head()?)
    };
    let hooks = if no_hooks {
        Vec::new()
    } else {
        hooks::install_for_used_agents(context)
    };
    let (head, first) = match head {
        Some(head) => (head, None),
        None => {
            let (id, stats) = first_snapshot(context)?;
            (id, Some((id, stats)))
        }
    };
    context.out.line(format!(
        "already set up: workspace '{name}' (repository {repo_id})"
    ));
    report(
        context,
        &Setup {
            folder,
            repo_id: &repo_id,
            name: &name,
            created: false,
            first,
            head,
            hooks: &hooks,
            no_hooks,
        },
    );
    Ok(())
}

struct Setup<'a> {
    folder: &'a std::path::Path,
    repo_id: &'a str,
    name: &'a str,
    created: bool,
    /// The first snapshot, when this run took it.
    first: Option<(ObjectId, SnapStats)>,
    head: ObjectId,
    hooks: &'a [hooks::InitHook],
    no_hooks: bool,
}

fn report(context: &Context, setup: &Setup<'_>) {
    let out = &context.out;
    if let Some((snapshot, stats)) = &setup.first {
        out.line(format!(
            "saved the first snapshot {} ({}, {} stored)",
            output::short(snapshot),
            output::counted(stats.files, "file", "files"),
            output::bytes(stats.new_bytes_stored)
        ));
    }
    let mut hook_json = Vec::new();
    for hook in setup.hooks {
        let shown = hook.file.strip_prefix(setup.folder).unwrap_or(&hook.file);
        let file = shown.display();
        match &hook.result {
            Ok(false) => out.line(format!(
                "{}: snapshot after every turn ({file}); already set",
                hook.agent
            )),
            Ok(true) if hook.agent == "codex" => out.line(format!(
                "codex: snapshot after every turn ({file}); open Codex and run /hooks to trust it"
            )),
            Ok(true) => out.line(format!(
                "claude: snapshot after every turn ({file}); restart Claude Code to load it"
            )),
            Err(error) => out.warn(format!(
                "could not add the {} hook: {error}; fix it, then run `tidepack hooks install {}`",
                hook.agent, hook.agent
            )),
        }
        hook_json.push(json!({
            "agent": hook.agent,
            "file": hook.file.to_string_lossy(),
            "installed": hook.result.is_ok(),
            "changed": hook.result.as_ref().is_ok_and(|changed| *changed),
            "error": hook.result.as_ref().err(),
        }));
    }
    if setup.hooks.iter().any(|hook| hook.result.is_ok()) {
        out.line("next: work as usual. `tidepack undo` undoes the last agent turn");
    } else if setup.no_hooks {
        out.line("next: save a snapshot with `tidepack snap` before a change you may want to undo");
    } else {
        out.line(
            "next: Claude Code and Codex haven't run on this machine, so nothing saves snapshots by itself yet. Save one with `tidepack snap`, or run `tidepack init` again after you first use either agent",
        );
    }
    if setup.created {
        out.line(
            "tip: make a recovery key in case this machine is lost: tidepack key add --recovery",
        );
    }
    out.json(&json!({
        "repository": setup.repo_id,
        "name": setup.name,
        "path": setup.folder.display().to_string(),
        "created": setup.created,
        "snapshot": setup.head.to_string(),
        "first_snapshot_taken": setup.first.is_some(),
        "hooks": hook_json,
    }));
}

/// The first snapshot, taken even of an empty folder, so the first agent
/// turn always has a state to go back to.
fn first_snapshot(context: &Context) -> Result<(ObjectId, SnapStats)> {
    let opened = context.open()?;
    let sessions = sessions_tree(
        context,
        &opened,
        None,
        tidepack_store::WriteOptions::default().lock_timeout,
    )?;
    let options = SnapOptions {
        message: "initial snapshot".to_owned(),
        method: SnapMethod::Manual,
        sessions,
        allow_empty: true,
    };
    match opened
        .engine
        .snap(&opened.checkout, options, &StageLines(context.out.progress))?
    {
        SnapOutcome::Created {
            id,
            stats,
            side_ref,
            warnings,
        } => {
            report_capture_warnings(&context.out, &warnings, side_ref.as_ref(), &stats.unstable);
            Ok((id, stats))
        }
        SnapOutcome::NoChanges { .. } | SnapOutcome::RefMoved { .. } => Err(Hinted::conflict(
            "another tidepack process wrote to this new workspace during init",
            "the workspace is set up; run `tidepack snap` to take the first snapshot",
        )),
    }
}
