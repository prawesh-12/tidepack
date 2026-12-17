//! Exit codes and `error:` / `hint:` messages, decided in one place.

use std::fmt;

use serde_json::{Value, json};
use tidepack_engine::EngineError;
use tidepack_restore::{GitLayout, RestoreError};
use tidepack_store::{KeyError, StoreError};
use tidepack_transport::SyncError;
use tidepack_transport::proto::ErrorCode;

pub const ERROR: u8 = 1;
pub const USAGE: u8 = 2;
pub const CONFLICT: u8 = 3;
pub const CORRUPT: u8 = 4;
pub const SECRET_BLOCKED: u8 = 5;
pub const BUSY: u8 = 6;

/// An error the CLI raises itself, with what to do next.
#[derive(Debug)]
pub struct Hinted {
    message: String,
    hint: String,
    code: u8,
    reason: Option<&'static str>,
}

impl Hinted {
    pub fn error(message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        Self::with_code(ERROR, message, hint)
    }

    pub fn usage(message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        Self::with_code(USAGE, message, hint)
    }

    pub fn busy(message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        Self::with_code(BUSY, message, hint)
    }

    pub fn conflict(message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        Self::with_code(CONFLICT, message, hint)
    }

    pub fn corrupt(message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        Self::with_code(CORRUPT, message, hint)
    }

    pub fn blocked(message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        Self::with_code(SECRET_BLOCKED, message, hint)
    }

    fn with_code(code: u8, message: impl Into<String>, hint: impl Into<String>) -> anyhow::Error {
        anyhow::Error::new(Self {
            message: message.into(),
            hint: hint.into(),
            code,
            reason: None,
        })
    }
}

/// What to do when a checkout's Git metadata is outside it.
pub const NOT_PORTABLE_HINT: &str = "make a standalone clone, re-apply your changes there, and run `tidepack init` in it; \
     nothing was sent or claimed";

/// The refusal for a non-portable checkout layout (exit 1).
pub fn portable_refusal(layout: GitLayout) -> anyhow::Error {
    let detail = match layout {
        GitLayout::GitFile => ".git is a file: a linked worktree, submodule or separate git dir",
        GitLayout::SharedCommonDir => ".git shares a common directory with another checkout",
        GitLayout::Unsupported | GitLayout::NoGit | GitLayout::Standalone => {
            ".git is not a regular directory"
        }
    };
    Hinted::error(
        format!("this checkout's Git metadata is outside it ({detail})"),
        NOT_PORTABLE_HINT,
    )
    .because("not_portable")
}

