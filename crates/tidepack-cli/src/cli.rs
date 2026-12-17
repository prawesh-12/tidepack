//! The command line: global flags and every subcommand.

use std::path::PathBuf;

use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand};
use tidepack_agents::{AgentKind, SessionChoice};

#[derive(Debug, Parser)]
#[command(
    name = "tidepack",
    version,
    about = "Snapshot, restore and hand off a coding agent's whole workspace",
    long_about = None,
    arg_required_else_help = true,
    after_help = "Examples:
  tidepack init               set up this folder and save the first snapshot
  tidepack undo               go back one turn; run it again to go further
  tidepack fork try-b         make a second copy of the folder for a parallel agent
  tidepack handoff laptop     move this workspace to a machine set up with `tidepack pair`

A <SNAP> is `@` (the newest snapshot), `@-N` (N snapshots before it), \
a ref name such as `main`, or the first 6+ hex digits of a snapshot id.

`tidepack help <command>` shows a command's options.
User guide: https://github.com/prawesh-12/tidepack/blob/main/docs/user-guide.md"
)]
pub struct Cli {
    #[command(flatten)]
    pub global: Global,
    #[command(subcommand)]
    pub command: Command,
}

/// The top-level commands, grouped by what people come to do. A command
/// not named here is listed under "More", so none can go missing.
const GROUPS: &[(&str, &[&str])] = &[
    ("Start", &["init", "status", "ready", "update"]),
    (
        "Undo a bad turn",
        &["undo", "restore", "diff", "log", "show", "snap"],
    ),
    (
        "Parallel agents and other machines",
        &["fork", "pair", "handoff", "resume"],
    ),
    (
        "Remotes",
        &[
            "remote",
            "push",
            "pull",
            "take",
            "refs",
            "operation",
            "serve",
        ],
    ),
    (
        "Keys and upkeep",
        &[
            "key",
            "hooks",
            "verify",
            "doctor",
            "gc",
            "rekey",
            "shell-init",
        ],
    ),
];

impl Cli {
    /// The command line with its help page grouped by task. Parse with
    /// this rather than `Cli::parse`, or `--help` shows one flat list.
    pub fn grouped() -> clap::Command {
        let command = Self::command();
        let row = |sub: &clap::Command| {
            let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
            (sub.get_name().to_owned(), about)
        };
        let mut sections: Vec<(&str, Vec<(String, String)>)> = GROUPS
            .iter()
            .map(|(title, names)| {
                let rows = names
                    .iter()
                    .filter_map(|name| command.find_subcommand(name))
                    .map(row)
                    .collect();
                (*title, rows)
            })
            .collect();
        let more = command
            .get_subcommands()
            .filter(|sub| !sub.is_hide_set())
            .filter(|sub| {
                !GROUPS
                    .iter()
                    .any(|(_, names)| names.contains(&sub.get_name()))
            })
            .map(row)
            .collect();
        sections.push(("More", more));
        let width = sections
            .iter()
            .flat_map(|(_, rows)| rows.iter().map(|(name, _)| name.len()))
            .max()
            .unwrap_or(0);
        let mut groups = String::new();
        for (title, rows) in sections.iter().filter(|(_, rows)| !rows.is_empty()) {
            groups.push_str(&format!("{title}:\n"));
            for (name, about) in rows {
                groups.push_str(&format!("  {name:<width$}  {about}\n"));
            }
            groups.push('\n');
        }
        command.help_template(format!(
            "{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{groups}Options:\n{{options}}{{after-help}}"
        ))
    }
}

