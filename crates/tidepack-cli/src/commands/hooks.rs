//! `tidepack hooks`: install, remove, and inspect the automatic
//! snapshot hooks on Claude Code's `Stop` event and Codex's equivalent,
//! and `tidepack snap --hook`: the silent snapshot the hooks run. The
//! hook always exits 0 and prints nothing on stdout, so it can never
//! block or break the agent.

use rustix::fs::{AtFlags, Mode, OFlags};
use std::fs::{self, OpenOptions};
use std::io::{IsTerminal, Read, Write};
use std::os::fd::OwnedFd;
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
    let Some((program, agent)) = command.rsplit_once(" snap --hook ") else {
        return false;
    };
    if !matches!(agent, "claude --quiet" | "codex --quiet") {
        return false;
    }
    if program == "tidepack" {
        return true;
    }
    let Some(quoted) = program
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    else {
        return false;
    };
    let decoded = quoted.replace(r"'\''", "'");
    Path::new(&decoded).is_absolute()
        && Path::new(&decoded)
            .file_name()
            .is_some_and(|name| name == "tidepack")
        && tidepack_transport::url::shell_quote(&decoded) == program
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

/// The agents whose Tidepack hook is installed for the workspace here,
/// at project or user scope, by name and in order. Unreadable settings
/// count as not installed.
pub fn installed_agents(context: &Context) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = Vec::new();
    for target in all_targets(context) {
        let name = target.agent.name();
        if !names.contains(&name)
            && matches!(read_settings(&target.file), Ok(Some(value)) if contains_ours(&value))
        {
            names.push(name);
        }
    }
    names
}

pub fn run(context: &Context, command: HooksCommand) -> Result<()> {
    match command {
        HooksCommand::Install(args) => install(context, &args),
        HooksCommand::Uninstall(args) => uninstall(context, &args),
        HooksCommand::Status => status(context),
    }
}

pub(crate) fn find_on_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|folder| folder.join(program))
        .find(|path| {
            path.is_file()
                && rustix::fs::accessat(
                    rustix::fs::CWD,
                    path,
                    rustix::fs::Access::EXEC_OK,
                    rustix::fs::AtFlags::EACCESS,
                )
                .is_ok()
        })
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
                tidepack_transport::url::shell_quote(
                    exe.to_str()
                        .context("hook executable path is not UTF-8; place tidepack on PATH")?
                ),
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

/// What `init` did about one agent's hook.
pub(crate) struct InitHook {
    pub agent: &'static str,
    pub file: PathBuf,
    /// `Err` holds why the hook could not be added; init still succeeds.
    pub result: Result<bool, String>,
}