/// Give an error raised with [`Hinted`] its stable `reason` code, one
/// of those listed in docs/formats/cli-exit-codes.md.
pub trait Because {
    fn because(self, reason: &'static str) -> Self;
}

impl Because for anyhow::Error {
    fn because(mut self, reason: &'static str) -> Self {
        if let Some(hinted) = self.downcast_mut::<Hinted>() {
            hinted.reason = Some(reason);
        }
        self
    }
}

impl fmt::Display for Hinted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Hinted {}

/// The store error inside a library error, if there is one.
fn engine_store(error: &EngineError) -> Option<&StoreError> {
    match error {
        EngineError::Store(store) => Some(store),
        _ => None,
    }
}

fn store_error<'a>(cause: &'a (dyn std::error::Error + 'static)) -> Option<&'a StoreError> {
    if let Some(error) = cause.downcast_ref::<StoreError>() {
        return Some(error);
    }
    if let Some(SyncError::Store(error)) = cause.downcast_ref::<SyncError>() {
        return Some(error);
    }
    if let Some(error) = cause.downcast_ref::<EngineError>() {
        return engine_store(error);
    }
    match cause.downcast_ref::<RestoreError>()? {
        RestoreError::Store(store) => Some(store),
        RestoreError::Engine(error) => engine_store(error),
        _ => None,
    }
}

/// The exit code for a sync error, if it has its own.
fn sync_code(error: &SyncError) -> Option<u8> {
    match error {
        SyncError::Diverged { .. }
        | SyncError::HeadMoved { .. }
        | SyncError::Conflict { .. }
        | SyncError::RemoteMoved { .. }
        | SyncError::Fenced { .. }
        | SyncError::OwnedElsewhere { .. } => Some(CONFLICT),
        SyncError::RemoteTampered { .. }
        | SyncError::RemoteRolledBack { .. }
        | SyncError::CorruptRemote { .. }
        | SyncError::RemoteIncomplete { .. } => Some(CORRUPT),
        SyncError::Remote {
            code: ErrorCode::Busy,
            ..
        } => Some(BUSY),
        _ => None,
    }
}

/// What to do next after a sync error.
fn sync_hint(error: &SyncError) -> Option<String> {
    Some(match error {
        SyncError::SshFailed { host, .. } => format!(
            "try `ssh {host}` by hand. If ssh asks about the host key, check the fingerprint \
             and accept it there once; Tidepack never skips that check"
        ),
        SyncError::RemoteBinMissing { .. } => "install tidepack there, or point to it with \
             `tidepack remote add <name> <url> --remote-bin /path/to/tidepack`"
            .to_owned(),
        SyncError::BucketAccess { .. } => "check this machine's AWS access with \
             `aws sts get-caller-identity` (set it up with `aws configure` or `aws login`, \
             or set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY), and check the bucket name"
            .to_owned(),
        SyncError::NoisyLogin { .. } => "make the shell there print nothing for \
             non-interactive logins (for example, return early in .bashrc when $- has no i)"
            .to_owned(),
        SyncError::Timeout { .. } | SyncError::Disconnected { .. } => {
            "run it again; a push resumes where it stopped".to_owned()
        }
        SyncError::ProtocolMismatch { .. } => "upgrade the older side".to_owned(),
        SyncError::Diverged { .. } => {
            "the remote has snapshots this machine lacks: pull first, then push".to_owned()
        }
        SyncError::Conflict { .. } => "someone pushed meanwhile: pull, then push again".to_owned(),
        SyncError::HeadMoved { .. } => {
            "a new snapshot landed meanwhile: run push again (it rescans first)".to_owned()
        }
        SyncError::RemoteMoved { .. } => {
            "prepare or resume again from fresh instructions against the current ref".to_owned()
        }
        SyncError::Published { .. } => "the remote accepted the change; run `tidepack pull` to \
             repair this machine's record, then check the operation with \
             `tidepack operation show --refresh`"
            .to_owned(),
        SyncError::Fenced { side_ref, .. } => match side_ref {
            Some(side) => format!(
                "nothing is lost. `tidepack pull` gets the new owner's work, `tidepack diff {side}` \
                 compares, and `tidepack take` makes this machine the owner again"
            ),
            None => "`tidepack pull` gets the new owner's work, and `tidepack take` makes this \
                     machine the owner again"
                .to_owned(),
        },
        SyncError::OwnedElsewhere { until_ms, .. } => match until_ms {
            Some(until) => format!(
                "its lease runs until {} by the remote's clock; `tidepack take --force` takes it \
                 anyway, and that machine's later pushes go to a side ref",
                crate::output::utc(*until)
            ),
            None => "`tidepack take --force` takes it anyway".to_owned(),
        },
        SyncError::SideRefOwner { .. } => "take the ref it belongs to instead".to_owned(),
        SyncError::RemoteTampered { .. }
        | SyncError::RemoteRolledBack { .. }
        | SyncError::CorruptRemote { .. }
        | SyncError::RemoteIncomplete { .. } => "nothing from the remote was kept. Treat that \
             remote as untrustworthy, and push from a machine you trust to a fresh one"
            .to_owned(),
        SyncError::NoRemoteRepo => "push this workspace to it first".to_owned(),
        SyncError::RefNotOnRemote { .. } => {
            "push it from the machine that has it, or check the name with --ref".to_owned()
        }
        SyncError::NoLocalRef { .. } => "take a snapshot first with `tidepack snap`".to_owned(),
        SyncError::BadUrl(_) => {
            "write ssh://[user@]host[:port][/path], file:///abs/path or s3://bucket/prefix"
                .to_owned()
        }
        SyncError::Remote { code, .. } => match code {
            ErrorCode::RepoMismatch => {
                "that remote holds a different workspace; check the URL. A bucket prefix holds \
                 one workspace, so give each its own: `tidepack remote remove NAME`, then \
                 `tidepack remote add NAME s3://bucket/<workspace>`"
                    .to_owned()
            }
            ErrorCode::ReadOnly => "that remote is served read-only (a pull-only key)".to_owned(),
            ErrorCode::Busy => "another push to that remote is running; try again".to_owned(),
            ErrorCode::ProtocolMismatch | ErrorCode::Protocol => {
                "the two sides run incompatible tidepack versions; upgrade the older side"
                    .to_owned()
            }
            _ => return None,
        },
        _ => return None,
    })
}

/// Re-wrap an error with extra hint text, preserving its exit class
/// and any hint it already carries.
pub fn with_appended_hint(error: anyhow::Error, extra: &str) -> anyhow::Error {
    let code = exit_code(&error);
    let hint = hint(&error).map_or_else(
        || extra.to_string(),
        |existing| format!("{existing}; {extra}"),
    );
    let reason = reason(&error);
    let wrapped = Hinted::with_code(code, error.to_string(), hint);
    match reason {
        Some(reason) => wrapped.because(reason),
        None => wrapped,
    }
}

/// The stable code for a sync error's cause, if it has one.
fn sync_reason(error: &SyncError) -> Option<&'static str> {
    Some(match error {
        SyncError::SshFailed { .. } => "ssh_failed",
        SyncError::RemoteBinMissing { .. } => "remote_tidepack_missing",
        SyncError::BucketAccess { .. } => "bucket_access",
        SyncError::NoisyLogin { .. } => "noisy_login",
        SyncError::Timeout { .. } | SyncError::Disconnected { .. } => "connection_lost",
        SyncError::ProtocolMismatch { .. } => "protocol_mismatch",
        SyncError::NoRemoteRepo | SyncError::RefNotOnRemote { .. } => "remote_empty",
        SyncError::NoLocalRef { .. } => "no_snapshot",
        SyncError::Diverged { .. } => "remote_ahead",
        SyncError::Fenced { .. } => "handed_off",
        SyncError::OwnedElsewhere { .. } => "owned_elsewhere",
        SyncError::Conflict { .. }
        | SyncError::RemoteMoved { .. }
        | SyncError::HeadMoved { .. } => "ref_moved",
        SyncError::Published { .. } => "recorded_remotely",
        SyncError::RemoteTampered { .. }
        | SyncError::RemoteRolledBack { .. }
        | SyncError::CorruptRemote { .. }
        | SyncError::RemoteIncomplete { .. } => "remote_untrusted",
        SyncError::Remote { code, .. } => match code {
            ErrorCode::RepoMismatch => "wrong_repository",
            ErrorCode::Busy => "store_busy",
            ErrorCode::ProtocolMismatch | ErrorCode::Protocol => "protocol_mismatch",
            _ => return None,
        },
        _ => return None,
    })
}

fn reason(error: &anyhow::Error) -> Option<&'static str> {
    for cause in error.chain() {
        if let Some(hinted) = cause.downcast_ref::<Hinted>() {
            return hinted.reason;
        }
        if let Some(reason) = cause.downcast_ref::<SyncError>().and_then(sync_reason) {
            return Some(reason);
        }
        if matches!(
            cause.downcast_ref::<RestoreError>(),
            Some(RestoreError::NotPortable { .. })
        ) {
            return Some("not_portable");
        }
        match store_error(cause) {
            Some(StoreError::StoreBusy { .. }) => return Some("store_busy"),
            Some(StoreError::Corrupt { .. } | StoreError::Decode(_) | StoreError::Crypto(_)) => {
                return Some("store_corrupt");
            }
            Some(StoreError::NoStore(_)) => return Some("no_store"),
            Some(StoreError::Key(KeyError::NoMatchingIdentity { .. })) => {
                return Some("key_not_enrolled");
            }
            _ => {}
        }
        if let Some(KeyError::NoMatchingIdentity { .. }) = cause.downcast_ref::<KeyError>() {
            return Some("key_not_enrolled");
        }
    }
    None
}

