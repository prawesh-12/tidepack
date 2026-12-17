//! `tidepack doctor`: what this machine supports and how Tidepack is set
//! up, one line per check.

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::json;
use tidepack_store::StoreDirs;

use tidepack_transport::RemoteUrl;

use crate::cli::DoctorArgs;
use crate::commands::key::{key_files, recipient_types};
use crate::config::{self, Workspace};
use crate::context::Context;
use crate::exit::Hinted;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Ok,
    Warn,
    Fail,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

struct Check {
    name: &'static str,
    status: Status,
    detail: String,
    hint: Option<String>,
}

/// Whether an agent hook saves snapshots in the workspace here.
fn hooks_check(context: &Context, in_workspace: bool) -> Check {
    if !in_workspace {
        return check("hooks", Status::Ok, "no workspace here");
    }
    let agents = crate::commands::hooks::installed_agents(context);
    if agents.is_empty() {
        let mut item = check("hooks", Status::Warn, "not installed for this workspace");
        item.hint = Some(
            "run `tidepack init` again, or `tidepack hooks install claude` (or `codex`)".to_owned(),
        );
        return item;
    }
    check(
        "hooks",
        Status::Ok,
        format!("installed for {}", agents.join(", ")),
    )
}

fn check(name: &'static str, status: Status, detail: impl Into<String>) -> Check {
    Check {
        name,
        status,
        detail: detail.into(),
        hint: None,
    }
}