#[derive(Debug, Clone, Args)]
pub struct Global {
    /// Run as if started in DIR
    #[arg(short = 'C', value_name = "DIR", global = true)]
    pub dir: Option<PathBuf>,
    /// Open the store with an enrolled recovery key or passphrase from a private file
    #[arg(long, global = true, value_name = "FILE")]
    pub unlock_file: Option<PathBuf>,
    /// Print exactly one JSON object on stdout
    #[arg(long, global = true)]
    pub json: bool,
    /// Print only errors
    #[arg(short, long, global = true)]
    pub quiet: bool,
    /// More log output on stderr (-vv debug, -vvv trace)
    #[arg(short, long, global = true, action = ArgAction::Count)]
    pub verbose: u8,
    /// Never draw progress on stderr
    #[arg(long, global = true)]
    pub no_progress: bool,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Set up this folder: an encrypted store, agent hooks and the first snapshot
    #[command(
        after_help = "Run it at the project root. Running it again only adds what is missing.\n\nExamples:\n  tidepack init               set up and save the first snapshot\n  tidepack init --no-hooks    set up without touching agent settings"
    )]
    Init(InitArgs),
    /// Snapshot the workspace now
    Snap(SnapArgs),
    /// List snapshots, newest first
    Log(LogArgs),
    /// Show one snapshot's details
    Show(ShowArgs),
    /// What changed since the newest snapshot
    Status,
    /// What changed between two snapshots, or a snapshot and the folder
    Diff(DiffArgs),
    /// Put the folder back as a snapshot recorded it (saving it first)
    #[command(
        after_help = "Preview a restore to the snapshot before the latest one:\n  tidepack restore --dry-run @-1"
    )]
    Restore(RestoreArgs),
    /// Go back one saved state: the agent's last turn, or unsaved changes
    #[command(
        after_help = "Examples:\n  tidepack undo --dry-run   show what would change\n  tidepack undo             go back one saved state; run it again to go further\n\nThe folder is saved first, so `tidepack restore <id>` with the printed id undoes the undo."
    )]
    Undo(UndoArgs),
    /// Manage who can open this workspace's store
    #[command(subcommand)]
    Key(KeyCommand),
    /// Check the store for damage; exits 4 if anything is wrong
    Verify(VerifyArgs),
    /// Make a second working copy for a parallel agent, on its own ref
    Fork(ForkArgs),
    /// Check what this machine supports and how Tidepack is set up
    Doctor(DoctorArgs),
    /// Manage the remotes this workspace syncs with
    #[command(subcommand)]
    Remote(RemoteCommand),
    /// Send a ref's snapshots to a remote
    Push(PushArgs),
    /// Fetch a ref's snapshots from a remote (the folder is left as it is)
    Pull(SyncArgs),
    /// Serve this machine's store to one client over stdin and stdout (ssh runs this)
    Serve(ServeArgs),
    /// Make this machine the owner of a ref on a remote
    Take(TakeArgs),
    /// List refs with their owners, or delete one with `refs delete <name>`
    Refs(RefsArgs),
    /// Snapshot, push, and give up ownership of the workspace
    Handoff(HandoffArgs),
    /// Pull a handed-off workspace, claim it, restore it, and continue its agent session
    Resume(ResumeArgs),
    /// Install, remove, or inspect the automatic snapshot hooks
    #[command(subcommand)]
    Hooks(HooksCommand),
    /// Delete what nothing needs, locally or on a remote
    Gc(GcArgs),
    /// Rewrite the kept history under a new master key, revoking the old one
    Rekey(RekeyArgs),
    /// Print shell code defining the `tp` alias when `tp` is still free
    ShellInit(ShellInitArgs),
    /// Show what is saved, sent and still only here (changes nothing)
    Ready(ReadyArgs),
    /// Enroll an SSH host's public key as a reader of this workspace
    Pair(PairArgs),
    /// Inspect one local handoff or resume operation record
    Operation(OperationArgs),
    /// Update Tidepack to the newest release, through Homebrew or Cargo
    Update(UpdateArgs),
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    /// Say how this copy would be updated, and change nothing
    #[arg(long)]
    pub check: bool,
}

#[derive(Debug, Args)]
pub struct OperationArgs {
    /// Show subcommand
    #[command(subcommand)]
    pub command: OperationCommand,
}

#[derive(Debug, Subcommand)]
pub enum OperationCommand {
    /// Show one operation record; --refresh reconciles it with the remote authority
    Show {
        /// The operation id from prepare or resume output
        #[arg(value_parser = operation_id_arg)]
        id: String,
        /// Read the remote authority and reconcile the record
        #[arg(long)]
        refresh: bool,
    },
}

#[derive(Debug, Args)]
pub struct PairArgs {
    /// The remote name to create or verify
    pub name: String,
    /// The compute host: [user@]host[:port], not a URL
    #[arg(long = "ssh", value_name = "HOST", value_parser = pair_ssh_arg)]
    pub ssh: String,
    /// The tidepack binary on the host (default: found on its PATH or in the usual install folders)
    #[arg(long = "remote-bin", value_name = "PATH")]
    pub remote_bin: Option<String>,
    /// Enroll only if the host offers exactly this public recipient
    #[arg(long = "expect-recipient", value_name = "RECIPIENT")]
    pub expect_recipient: Option<String>,
    /// Show the full recipient at the prompt instead of a short form
    #[arg(long = "show-full-recipient")]
    pub show_full_recipient: bool,
}

fn pair_ssh_arg(text: &str) -> Result<String, String> {
    if text.contains("://") {
        return Err("a remote URL is not an ssh host; give [user@]host[:port]".to_string());
    }
    Ok(text.to_string())
}