/// The object a failed `--json` command prints. The shape, the kinds
/// and the reasons are pinned in docs/formats/cli-exit-codes.md.
pub fn error_json(error: &anyhow::Error) -> Value {
    object(
        exit_code(error),
        reason(error),
        &format!("{error:#}"),
        hint(error).as_deref(),
    )
}

/// The same object for a command line clap refused.
pub fn usage_json(error: &clap::Error) -> Value {
    let text = error.to_string();
    let first = text.lines().next().unwrap_or_default();
    object(
        USAGE,
        Some("bad_arguments"),
        first.strip_prefix("error: ").unwrap_or(first),
        Some("run the command with --help to see its options"),
    )
}

fn object(code: u8, reason: Option<&str>, message: &str, hint: Option<&str>) -> Value {
    let kind = match code {
        USAGE => "usage",
        CONFLICT => "conflict",
        CORRUPT => "corrupt",
        SECRET_BLOCKED => "secret_blocked",
        BUSY => "busy",
        _ => "error",
    };
    json!({
        "schema_version": 1,
        "error": {
            "kind": kind,
            "reason": reason,
            "exit_code": code,
            "message": message,
            "hint": hint,
        },
    })
}

pub fn exit_code(error: &anyhow::Error) -> u8 {
    for cause in error.chain() {
        if let Some(hinted) = cause.downcast_ref::<Hinted>() {
            return hinted.code;
        }
        if let Some(code) = cause.downcast_ref::<SyncError>().and_then(sync_code) {
            return code;
        }
        match store_error(cause) {
            Some(StoreError::StoreBusy { .. }) => return BUSY,
            Some(StoreError::Corrupt { .. } | StoreError::Decode(_) | StoreError::Crypto(_)) => {
                return CORRUPT;
            }
            _ => {}
        }
    }
    ERROR
}