impl Check {
    fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

pub fn run(context: &Context, args: DoctorArgs) -> Result<()> {
    let start = context.start_dir()?;
    let workspace = config::discover(&start).ok();
    let home = context.paths.home().to_path_buf();
    let here = workspace
        .as_ref()
        .map_or_else(|| start.clone(), |found| found.root.clone());

    if let Some(name) = &args.remote {
        // Fail before printing anything when the named remote isn't there.
        bucket_hardening(workspace.as_ref(), name)?;
    }

    let mut checks = vec![
        check(
            "version",
            Status::Ok,
            format!(
                "tidepack {} on {} {}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        ),
        store_space(&home),
        filesystems(&here, &home),
        reflink(&here),
        case_sensitivity(&here),
        identity_file(context.paths.config_dir()),
        store_permissions(context, workspace.as_ref()),
        key_wrapping(context, workspace.as_ref()),
        core_dumps(),
        remotes_check(workspace.as_ref()),
        remote_gc_check(context, workspace.as_ref()),
        on_path("ssh", "ssh", "needed only for ssh:// remotes"),
        agent(
            "claude_code",
            "claude",
            "Claude Code",
            context.paths.claude_config_dir(),
        ),
        agent("codex", "codex", "Codex", context.paths.codex_home()),
        hooks_check(context, workspace.is_some()),
        inotify(),
    ];
    if let Some(name) = &args.remote {
        let hardening = bucket_hardening(workspace.as_ref(), name)?;
        let at = checks.len() - 1;
        checks.insert(at, hardening);
    }

    let out = &context.out;
    for item in &checks {
        out.line(format!(
            "{:<5} {:<18} {}",
            item.status.as_str(),
            item.name,
            item.detail
        ));
        if let Some(hint) = &item.hint {
            out.line(format!("      hint: {hint}"));
        }
    }
    out.json(&json!({
        "checks": checks
            .iter()
            .map(|item| json!({
                "name": item.name,
                "status": item.status.as_str(),
                "detail": item.detail,
                "hint": item.hint,
            }))
            .collect::<Vec<_>>(),
    }));
    let failed = checks
        .iter()
        .filter(|item| item.status == Status::Fail)
        .count();
    if failed > 0 {
        return Err(Hinted::error(
            format!(
                "{} failed",
                crate::output::counted(failed as u64, "check", "checks")
            ),
            "each failing line has a hint",
        ));
    }
    Ok(())
}

/// A remote holds no key, so nothing cleans it unless a client runs
/// gc there. Warn when a remote that holds packs has had no gc recorded
/// in the last 30 days.
fn remote_gc_check(context: &Context, workspace: Option<&Workspace>) -> Check {
    let Some(found) = workspace else {
        return check("remote_gc", Status::Ok, "not in a workspace");
    };
    if found.config.remotes.is_empty() {
        return check("remote_gc", Status::Ok, "no remotes to clean up");
    }
    let dirs = store_dirs(context, Some(found));
    let now = tidepack_store::store::now_ms();
    let mut segments: Vec<String> = Vec::new();
    let mut worst = Status::Ok;
    for (name, section) in &found.config.remotes {
        let url_key = RemoteUrl::parse(&section.url)
            .map(|url| url.to_string())
            .unwrap_or_else(|_| section.url.clone());
        let (packs, last) = match &dirs {
            Some(dirs) => match tidepack_store::MetaDb::open(&dirs.meta_db()) {
                Ok(db) => {
                    // Packs are recorded on the next sync's refresh; a
                    // seen ref for this remote proves it holds packs too.
                    let seen = db.seen_remotes().unwrap_or_default().iter().any(|alias| {
                        alias == &url_key
                            || RemoteUrl::parse(alias).is_ok_and(|u| u.to_string() == url_key)
                    });
                    let packs = db.remote_pack_count(&url_key).unwrap_or(0) + usize::from(seen);
                    let last = db
                        .meta_get(&format!("remote_gc_ms:{name}"))
                        .ok()
                        .flatten()
                        .and_then(|bytes| {
                            String::from_utf8(bytes).ok()?.trim().parse::<u64>().ok()
                        });
                    (packs, last)
                }
                Err(_) => (0, None),
            },
            None => (0, None),
        };
        if packs == 0 {
            segments.push(format!("{name}: nothing stored"));
            continue;
        }
        match last {
            None => {
                worst = Status::Warn;
                segments.push(format!(
                    "{name}: never cleaned up (run `tidepack gc --remote {name}`)"
                ));
            }
            Some(at) if now.saturating_sub(at) > 30 * 86_400_000 => {
                worst = Status::Warn;
                segments.push(format!(
                    "{name}: last cleaned {} ago (run `tidepack gc --remote {name}`)",
                    crate::output::age(at, now)
                ));
            }
            Some(at) => {
                segments.push(format!(
                    "{name}: cleaned {} ago",
                    crate::output::age(at, now)
                ));
            }
        }
    }
    let detail = segments.join("; ");
    if worst == Status::Warn {
        check("remote_gc", worst, detail).hint(
            "remotes cannot clean themselves; `tidepack gc --all-remotes` cleans every remote",
        )
    } else {
        check("remote_gc", worst, detail)
    }
}

fn remotes_check(workspace: Option<&Workspace>) -> Check {
    match workspace {
        Some(found) if !found.config.remotes.is_empty() => {
            let names: Vec<&str> = found.config.remotes.keys().map(String::as_str).collect();
            check(
                "remotes",
                Status::Ok,
                format!("{} configured: {}", names.len(), names.join(", ")),
            )
        }
        _ => check("remotes", Status::Ok, "none configured"),
    }
}

/// What to check on an `s3://` remote's bucket. Tidepack cannot read
/// bucket settings through its object-store client, so the check prints
/// the two `aws` commands a person runs instead of guessing.
fn bucket_hardening(workspace: Option<&Workspace>, name: &str) -> Result<Check> {
    let Some(found) = workspace else {
        return Err(Hinted::error(
            "not a Tidepack workspace (no .tidepack.toml here or above)",
            "run `tidepack doctor --remote <name>` inside the workspace",
        ));
    };
    let Some(section) = found.config.remotes.get(name) else {
        return Err(Hinted::error(
            format!("there is no remote named '{name}'"),
            "list them with `tidepack remote list`",
        ));
    };
    let bucket = match RemoteUrl::parse(&section.url) {
        Ok(RemoteUrl::S3 { bucket, .. }) => bucket,
        _ => {
            return Ok(check(
                "bucket_hardening",
                Status::Ok,
                format!("remote {name} is not an s3:// remote"),
            ));
        }
    };
    Ok(check(
        "bucket_hardening",
        Status::Warn,
        format!(
            "check bucket {bucket}: aws s3api get-bucket-versioning --bucket {bucket}; \
             aws s3api get-object-lock-configuration --bucket {bucket}"
        ),
    )
    .hint("turn versioning on and Object Lock (governance) with a retention of at least the gc grace period (24 h), so stolen credentials cannot erase history; MFA on accounts that can change retention"))
}

/// The path itself, or its nearest folder that exists.
fn existing(path: &Path) -> PathBuf {
    path.ancestors()
        .find(|folder| folder.exists())
        .unwrap_or(Path::new("/"))
        .to_path_buf()
}

fn store_space(home: &Path) -> Check {
    let at = existing(home);
    let writable = rustix::fs::access(&at, rustix::fs::Access::WRITE_OK).is_ok();
    let free = rustix::fs::statvfs(&at)
        .map(|stats| stats.f_bavail.saturating_mul(stats.f_frsize))
        .unwrap_or(0);
    let detail = format!("{} ({} free)", home.display(), crate::output::bytes(free));
    if !writable {
        check("store_space", Status::Fail, detail).hint(format!(
            "make {} writable, or set TIDEPACK_HOME",
            at.display()
        ))
    } else if free < 1 << 30 {
        check("store_space", Status::Warn, detail).hint("less than 1 GiB free for snapshots")
    } else {
        check("store_space", Status::Ok, detail)
    }
}

#[cfg(target_os = "linux")]
fn fs_type(path: &Path) -> String {
    let Ok(stats) = rustix::fs::statfs(existing(path)) else {
        return "unknown".to_owned();
    };
    #[expect(
        clippy::unnecessary_cast,
        reason = "f_type's width differs between targets"
    )]
    let magic = stats.f_type as i64 as u32;
    match magic {
        0xEF53 => "ext4",
        0x9123_683E => "btrfs",
        0x5846_5342 => "xfs",
        0xCA45_1A4E => "bcachefs",
        0x2FC1_2FC1 => "zfs",
        0xF2F5_2010 => "f2fs",
        0x0102_1994 => "tmpfs",
        0x794C_7630 => "overlayfs",
        0x6969 => "nfs",
        0xFF53_4D42 | 0xFE53_4D42 => "smb",
        0x6573_5546 => "fuse",
        _ => return format!("unknown ({magic:#x})"),
    }
    .to_owned()
}

#[cfg(not(target_os = "linux"))]
fn fs_type(_path: &Path) -> String {
    "not checked on this OS".to_owned()
}

fn filesystems(workspace: &Path, home: &Path) -> Check {
    let (here, store) = (fs_type(workspace), fs_type(home));
    let detail = format!("workspace on {here}, store on {store}");
    if matches!(store.as_str(), "nfs" | "smb" | "fuse") {
        check("filesystems", Status::Warn, detail)
            .hint("SQLite's locking is unreliable on network filesystems; keep TIDEPACK_HOME on a local disk")
    } else {
        check("filesystems", Status::Ok, detail)
    }
}

/// A probe file name no user would have.
fn probe_name(tag: &str) -> String {
    let mut random = [0u8; 4];
    let _ = getrandom::fill(&mut random);
    format!(".tidepack-doctor-{tag}-{}", hex::encode(random))
}

#[cfg(target_os = "linux")]
fn reflink(workspace: &Path) -> Check {
    let sibling = workspace.parent().unwrap_or(workspace);
    let from = workspace.join(probe_name("src"));
    let to = sibling.join(probe_name("dst"));
    let result = (|| -> std::io::Result<()> {
        fs::write(&from, b"probe")?;
        let source = fs::File::open(&from)?;
        let target = fs::File::create(&to)?;
        rustix::fs::ioctl_ficlone(&target, &source)?;
        Ok(())
    })();
    let _ = fs::remove_file(&from);
    let _ = fs::remove_file(&to);
    match result {
        Ok(()) => check("reflink", Status::Ok, "supported next to the workspace: forks share disk blocks"),
        Err(_) => check("reflink", Status::Warn, "not supported next to the workspace: forks copy files")
            .hint("btrfs, XFS (reflink=1) and bcachefs can clone files; ext4 can't, and neither can two different filesystems"),
    }
}

#[cfg(not(target_os = "linux"))]
fn reflink(_workspace: &Path) -> Check {
    check(
        "reflink",
        Status::Ok,
        "not checked on this OS: forks copy files",
    )
}

fn case_sensitivity(workspace: &Path) -> Check {
    let lower = workspace.join(probe_name("case"));
    let upper = workspace.join(
        lower
            .file_name()
            .map(|name| name.to_string_lossy().to_uppercase())
            .unwrap_or_default(),
    );
    if fs::write(&lower, b"probe").is_err() {
        return check(
            "case_sensitivity",
            Status::Warn,
            "could not probe (folder not writable)",
        );
    }
    let folds = upper.exists();
    let _ = fs::remove_file(&lower);
    if folds {
        check("case_sensitivity", Status::Warn, "case-insensitive")
            .hint("snapshots with names that differ only by case can't be restored here")
    } else {
        check("case_sensitivity", Status::Ok, "case-sensitive")
    }
}

fn identity_file(config_dir: &Path) -> Check {
    let path = config_dir.join("identity.txt");
    let shown = path.display().to_string();
    match fs::symlink_metadata(&path) {
        Err(_) => check(
            "identity_file",
            Status::Warn,
            format!("{shown} not created yet"),
        )
        .hint("`tidepack init` or `tidepack key show` creates it"),
        Ok(meta) if meta.file_type().is_symlink() => check(
            "identity_file",
            Status::Fail,
            format!("{shown} is a symlink"),
        )
        .hint("replace it with the real file, mode 0600"),
        Ok(meta) if meta.permissions().mode() & 0o077 != 0 => check(
            "identity_file",
            Status::Fail,
            format!("{shown} has mode {:o}", meta.permissions().mode() & 0o777),
        )
        .hint(format!("chmod 600 {shown}")),
        Ok(_) => check("identity_file", Status::Ok, format!("{shown}, mode 600")),
    }
}

fn store_dirs(context: &Context, workspace: Option<&Workspace>) -> Option<StoreDirs> {
    let repo_id = workspace?.config.repo_id().ok()?;
    let dirs = StoreDirs::new(&context.paths, repo_id);
    dirs.root().is_dir().then_some(dirs)
}

fn store_permissions(context: &Context, workspace: Option<&Workspace>) -> Check {
    let Some(dirs) = store_dirs(context, workspace) else {
        return check("store_permissions", Status::Ok, "no store for this folder");
    };
    match dirs.check_private() {
        Ok(()) => check("store_permissions", Status::Ok, "folders 0700, files 0600"),
        Err(error) => check("store_permissions", Status::Fail, error.to_string())
            .hint(format!("chmod -R go-rwx {}", dirs.root().display())),
    }
}

fn key_wrapping(context: &Context, workspace: Option<&Workspace>) -> Check {
    let Some(dirs) = store_dirs(context, workspace) else {
        return check("key_wrapping", Status::Ok, "no store for this folder");
    };
    let Ok(files) = key_files(&dirs.keys()) else {
        return check("key_wrapping", Status::Fail, "the key folder can't be read");
    };
    let types: Vec<Vec<String>> = files
        .iter()
        .filter_map(|(_, path)| recipient_types(path).ok())
        .collect();
    let classic = types
        .iter()
        .filter(|kinds| kinds.iter().any(|kind| kind == "x25519"))
        .count();
    let backup = types
        .iter()
        .any(|kinds| kinds.iter().any(|kind| kind == "passphrase"));
    let detail = format!(
        "{}, {} classic X25519",
        crate::output::counted(files.len() as u64, "key file", "key files"),
        classic
    );
    if classic > 0 {
        check("key_wrapping", Status::Warn, detail)
            .hint("X25519 isn't post-quantum; add a post-quantum key and remove the classic one")
    } else if !backup {
        check(
            "key_wrapping",
            Status::Warn,
            format!("{detail}, no recovery key"),
        )
        .hint("if this machine is lost, so is the store: `tidepack key add --recovery`")
    } else {
        check(
            "key_wrapping",
            Status::Ok,
            format!("{detail}, recovery or passphrase key present"),
        )
    }
}

fn core_dumps() -> Check {
    let limit = rustix::process::getrlimit(rustix::process::Resource::Core);
    if limit.current == Some(0) {
        check("core_dumps", Status::Ok, "disabled while keys are loaded")
    } else {
        check("core_dumps", Status::Warn, "could not be disabled")
            .hint("a crash could write keys to a core file; check `ulimit -c`")
    }
}

fn find_on_path(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|folder| folder.join(program))
        .find(|path| path.is_file())
}