#[derive(Debug, Args)]
pub struct ReadyArgs {
    /// The configured remote to check (none: local facts only)
    #[arg(value_parser = ready_remote_arg)]
    pub remote: Option<String>,
    /// The ref to check (default: this workspace's)
    #[arg(long = "ref", value_name = "REF")]
    pub ref_name: Option<String>,
    /// List this workspace's session candidates locally (no remote)
    #[arg(long = "list-sessions", conflicts_with_all = ["remote", "ref_name"])]
    pub list_sessions: bool,
    /// Continue a session listing from this cursor
    #[arg(long = "cursor", value_name = "CURSOR", requires = "list_sessions")]
    pub cursor: Option<String>,
}

fn ready_remote_arg(text: &str) -> Result<String, String> {
    if text.contains("://") {
        return Err(
            "a remote URL is not a remote name; add it with `tidepack remote add` first"
                .to_string(),
        );
    }
    Ok(text.to_string())
}

#[derive(Debug, Args)]
pub struct ShellInitArgs {
    /// Shell to target (default: detect from $SHELL)
    #[arg(value_parser = ["bash", "zsh", "fish"])]
    pub shell: Option<String>,
}

#[derive(Debug, Args)]
pub struct GcArgs {
    /// Clean this remote instead of the local store
    #[arg(long, value_name = "NAME")]
    pub remote: Option<String>,
    /// Clean every remote in the config, one after another
    #[arg(long = "all-remotes")]
    pub all_remotes: bool,
    /// Show what would happen, change nothing
    #[arg(long = "dry-run")]
    pub dry_run: bool,
    /// Grace period before deletion (for example 24h, 7d; minimum 1h)
    #[arg(long, value_name = "DURATION")]
    pub grace: Option<String>,
    /// Do not repack partly-dead packs
    #[arg(long = "no-repack")]
    pub no_repack: bool,
    /// Delete this old repository from the named remote, respecting grace and leases
    #[arg(long = "delete-repo", value_name = "ID", conflicts_with = "dry_run")]
    pub delete_repo: Option<String>,
}

#[derive(Debug, Args)]
pub struct RekeyArgs {
    /// Convert a legacy store locally. Copy all retained snapshots, verify,
    /// and switch this checkout. Existing backups stay in the old repository.
    #[arg(long, conflicts_with = "keep")]
    pub upgrade_ids: bool,
    /// New S3 destination for a named remote, e.g. archive=s3://new-bucket/shop
    #[arg(long, value_name = "NAME=URL")]
    pub destination: Vec<String>,
    /// Keep only this recipient (repeatable); default keeps this
    /// machine's key and the config's [encryption] recipients
    #[arg(long, value_name = "RECIPIENT")]
    pub keep: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum HooksCommand {
    /// Snapshot at the end of every agent turn, via the agent's hooks
    Install(HookAgentArgs),
    /// Remove Tidepack's hook handlers, leaving everything else as it was
    Uninstall(HookAgentArgs),
    /// Show, per agent and settings file, whether the hook is installed
    Status,
}

#[derive(Debug, Args)]
pub struct HookAgentArgs {
    /// The agent: claude or codex
    pub agent: String,
    /// Claude: use the shared project settings file instead of the local one
    #[arg(long)]
    pub shared: bool,
    /// Use the agent's user settings file instead of the workspace one
    #[arg(long)]
    pub user: bool,
}

#[derive(Debug, Args)]
pub struct HandoffArgs {
    /// The remote (may be left out if there is only one)
    pub remote: Option<String>,
    /// The ref to hand off (default: this workspace's)
    #[arg(long = "ref", value_name = "REF")]
    pub ref_name: Option<String>,
    /// Message to record with the snapshot
    #[arg(short, long)]
    pub message: Option<String>,
    /// Let a possible secret at this glob through the push (still reported);
    /// also accepts a finding fingerprint from push --json block output
    #[arg(long = "allow-secret", value_name = "GLOB_OR_FINGERPRINT")]
    pub allow_secret: Vec<String>,
    /// The agent whose conversation to continue there (needs --session)
    #[arg(long = "agent", value_name = "AGENT", value_parser = ["claude", "codex"], requires = "session")]
    pub agent: Option<String>,
    /// The exact session id to continue (needs --agent)
    #[arg(long = "session", value_name = "ID", requires = "agent", value_parser = session_id_arg)]
    pub session: Option<String>,
    /// Release the workspace in this machine's own store, for a machine
    /// that resumes from here over SSH. Sends nothing
    #[arg(long = "here", conflicts_with_all = ["remote", "prepare", "apply"])]
    pub here: bool,
    /// Prepare a reviewed handoff without sending anything
    #[arg(long = "prepare", conflicts_with_all = ["apply", "allow_secret"])]
    pub prepare: bool,
    /// Apply a prepared handoff by operation id
    #[arg(
        long = "apply",
        value_name = "OP_ID",
        value_parser = operation_id_arg,
        conflicts_with_all = ["remote", "ref_name", "message", "allow_secret", "agent", "session", "prepare"]
    )]
    pub apply: Option<String>,
}