/// Add the workspace hook for every agent that has been used on this
/// machine, judged by its home folder (`$CLAUDE_CONFIG_DIR`, `$CODEX_HOME`)
/// existing. An agent that never ran has nothing to hook into yet.
pub(crate) fn install_for_used_agents(context: &Context) -> Vec<InitHook> {
    let homes = [
        (HookAgent::Claude, context.paths.claude_config_dir()),
        (HookAgent::Codex, context.paths.codex_home()),
    ];
    homes
        .into_iter()
        .filter(|(_, home)| home.is_dir())
        .filter_map(|(agent, _)| {
            let target = target(context, agent, false, false).ok()?;
            let result = hook_command(agent)
                .and_then(|command| merge_install(&target.file, &command))
                .map_err(|error| format!("{error:#}"));
            Some(InitHook {
                agent: agent.name(),
                file: target.file,
                result,
            })
        })
        .collect()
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
    let mut installed_agents: std::collections::HashSet<&'static str> =
        std::collections::HashSet::new();
    for target in all_targets(context) {
        let state = match read_settings(&target.file) {
            Ok(Some(value)) if contains_ours(&value) => "installed",
            Ok(_) => "not installed",
            Err(_) => "file unreadable",
        };
        if state == "installed" {
            installed_agents.insert(target.agent.name());
        }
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
    let events = recent_events(context, &installed_agents);
    context
        .out
        .json(&json!({ "targets": rows, "recent_events": events }));
    Ok(())
}

/// Latest recorded hook outcomes for the current workspace only.
/// Absent or unreadable evidence yields no events: unknown, never a
/// manufactured status.
fn recent_events(
    context: &Context,
    installed_agents: &std::collections::HashSet<&str>,
) -> Vec<Value> {
    use data_encoding::BASE64;

    let Ok(start) = context.start_dir() else {
        return Vec::new();
    };
    let Ok(workspace) = config::discover(&start) else {
        return Vec::new();
    };
    let (Ok(machine), Ok(repo_id)) = (
        config::read_machine(context.paths.config_dir()),
        workspace.config.repo_id(),
    ) else {
        return Vec::new();
    };
    let root_bytes = workspace.root.as_os_str().as_encoded_bytes();
    let now_ms = tidepack_store::store::now_ms();
    let mut events = Vec::new();
    for agent in ["claude", "codex"] {
        let file = match crate::state::read_hook_health(
            &context.paths,
            &repo_id,
            &machine.id,
            agent,
        ) {
            Ok(Some(file)) => file,
            Ok(None) => continue,
            Err(error) => {
                context.out.warn(format!(
                    "hook health evidence for {agent} could not be read ({error}); treating it as unknown"
                ));
                continue;
            }
        };
        for entry in &file.entries {
            let Ok(decoded) = BASE64.decode(entry.path_b64.as_bytes()) else {
                continue;
            };
            if decoded != root_bytes {
                continue;
            }
            let historical = !installed_agents.contains(agent);
            context
                .out
                .line(event_line(agent, entry, now_ms, historical));
            events.push(json!({
                "agent": agent,
                "checkout": output::path_json(root_bytes),
                "at_ms": entry.at_ms,
                "elapsed_ms": entry.elapsed_ms,
                "outcome": entry.outcome,
                "reason": entry.reason,
                "snapshot": entry.snapshot,
                "historical": historical,
            }));
        }
    }
    events
}

fn event_line(
    agent: &str,
    entry: &crate::state::HookEntry,
    now_ms: u64,
    historical: bool,
) -> String {
    let utc = output::utc(entry.at_ms);
    let (date, time) = utc.split_at(10.min(utc.len()));
    let time = &time[1..time.len().min(6)];
    let delta = now_ms.saturating_sub(entry.at_ms);
    let age = if delta < 60_000 {
        "just now".to_string()
    } else if delta < 3_600_000 {
        format!("{}m ago", delta / 60_000)
    } else if delta < 86_400_000 {
        format!("{}h ago", delta / 3_600_000)
    } else {
        format!("{}d ago", delta / 86_400_000)
    };
    let historical_note = if historical {
        "; agent no longer installed, historical evidence"
    } else {
        ""
    };
    let prefix = format!("{agent}: last observation {date} {time} ({age}){historical_note}");
    match entry.outcome.as_str() {
        "snapshot" => {
            let short: String = entry
                .snapshot
                .as_deref()
                .unwrap_or_default()
                .chars()
                .take(12)
                .collect();
            format!("{prefix} saved snapshot {short} ({} ms)", entry.elapsed_ms)
        }
        "no_changes" => format!("{prefix} no changes ({} ms)", entry.elapsed_ms),
        "ref_moved" => format!("{prefix} skipped (ref kept moving)"),
        "skipped" => {
            let reason = match entry.reason.as_deref() {
                Some("busy") => "store busy",
                _ => "error",
            };
            format!("{prefix} skipped ({reason})")
        }
        other => format!("{prefix} {other} ({} ms)", entry.elapsed_ms),
    }
}

fn record_observation(
    context: &Context,
    opened: &crate::context::Opened,
    agent: HookAgent,
    outcome: &str,
    reason: Option<&str>,
    snapshot: Option<tidepack_core::ObjectId>,
    elapsed_ms: u64,
) {
    use data_encoding::BASE64;

    let store = opened.engine.store();
    let entry = crate::state::HookEntry {
        path_b64: BASE64.encode(opened.checkout.path.as_os_str().as_encoded_bytes()),
        at_ms: tidepack_store::store::now_ms(),
        elapsed_ms,
        outcome: outcome.to_string(),
        reason: reason.map(str::to_string),
        snapshot: snapshot.map(|id| id.to_string()),
    };
    let _ = crate::state::record_hook_observation(
        &context.paths,
        &store.repo_id(),
        &opened.engine.machine().id,
        agent.name(),
        entry,
    );
}

// ---------------------------------------------------------------------
// Merging into the agent's settings files

/// Parse a settings file. `None` when it does not exist; an error naming
/// the file when it is not a JSON object.
fn read_settings(file: &Path) -> Result<Option<Value>> {
    let Some(dir) = settings_dir(file, false)? else {
        return Ok(None);
    };
    let Some((bytes, _)) = settings_bytes(&dir, file)? else {
        return Ok(None);
    };
    parse_settings(file, &bytes).map(Some)
}

fn settings_dir(file: &Path, create: bool) -> Result<Option<OwnedFd>> {
    let parent = file.parent().context("missing settings directory")?;
    let name = file.file_name().context("missing settings filename")?;
    match tidepack_scan::beneath::parent(parent, Path::new(name), create) {
        Ok((dir, _)) => Ok(Some(dir)),
        Err(e) if !create && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot open {}", parent.display())),
    }
}

fn settings_bytes(dir: &OwnedFd, file: &Path) -> Result<Option<(Vec<u8>, Mode)>> {
    let mut opened =
        match tidepack_scan::beneath::regular(dir, file.file_name().context("missing filename")?) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", file.display())),
        };
    let mode = Mode::from_raw_mode(rustix::fs::fstat(&opened)?.st_mode & 0o777);
    let mut bytes = Vec::new();
    opened.read_to_end(&mut bytes)?;
    Ok(Some((bytes, mode)))
}