pub fn hint(error: &anyhow::Error) -> Option<String> {
    for cause in error.chain() {
        if let Some(hinted) = cause.downcast_ref::<Hinted>() {
            return Some(hinted.hint.clone());
        }
        if matches!(
            cause.downcast_ref::<RestoreError>(),
            Some(RestoreError::NotPortable { .. })
        ) {
            return Some(NOT_PORTABLE_HINT.to_owned());
        }
        if let Some(restore) = cause.downcast_ref::<RestoreError>()
            && let Some(hint) = restore.hint()
        {
            return Some(hint.to_owned());
        }
        if let Some(hint) = cause.downcast_ref::<SyncError>().and_then(sync_hint) {
            return Some(hint);
        }
        let key = match store_error(cause) {
            Some(StoreError::StoreBusy { holder_pid }) => {
                let check =
                    holder_pid.map_or_else(String::new, |pid| format!(", or check `ps {pid}`"));
                return Some(format!(
                    "wait for it to finish{check}. The lock is released automatically when it exits."
                ));
            }
            Some(StoreError::Corrupt { .. } | StoreError::Decode(_) | StoreError::Crypto(_)) => {
                return Some(
                    "the store is damaged; run `tidepack verify` to see what, and keep a copy before repairing"
                        .to_owned(),
                );
            }
            Some(StoreError::NoStore(_)) => {
                return Some(
                    "this workspace's store isn't on this machine; pull it from a remote first"
                        .to_owned(),
                );
            }
            Some(StoreError::Key(key)) => Some(key),
            _ => cause.downcast_ref::<KeyError>(),
        };
        if let Some(KeyError::NoMatchingIdentity { .. }) = key {
            return Some(
                "this machine's key can't open the store. Use `--unlock-file FILE` with an enrolled \
                 recovery key or passphrase. On a machine that can open the store, run \
                 `tidepack key add <recipient>` with this machine's `tidepack key show`"
                    .to_owned(),
            );
        }
    }
    None
}