fn operation_id_arg(text: &str) -> Result<String, String> {
    if crate::state::valid_operation_id(text) {
        Ok(text.to_string())
    } else {
        Err("an operation id is 32 lower-case hex characters".to_string())
    }
}

fn session_id_arg(text: &str) -> Result<String, String> {
    if SessionChoice::new(AgentKind::Claude, text).is_some() {
        Ok(text.to_string())
    } else {
        Err("a session id is 1 to 128 letters, digits, '-' or '_' (full id, no prefix)".to_string())
    }
}

#[derive(Debug, Args)]
pub struct ResumeArgs {
    /// The workspace to resume, by name or repository id prefix
    pub workspace: Option<String>,
    /// Resume from this remote URL (ssh://…, file://…, s3://…)
    #[arg(long, value_name = "URL")]
    pub from: Option<String>,
    /// The folder to restore into
    #[arg(long, value_name = "DIR")]
    pub to: Option<PathBuf>,
    /// The ref to resume (default: main)
    #[arg(long = "ref", value_name = "REF")]
    pub ref_name: Option<String>,
    /// After resuming, replace this process with the agent's resume command
    #[arg(long)]
    pub launch: bool,
    /// Restore the files but do not place agent session files
    #[arg(long, conflicts_with_all = ["agent", "session", "launch"])]
    pub no_sessions: bool,
    /// Claim the ref even from a live owner, and back up conflicting session files
    #[arg(long)]
    pub force: bool,
    /// The agent whose conversation to continue (needs --session)
    #[arg(long = "agent", value_name = "AGENT", value_parser = ["claude", "codex"], requires = "session")]
    pub agent: Option<String>,
    /// The exact session id to continue (needs --agent)
    #[arg(long = "session", value_name = "ID", requires = "agent", value_parser = session_id_arg)]
    pub session: Option<String>,
    /// Refuse unless the pulled snapshot is exactly this id (from reviewed pickup arguments)
    #[arg(long = "expect-snapshot", value_name = "SNAPSHOT_ID", value_parser = expect_snapshot_arg)]
    pub expect_snapshot: Option<String>,
}

fn expect_snapshot_arg(text: &str) -> Result<String, String> {
    let valid = text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if valid {
        Ok(text.to_string())
    } else {
        Err("a snapshot id is 64 lower-case hex characters".to_string())
    }
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Also check how this workspace's named s3:// remote's bucket should
    /// be hardened (versioning and Object Lock)
    #[arg(long, value_name = "NAME")]
    pub remote: Option<String>,
}

