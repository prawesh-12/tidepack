//! `tidepack hooks`: install, remove, and inspect the automatic
//! snapshot hooks on Claude Code's `Stop` event and Codex's equivalent,
//! and `tidepack snap --hook`: the silent snapshot the hooks run. The
//! hook always exits 0 and prints nothing on stdout, so it can never
//! block or break the agent.

use std::fs::{self, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde_json::{Map, Value, json};
use tidepack_agents::AgentKind;
use tidepack_engine::{NoProgress, SnapMethod, SnapOptions, SnapOutcome};

use super::snapshots;
use crate::cli::{HookAgentArgs, HooksCommand, SnapArgs};
use crate::config::{self, CONFIG_FILE};
use crate::context::Context;
use crate::exit::Hinted;
use crate::output;

/// Whether a handler command is Tidepack's hook, in either installed
/// form (`tidepack snap --hook …` or a quoted absolute binary path
/// ending in `tidepack`, then `snap --hook`).
fn is_ours(command: &str) -> bool {
    command.contains("snap --hook") && command.contains("tidepack")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookAgent {
    Claude,
    Codex,
}

impl HookAgent {
    fn parse(text: &str) -> Result<Self> {
        match text {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            _ => Err(Hinted::error(
                format!("'{text}' is not an agent Tidepack knows"),
                "use claude or codex",
            )),
        }
    }

    fn kind(self) -> AgentKind {
        match self {
            Self::Claude => AgentKind::Claude,
            Self::Codex => AgentKind::Codex,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone)]
struct HookTarget {
    agent: HookAgent,
    file: PathBuf,
    scope: &'static str,
}

fn target(context: &Context, agent: HookAgent, shared: bool, user: bool) -> Result<HookTarget> {
    match agent {
        HookAgent::Claude => {
            if user {
                return Ok(HookTarget {
                    agent,
                    file: context.paths.claude_config_dir().join("settings.json"),
                    scope: "user",
                });
            }
            let workspace = config::discover(&context.start_dir()?)?;
            if shared {
                Ok(HookTarget {
                    agent,
                    file: workspace.root.join(".claude/settings.json"),
                    scope: "project shared",
                })
            } else {
                Ok(HookTarget {
                    agent,
                    file: workspace.root.join(".claude/settings.local.json"),
                    scope: "project local",
                })
            }
        }
        HookAgent::Codex => {
            if shared {
                return Err(Hinted::error(
                    "--shared is a Claude Code option",
                    "for Codex use the project hooks file by default, or --user",
                ));
            }
            if user {
                return Ok(HookTarget {
                    agent,
                    file: context.paths.codex_home().join("hooks.json"),
                    scope: "user",
                });
            }
            let workspace = config::discover(&context.start_dir()?)?;
            Ok(HookTarget {
                agent,
                file: workspace.root.join(".codex/hooks.json"),
                scope: "project",
            })
        }
    }
}

fn all_targets(context: &Context) -> Vec<HookTarget> {
    let mut out: Vec<HookTarget> = Vec::new();
    if let Ok(start) = context.start_dir()
        && let Ok(workspace) = config::discover(&start)
    {
        out.push(HookTarget {
            agent: HookAgent::Claude,
            file: workspace.root.join(".claude/settings.local.json"),
            scope: "project local",
        });
        out.push(HookTarget {
            agent: HookAgent::Claude,
            file: workspace.root.join(".claude/settings.json"),
            scope: "project shared",
        });
        out.push(HookTarget {
            agent: HookAgent::Codex,
            file: workspace.root.join(".codex/hooks.json"),
            scope: "project",
        });
    }
    out.push(HookTarget {
        agent: HookAgent::Claude,
        file: context.paths.claude_config_dir().join("settings.json"),
        scope: "user",
    });
    out.push(HookTarget {
        agent: HookAgent::Codex,
        file: context.paths.codex_home().join("hooks.json"),
        scope: "user",
    });
    out
}

pub fn run(context: &Context, command: HooksCommand) -> Result<()> {
    match command {
        HooksCommand::Install(args) => install(context, &args),
        HooksCommand::Uninstall(args) => uninstall(context, &args),
        HooksCommand::Status => status(context),
    }
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|folder| folder.join(program))
        .find(|path| path.is_file())
}

/// The command the agent will run, naming this binary by absolute path
/// when `tidepack` is not on the agent's PATH.
fn hook_command(agent: HookAgent) -> Result<String> {
    match find_on_path("tidepack") {
        Some(_) => Ok(format!("tidepack snap --hook {} --quiet", agent.name())),
        None => {
            let exe = std::env::current_exe().context("cannot find this tidepack binary")?;
            Ok(format!(
                "{} snap --hook {} --quiet",
                tidepack_transport::url::shell_quote(&exe.to_string_lossy()),
                agent.name()
            ))
        }
    }
}

fn install(context: &Context, args: &HookAgentArgs) -> Result<()> {
    let agent = HookAgent::parse(&args.agent)?;
    let target = target(context, agent, args.shared, args.user)?;
    let command = hook_command(agent)?;
    let changed = merge_install(&target.file, &command)?;
    let out = &context.out;
    if changed {
        out.line(format!(
            "installed the Tidepack hook for {} in {}",
            agent.name(),
            target.file.display()
        ));
    } else {
        out.line(format!(
            "the Tidepack hook for {} is already installed in {}",
            agent.name(),
            target.file.display()
        ));
    }
    if agent == HookAgent::Codex {
        out.line(
            "Open Codex and run /hooks to review and trust the Tidepack hook; Codex skips untrusted hooks.",
        );
    } else {
        out.line("restart any running Claude Code sessions to pick the hook up");
    }
    out.json(&json!({
        "agent": agent.name(),
        "file": target.file.to_string_lossy(),
        "scope": target.scope,
        "installed": true,
        "changed": changed,
    }));
    Ok(())
}

fn uninstall(context: &Context, args: &HookAgentArgs) -> Result<()> {
    let agent = HookAgent::parse(&args.agent)?;
    let target = target(context, agent, args.shared, args.user)?;
    let changed = merge_uninstall(&target.file)?;
    let out = &context.out;
    if changed {
        out.line(format!(
            "removed the Tidepack hook for {} from {}",
            agent.name(),
            target.file.display()
        ));
    } else {
        out.line(format!(
            "no Tidepack hook for {} in {}",
            agent.name(),
            target.file.display()
        ));
    }
    out.json(&json!({
        "agent": agent.name(),
        "file": target.file.to_string_lossy(),
        "scope": target.scope,
        "installed": false,
        "changed": changed,
    }));
    Ok(())
}

fn status(context: &Context) -> Result<()> {
    let mut rows: Vec<Value> = Vec::new();
    for target in all_targets(context) {
        let state = match read_settings(&target.file) {
            Ok(Some(value)) if contains_ours(&value) => "installed",
            Ok(_) => "not installed",
            Err(_) => "file unreadable",
        };
        context.out.line(format!(
            "{} {}: {} ({})",
            target.agent.name(),
            target.scope,
            state,
            target.file.display()
        ));
        rows.push(json!({
            "agent": target.agent.name(),
            "scope": target.scope,
            "file": target.file.to_string_lossy(),
            "state": state,
        }));
    }
    context.out.json(&json!({ "targets": rows }));
    Ok(())
}

// ---------------------------------------------------------------------
// Merging into the agent's settings files

/// Parse a settings file. `None` when it does not exist; an error naming
/// the file when it is not a JSON object.
fn read_settings(file: &Path) -> Result<Option<Value>> {
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(Hinted::error(
                format!("cannot read {}: {error}", file.display()),
                "fix the file first",
            ));
        }
    };
    let value: Value = serde_json::from_str(&text).map_err(|error| {
        Hinted::error(
            format!("{} is not valid JSON: {error}", file.display()),
            "Tidepack will not overwrite it; fix the file first",
        )
    })?;
    if !value.is_object() {
        return Err(Hinted::error(
            format!("{} is not a JSON object", file.display()),
            "Tidepack will not overwrite it; fix the file first",
        ));
    }
    Ok(Some(value))
}