/// Print `error:` and `hint:` lines on stderr.
pub fn report(error: &anyhow::Error) {
    eprintln!("error: {error:#}");
    if let Some(hint) = hint(error) {
        eprintln!("hint: {hint}");
    }
}

#[cfg(test)]
mod tests {
    use tidepack_core::DecodeError;

    use super::*;

    #[test]
    fn exit_codes_table() {
        let corrupt = || StoreError::Corrupt {
            pack: None,
            id: None,
            reason: "bad bytes".to_owned(),
        };
        // The numbers are the contract (docs/formats/cli-exit-codes.md);
        // pin them so renumbering a constant cannot slip through.
        assert_eq!(
            (ERROR, USAGE, CONFLICT, CORRUPT, SECRET_BLOCKED, BUSY),
            (1, 2, 3, 4, 5, 6)
        );
        let rows: Vec<(&str, anyhow::Error, u8)> = vec![
            ("plain error", anyhow::anyhow!("something failed"), ERROR),
            (
                "hinted error",
                Hinted::error("no workspace", "run init"),
                ERROR,
            ),
            (
                "usage",
                Hinted::usage("no terminal to confirm", "rerun in a terminal"),
                USAGE,
            ),
            (
                "conflict",
                Hinted::conflict("ref moved", "try again"),
                CONFLICT,
            ),
            (
                "verify found damage",
                Hinted::corrupt("2 problems", "keep a copy"),
                CORRUPT,
            ),
            ("corrupt store", corrupt().into(), CORRUPT),
            (
                "corrupt during restore",
                RestoreError::Store(corrupt()).into(),
                CORRUPT,
            ),
            (
                "corrupt through the engine",
                RestoreError::Engine(EngineError::Store(corrupt())).into(),
                CORRUPT,
            ),
            (
                "undecodable object",
                StoreError::Decode(DecodeError::BadPerm(0o4755)).into(),
                CORRUPT,
            ),
            (
                "busy",
                StoreError::StoreBusy {
                    holder_pid: Some(41),
                }
                .into(),
                BUSY,
            ),
            (
                "busy under context",
                anyhow::Error::from(StoreError::StoreBusy { holder_pid: None })
                    .context("cannot snapshot"),
                BUSY,
            ),
            (
                "push behind the remote",
                SyncError::Diverged {
                    name: "main".to_owned(),
                    local: tidepack_core::ObjectId::from_bytes([1; 32]),
                    remote: tidepack_core::ObjectId::from_bytes([2; 32]),
                }
                .into(),
                CONFLICT,
            ),
            (
                "ref moved during sync",
                SyncError::Conflict {
                    name: "main".to_owned(),
                }
                .into(),
                CONFLICT,
            ),
            (
                "take from a live owner",
                SyncError::OwnedElsewhere {
                    name: "main".to_owned(),
                    owner_name: Some("devbox".to_owned()),
                    until_ms: Some(0),
                }
                .into(),
                CONFLICT,
            ),
            (
                "remote rolled back",
                SyncError::RemoteRolledBack {
                    name: "main".to_owned(),
                    seen: 3,
                    found: 2,
                }
                .into(),
                CORRUPT,
            ),
            (
                "remote sent bad data",
                SyncError::CorruptRemote {
                    reason: "bad footer".to_owned(),
                }
                .into(),
                CORRUPT,
            ),
            (
                "ssh failed",
                SyncError::SshFailed {
                    host: "devbox".to_owned(),
                    detail: String::new(),
                }
                .into(),
                ERROR,
            ),
            (
                "restore refused",
                RestoreError::OutOfScopeLosses {
                    paths: vec![b".env".to_vec()],
                }
                .into(),
                ERROR,
            ),
            (
                "checkout not portable",
                RestoreError::NotPortable {
                    layout: GitLayout::GitFile,
                }
                .into(),
                ERROR,
            ),
        ];
        for (name, error, code) in rows {
            assert_eq!(exit_code(&error), code, "{name}");
        }
    }
}