#[derive(Debug, Args)]
pub struct TakeArgs {
    /// The remote (may be left out if there is only one)
    pub remote: Option<String>,
    /// The ref to take (default: this workspace's)
    #[arg(long = "ref", value_name = "REF")]
    pub ref_name: Option<String>,
    /// Take it even from an owner whose lease hasn't run out
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct RefsArgs {
    /// The remote to list (default: this store's own refs), or `delete`
    pub remote: Option<String>,
    /// With `delete`: the ref to remove from this store
    pub name: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum RemoteCommand {
    /// Add a remote: ssh://[user@]host[:port][/path], file:///abs/path or s3://bucket/prefix
    Add {
        name: String,
        url: String,
        /// The tidepack binary on the remote machine
        #[arg(long, value_name = "PATH")]
        remote_bin: Option<String>,
    },
    /// List the remotes
    List,
    /// Remove a remote (nothing on it is deleted)
    Remove { name: String },
}

#[derive(Debug, Args)]
pub struct PushArgs {
    /// The remote (may be left out if there is only one)
    pub remote: Option<String>,
    /// The ref to sync (default: this workspace's)
    #[arg(long = "ref", value_name = "REF")]
    pub ref_name: Option<String>,
    /// Let a possible secret at this glob through this push (still reported);
    /// also accepts a finding fingerprint from a blocked push's --json output
    #[arg(long = "allow-secret", value_name = "GLOB_OR_FINGERPRINT")]
    pub allow_secret: Vec<String>,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
    /// The remote (may be left out if there is only one)
    pub remote: Option<String>,
    /// The ref to sync (default: this workspace's)
    #[arg(long = "ref", value_name = "REF")]
    pub ref_name: Option<String>,
}

#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Speak the protocol over stdin and stdout
    #[arg(long)]
    pub stdio: bool,
    /// The store root to serve (default: this machine's)
    #[arg(long, value_name = "PATH")]
    pub root: Option<String>,
    /// Refuse every write: a key that may only pull
    #[arg(long)]
    pub read_only: bool,
}

#[derive(Debug, Args)]
pub struct ForkArgs {
    /// The fork's name; its ref is fork/<name>
    pub name: String,
    /// The snapshot to start from (default: snapshot the folder now)
    pub snap: Option<String>,
    /// The new folder (default: next to the workspace, named <workspace>-<name>)
    #[arg(long, value_name = "DIR")]
    pub to: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// Also re-read every byte: pack hashes and every object
    #[arg(long)]
    pub read_data: bool,
    /// Rebuild the index (meta.db) from the packs first; the old one is kept
    #[arg(long)]
    pub rebuild_index: bool,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Display name (defaults to the folder name)
    #[arg(long)]
    pub name: Option<String>,
    /// Also grant access to a post-quantum age recipient (age1pq1…). Repeat for each recipient
    #[arg(long, value_name = "RECIPIENT")]
    pub recipient: Vec<String>,
    /// Don't add the snapshot hook to Claude Code or Codex settings
    #[arg(long)]
    pub no_hooks: bool,
}

#[derive(Debug, Args)]
pub struct SnapArgs {
    /// Read a Claude or Codex Stop hook from stdin. Use claude or codex. Always exits 0
    #[arg(long, value_name = "AGENT")]
    pub hook: Option<String>,
    /// Message to record with the snapshot
    #[arg(short, long)]
    pub message: Option<String>,
    /// Make a snapshot even if nothing changed
    #[arg(long)]
    pub allow_empty: bool,
    /// Also list what was left out, and why
    #[arg(long)]
    pub show_excluded: bool,
}

#[derive(Debug, Args)]
pub struct LogArgs {
    /// How many snapshots to list
    #[arg(short = 'n', default_value_t = 20)]
    pub count: usize,
    /// Include snapshots from every ref in this store
    #[arg(long)]
    pub all_refs: bool,
}

#[derive(Debug, Args)]
pub struct ShowArgs {
    /// Snapshot to inspect (@ selects the latest)
    #[arg(default_value = "@")]
    pub snap: String,
}

#[derive(Debug, Args)]
pub struct DiffArgs {
    /// Starting snapshot (default: @, the newest)
    pub a: Option<String>,
    /// Snapshot to compare against. Omit to compare with the current folder
    pub b: Option<String>,
    /// Only count changes of each kind
    #[arg(long)]
    pub stat: bool,
    /// Also report files whose only change is their mtime
    #[arg(long)]
    pub mtime: bool,
}

#[derive(Debug, Args)]
pub struct UndoArgs {
    /// Show what would change, and change nothing
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Args)]
pub struct RestoreArgs {
    /// Snapshot ID, ref name, @ for the latest snapshot, or @-N for N snapshots earlier
    pub snap: String,
    /// Delete files snapshots don't track if the restore must remove them
    #[arg(long)]
    pub force: bool,
    /// fsync every file and folder written
    #[arg(long)]
    pub durable: bool,
    /// Show what would change, and change nothing
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, Subcommand)]
pub enum KeyCommand {
    /// Print this machine's public key (an age recipient)
    Show {
        /// Fail instead of creating an identity file if none exists yet
        #[arg(long = "existing-only")]
        existing_only: bool,
    },
    /// Let one more key open the store
    Add(KeyAddArgs),
    /// List the key files and their key types
    List,
    /// Delete a key file (this does not revoke access already gained)
    Remove {
        /// The key id, as `tidepack key list` prints it
        key_id: String,
    },
}

#[derive(Debug, Args)]
#[command(group = clap::ArgGroup::new("kind").required(true).args(["recipient", "recovery", "passphrase"]))]
pub struct KeyAddArgs {
    /// Post-quantum age recipient (age1pq1…) from the other machine's `tidepack key show`
    pub recipient: Option<String>,
    /// Generate a recovery key, shown once
    #[arg(long)]
    pub recovery: bool,
    /// Generate a passphrase, shown once (or read yours with --passphrase-stdin)
    #[arg(long)]
    pub passphrase: bool,
    /// Read the passphrase from stdin instead of generating one
    #[arg(long, requires = "passphrase")]
    pub passphrase_stdin: bool,
}