fn contains_ours(value: &Value) -> bool {
    let Some(groups) = value
        .get("hooks")
        .and_then(|hooks| hooks.get("Stop"))
        .and_then(|stop| stop.as_array())
    else {
        return false;
    };
    groups.iter().any(|group| {
        group
            .get("hooks")
            .and_then(|hooks| hooks.as_array())
            .is_some_and(|handlers| {
                handlers.iter().any(|handler| {
                    handler
                        .get("command")
                        .and_then(|command| command.as_str())
                        .is_some_and(is_ours)
                })
            })
    })
}

fn backup_path(file: &Path) -> PathBuf {
    PathBuf::from(format!("{}.tidepack-bak", file.to_string_lossy()))
}

fn backup_once(file: &Path, original: &[u8]) -> Result<()> {
    let backup = backup_path(file);
    if backup.exists() {
        return Ok(());
    }
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&backup)
        .with_context(|| format!("cannot write {}", backup.display()))?;
    out.write_all(original)
        .with_context(|| format!("cannot write {}", backup.display()))?;
    Ok(())
}

fn write_atomic(file: &Path, text: &str) -> Result<()> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let parent = file.parent().unwrap_or(Path::new("."));
    let temp = parent.join(format!(".hooks-tmp-{}", std::process::id()));
    let mode = fs::metadata(file)
        .map(|meta| meta.permissions().mode() & 0o777)
        .unwrap_or(0o644);
    {
        let mut out = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&temp)
            .with_context(|| format!("cannot write {}", temp.display()))?;
        out.write_all(text.as_bytes())
            .with_context(|| format!("cannot write {}", temp.display()))?;
        out.sync_all()?;
    }
    fs::rename(&temp, file).with_context(|| format!("cannot replace {}", file.display()))?;
    Ok(())
}

fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.push('\n');
    text
}

/// Add Tidepack's Stop handler unless one is already there. Returns
/// whether the file changed.
fn merge_install(file: &Path, command: &str) -> Result<bool> {
    let existing = read_settings(file)?;
    let original = existing
        .as_ref()
        .map(|_| fs::read(file).unwrap_or_default());
    let mut value = existing.unwrap_or_else(|| json!({}));
    if contains_ours(&value) {
        return Ok(false);
    }
    let Value::Object(root) = &mut value else {
        return Ok(false);
    };
    let hooks = root
        .entry("hooks".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    let hooks = hooks.as_object_mut().ok_or_else(|| {
        Hinted::error(
            format!("the hooks setting in {} is not an object", file.display()),
            "Tidepack will not overwrite it; fix the file first",
        )
    })?;
    let stop = hooks
        .entry("Stop".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    let stop = stop.as_array_mut().ok_or_else(|| {
        Hinted::error(
            format!("the hooks.Stop setting in {} is not a list", file.display()),
            "Tidepack will not overwrite it; fix the file first",
        )
    })?;
    stop.push(json!({
        "hooks": [{
            "type": "command",
            "command": command,
            "timeout": 60,
        }],
    }));
    if let Some(original) = original {
        backup_once(file, &original)?;
    }
    write_atomic(file, &pretty(&value))?;
    Ok(true)
}

/// Remove only Tidepack's handlers, cleaning up containers it created.
/// Returns whether the file changed.
fn merge_uninstall(file: &Path) -> Result<bool> {
    let Some(mut value) = read_settings(file)? else {
        return Ok(false);
    };
    if !contains_ours(&value) {
        return Ok(false);
    }
    let original = fs::read(file).unwrap_or_default();
    let Value::Object(root) = &mut value else {
        return Ok(false);
    };
    let mut stop_empty = false;
    if let Some(hooks) = root.get_mut("hooks").and_then(|h| h.as_object_mut()) {
        if let Some(stop) = hooks.get_mut("Stop").and_then(|s| s.as_array_mut()) {
            let mut touched_empty = Vec::new();
            for (at, group) in stop.iter_mut().enumerate() {
                let Some(handlers) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) else {
                    continue;
                };
                let before = handlers.len();
                handlers.retain(|handler| {
                    !handler
                        .get("command")
                        .and_then(|c| c.as_str())
                        .is_some_and(is_ours)
                });
                if handlers.is_empty() && handlers.len() != before {
                    touched_empty.push(at);
                }
            }
            for at in touched_empty.into_iter().rev() {
                stop.remove(at);
            }
            stop_empty = stop.is_empty();
        }
        if stop_empty {
            hooks.remove("Stop");
        }
        if hooks.is_empty() {
            root.remove("hooks");
        }
    }
    backup_once(file, &original)?;
    write_atomic(file, &pretty(&value))?;
    Ok(true)
}

// ---------------------------------------------------------------------
// `snap --hook`

/// Seconds a hook snapshot waits for a busy store before skipping.
const HOOK_LOCK_WAIT: Duration = Duration::from_secs(10);
/// Hook log rotation threshold.
const LOG_ROTATE_AT: u64 = 1024 * 1024;
/// How much of the hook's stdin is read.
const STDIN_CAP: u64 = 1024 * 1024;

fn log_path(context: &Context) -> PathBuf {
    context.paths.state_dir().join("hook.log")
}

fn append_log(context: &Context, line: &str) {
    let dir = context.paths.state_dir();
    if fs::create_dir_all(dir).is_err() {
        return;
    }
    let file = log_path(context);
    if fs::metadata(&file).map(|m| m.len()).unwrap_or(0) >= LOG_ROTATE_AT {
        let rotated = dir.join("hook.log.1");
        let _ = fs::remove_file(&rotated);
        let _ = fs::rename(&file, &rotated);
    }
    if let Ok(mut out) = OpenOptions::new().create(true).append(true).open(&file) {
        let _ = writeln!(
            out,
            "{} {line}",
            output::utc(tidepack_store::store::now_ms())
        );
    }
}

/// The hook entry point: whatever happens, exit 0, nothing on stdout,
/// and one log line in `$TIDEPACK_STATE_DIR/hook.log`.
pub fn hook_snap(context: &Context, args: &SnapArgs) -> Result<()> {
    let agent_text = args.hook.as_deref().unwrap_or_default();
    if let Err(error) = hook_snap_inner(context, agent_text) {
        append_log(context, &format!("error: {error:#}"));
        eprintln!(
            "tidepack: snapshot skipped (see {})",
            log_path(context).display()
        );
    }
    Ok(())
}

fn hook_snap_inner(context: &Context, agent_text: &str) -> Result<()> {
    let agent = HookAgent::parse(agent_text)?;
    let input = read_hook_input();
    let cwd_field = input
        .as_ref()
        .and_then(|value| value.get("cwd"))
        .and_then(|value| value.as_str())
        .map(PathBuf::from);
    let session_id = input
        .as_ref()
        .and_then(|value| value.get("session_id"))
        .and_then(|value| value.as_str())
        .map(str::to_owned);
    let start = match cwd_field {
        Some(dir) => dir,
        None => context.start_dir()?,
    };
    if !has_workspace_above(&start) {
        return Ok(());
    }
    let opened = context.open_at(&start)?;
    // Bound the whole hook by the short lock wait: capture and snap
    // each take the lock, so check once here and skip the turn quickly
    // when another writer holds it.
    let lock_file = opened.engine.store().dirs().lock_file();
    drop(tidepack_store::StoreLock::acquire(
        &lock_file,
        HOOK_LOCK_WAIT,
    )?);
    let started = Instant::now();
    let hint = session_id
        .as_ref()
        .filter(|id| !id.is_empty())
        .map(|id| (agent.kind(), id.clone()));
    let sessions = snapshots::sessions_tree(context, &opened, hint, HOOK_LOCK_WAIT)?;
    let message = match &session_id {
        Some(id) if !id.is_empty() => {
            let short: String = id.chars().take(8).collect();
            format!("turn end ({}, session {short})", agent.name())
        }
        _ => format!("turn end ({})", agent.name()),
    };
    let outcome = opened.engine.snap_with_lock_timeout(
        &opened.checkout,
        SnapOptions {
            message,
            method: SnapMethod::Hook,
            sessions,
            allow_empty: false,
        },
        &NoProgress,
        HOOK_LOCK_WAIT,
    )?;
    let elapsed = started.elapsed().as_millis();
    match outcome {
        SnapOutcome::Created { id, side_ref, .. } => {
            let side = side_ref
                .as_ref()
                .map(|side| format!(" (side ref {})", side.name.as_str()))
                .unwrap_or_default();
            append_log(
                context,
                &format!("snapshot {} in {elapsed}ms{side}", output::short(&id)),
            );
        }
        SnapOutcome::NoChanges { .. } => {
            append_log(context, &format!("no changes in {elapsed}ms"));
        }
        SnapOutcome::RefMoved { .. } => {
            return Err(anyhow::anyhow!(
                "the ref kept moving; this turn's snapshot was skipped"
            ));
        }
    }
    Ok(())
}

/// Whether any folder at or above `start` holds a `.tidepack.toml`.
fn has_workspace_above(start: &Path) -> bool {
    let Ok(canonical) = start.canonicalize() else {
        return false;
    };
    canonical
        .ancestors()
        .any(|folder| folder.join(CONFIG_FILE).is_file())
}

/// The hook's JSON on stdin, at most [`STDIN_CAP`] bytes; `None` when
/// stdin is a terminal or the input does not parse.
fn read_hook_input() -> Option<Value> {
    if std::io::stdin().is_terminal() {
        return None;
    }
    let mut buffer = Vec::new();
    let _ = std::io::stdin()
        .lock()
        .take(STDIN_CAP + 1)
        .read_to_end(&mut buffer);
    buffer.truncate(STDIN_CAP as usize);
    serde_json::from_slice(&buffer).ok()
}