fn on_path(name: &'static str, program: &str, why: &str) -> Check {
    match find_on_path(program) {
        Some(path) => check(name, Status::Ok, path.display().to_string()),
        None => check(name, Status::Warn, format!("{program} not found")).hint(why),
    }
}

/// `<program> --version`, given at most five seconds.
fn version_of(path: &Path) -> Option<String> {
    let mut child = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        if child.try_wait().ok()?.is_some() {
            break;
        }
        if started.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    text.lines().next().map(|line| line.trim().to_owned())
}

fn agent(name: &'static str, program: &str, label: &str, home: &Path) -> Check {
    let has_home = home.is_dir();
    match find_on_path(program) {
        Some(path) => {
            let version = version_of(&path).unwrap_or_else(|| "version unknown".to_owned());
            let home_note = if has_home {
                ""
            } else {
                ", no config folder yet"
            };
            check(name, Status::Ok, format!("{label} {version}{home_note}"))
        }
        None if has_home => check(
            name,
            Status::Warn,
            format!("{} exists but `{program}` isn't on PATH", home.display()),
        ),
        None => check(name, Status::Ok, format!("{label} not installed")),
    }
}

#[cfg(target_os = "linux")]
fn inotify() -> Check {
    match fs::read_to_string("/proc/sys/fs/inotify/max_user_watches") {
        Ok(text) => check(
            "inotify",
            Status::Ok,
            format!("max_user_watches = {}", text.trim()),
        ),
        Err(_) => check("inotify", Status::Ok, "limit unknown"),
    }
}

#[cfg(not(target_os = "linux"))]
fn inotify() -> Check {
    check("inotify", Status::Ok, "not Linux")
}