fn parse_settings(file: &Path, bytes: &[u8]) -> Result<Value> {
    let value: Value = serde_json::from_slice(bytes).map_err(|error| {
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
    Ok(value)
}

fn owned_handler(handler: &Value) -> bool {
    handler.get("type").and_then(Value::as_str) == Some("command")
        && handler
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(is_ours)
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
            .is_some_and(|handlers| handlers.iter().any(owned_handler))
    })
}

fn write_atomic(
    dir: &OwnedFd,
    file: &Path,
    text: &str,
    original: Option<&(Vec<u8>, Mode)>,
) -> Result<()> {
    let name = file.file_name().context("missing settings filename")?;
    if settings_bytes(dir, file)?.as_ref() != original {
        anyhow::bail!("{} changed while updating hooks; retry", file.display());
    }
    let flags = OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    if let Some((bytes, _)) = original {
        let backup = file.with_added_extension("tidepack-bak");
        let backup = backup.file_name().context("missing backup filename")?;
        match rustix::fs::openat(dir, backup, flags, Mode::from_raw_mode(0o600)) {
            Ok(fd) => {
                let mut out = fs::File::from(fd);
                out.write_all(bytes)?;
                out.sync_all()?;
            }
            Err(rustix::io::Errno::EXIST) => (),
            Err(e) => return Err(e.into()),
        }
    }
    for _ in 0..16 {
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(std::io::Error::other)?;
        let temp = format!(".hooks-tmp-{}", hex::encode(random));
        let mode = original.map_or(Mode::RUSR | Mode::WUSR, |(_, mode)| *mode);
        let fd = match rustix::fs::openat(dir, &temp, flags, mode) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::EXIST) => continue,
            Err(e) => return Err(e.into()),
        };
        let publish = || -> Result<()> {
            let mut out = fs::File::from(fd);
            out.write_all(text.as_bytes())?;
            out.sync_all()?;
            if original.is_some() {
                rustix::fs::renameat(dir, &temp, dir, name)?;
            } else {
                rustix::fs::linkat(dir, &temp, dir, name, AtFlags::empty())?;
                rustix::fs::unlinkat(dir, &temp, AtFlags::empty())?;
            }
            rustix::fs::fsync(dir)?;
            Ok(())
        };
        let result = publish();
        if result.is_err() {
            let _ = rustix::fs::unlinkat(dir, &temp, AtFlags::empty());
        }
        return result;
    }
    anyhow::bail!("cannot reserve a settings temporary file")
}

fn pretty(value: &Value) -> String {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.push('\n');
    text
}

/// Add Tidepack's Stop handler unless one is already there. Returns
/// whether the file changed.
fn merge_install(file: &Path, command: &str) -> Result<bool> {
    let dir = settings_dir(file, true)?.context("missing settings directory")?;
    rustix::fs::flock(&dir, rustix::fs::FlockOperation::LockExclusive)?;
    let original = settings_bytes(&dir, file)?;
    let mut value = match &original {
        Some((bytes, _)) => parse_settings(file, bytes)?,
        None => json!({}),
    };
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
    write_atomic(&dir, file, &pretty(&value), original.as_ref())?;
    Ok(true)
}

/// Remove only Tidepack's handlers, cleaning up containers it created.
/// Returns whether the file changed.
fn merge_uninstall(file: &Path) -> Result<bool> {
    let Some(dir) = settings_dir(file, false)? else {
        return Ok(false);
    };
    rustix::fs::flock(&dir, rustix::fs::FlockOperation::LockExclusive)?;
    let Some(original) = settings_bytes(&dir, file)? else {
        return Ok(false);
    };
    let mut value = parse_settings(file, &original.0)?;
    if !contains_ours(&value) {
        return Ok(false);
    }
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
                handlers.retain(|handler| !owned_handler(handler));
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
    write_atomic(&dir, file, &pretty(&value), Some(&original))?;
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
    let started = Instant::now();
    // Bound the whole hook by the short lock wait: capture and snap
    // each take the lock, so check once here and skip the turn quickly
    // when another writer holds it.
    let result = (|| -> Result<SnapOutcome> {
        let lock_file = opened.engine.store().dirs().lock_file();
        drop(tidepack_store::StoreLock::acquire(
            &lock_file,
            HOOK_LOCK_WAIT,
        )?);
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
        Ok(opened.engine.snap_with_lock_timeout(
            &opened.checkout,
            SnapOptions {
                message,
                method: SnapMethod::Hook,
                sessions,
                allow_empty: false,
            },
            &NoProgress,
            HOOK_LOCK_WAIT,
        )?)
    })();
    let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    match result {
        Ok(SnapOutcome::Created { id, side_ref, .. }) => {
            record_observation(context, &opened, agent, "snapshot", None, Some(id), elapsed);
            let side = side_ref
                .as_ref()
                .map(|side| format!(" (side ref {})", side.name.as_str()))
                .unwrap_or_default();
            append_log(
                context,
                &format!("snapshot {} in {elapsed}ms{side}", output::short(&id)),
            );
        }
        Ok(SnapOutcome::NoChanges { .. }) => {
            record_observation(context, &opened, agent, "no_changes", None, None, elapsed);
            append_log(context, &format!("no changes in {elapsed}ms"));
        }
        Ok(SnapOutcome::RefMoved { .. }) => {
            record_observation(context, &opened, agent, "ref_moved", None, None, elapsed);
            return Err(anyhow::anyhow!(
                "the ref kept moving; this turn's snapshot was skipped"
            ));
        }
        Err(error) => {
            let busy = error.chain().any(|cause| {
                matches!(
                    cause.downcast_ref::<tidepack_store::StoreError>(),
                    Some(tidepack_store::StoreError::StoreBusy { .. })
                )
            });
            record_observation(
                context,
                &opened,
                agent,
                "skipped",
                Some(if busy { "busy" } else { "error" }),
                None,
                elapsed,
            );
            return Err(error);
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
