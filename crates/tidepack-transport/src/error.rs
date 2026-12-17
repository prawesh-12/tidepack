use thiserror::Error;
use tidepack_core::ObjectId;
use tidepack_store::StoreError;

use crate::proto::ErrorCode;

/// Every way a sync can fail.
#[derive(Debug, Error)]
pub enum SyncError {
    /// The remote refused a request.
    #[error("the remote refused: {message} ({code})")]
    Remote { code: ErrorCode, message: String },
    #[error(
        "the remote runs tidepack {version} with protocol {remote}; this tidepack speaks {ours}"
    )]
    ProtocolMismatch {
        ours: u32,
        remote: u32,
        version: String,
    },
    /// `ssh` failed before the remote said anything (exit status 255).
    #[error("could not connect to {host} over ssh{detail}")]
    SshFailed { host: String, detail: String },
    /// The bucket refused the request: missing or rejected AWS
    /// credentials, no access, or no such bucket.
    #[error("{reason}")]
    BucketAccess { reason: &'static str },
    /// The remote shell could not find the tidepack binary.
    #[error("tidepack is not installed on {host}")]
    RemoteBinMissing { host: String },
    /// The first bytes from the remote were not a frame.
    #[error("something on {host} prints text on login, which breaks the connection")]
    NoisyLogin { host: String },
    #[error("{host} stopped responding")]
    Timeout { host: String },
    /// The connection ended or broke.
    #[error("the connection to {host} broke: {detail}")]
    Disconnected { host: String, detail: String },
    /// A remote URL that can't be used.
    #[error("{0}")]
    BadUrl(String),
    #[error("the remote has no copy of this repository")]
    NoRemoteRepo,
    #[error("ref {name} is not on the remote")]
    RefNotOnRemote { name: String },
    #[error("there is no local ref {name} to push")]
    NoLocalRef { name: String },
    /// A sealed ref record didn't open, belongs to another ref, or
    /// disagrees with what this machine saw before.
    #[error("the remote's ref {name} was tampered with: {reason}")]
    RemoteTampered { name: String, reason: String },
    /// The remote shows an older ref state than this machine has seen.
    #[error(
        "the remote's ref {name} went back from version {seen} to {found}: the remote was rolled back"
    )]
    RemoteRolledBack { name: String, seen: u64, found: u64 },
    /// The remote ref has snapshots the local ref doesn't.
    #[error("the remote's {name} ({remote}) is not behind the local {name} ({local})")]
    Diverged {
        name: String,
        local: ObjectId,
        remote: ObjectId,
    },
    /// The ref was handed off since this machine last held it: its fence
    /// is below the ref's. A push saved its snapshot under `side_ref`.
    #[error(
        "{name} was handed off{}; {}",
        owner_phrase(owner_name),
        fenced_phrase(side_ref)
    )]
    Fenced {
        name: String,
        owner_name: Option<String>,
        side_ref: Option<String>,
    },
    /// A claim against an owner whose lease hasn't run out.
    /// `until_ms` is by the remote's clock.
    #[error("{name} is owned by {}, whose lease has not run out", owner_name.as_deref().unwrap_or("another machine"))]
    OwnedElsewhere {
        name: String,
        owner_name: Option<String>,
        until_ms: Option<u64>,
    },
    #[error("{name} is a side ref, and side refs never have an owner")]
    SideRefOwner { name: String },
    /// The ref moved while this sync ran.
    #[error("ref {name} moved while syncing")]
    Conflict { name: String },
    /// The remote ref is not the one a reviewed operation expected.
    #[error("the remote ref moved since it was reviewed: expected {expected}, found {found}")]
    RemoteMoved { expected: String, found: String },
    /// The remote accepted a ref change at this tuple, but recording
    /// it locally (seen-ref, mirror, or journal bookkeeping) failed.
    /// The change is real; only this machine's evidence is behind.
    #[error(
        "the remote accepted the ref change (version {version}, fence {fence}) but recording it locally failed: {source}"
    )]
    Published {
        version: u64,
        fence: u64,
        #[source]
        source: Box<SyncError>,
    },
    /// The upload lease was lost (renewal failing for over half its TTL)
    /// before the push committed, so gc may no longer be held off.
    /// Nothing was committed; running the push again is safe.
    #[error(
        "the upload lease was lost before the push committed; nothing was committed — run the push again"
    )]
    LeaseLost,
    /// Packs the push counted on kept vanishing under it (a gc racing
    /// past its lease discipline, or a hostile remote): after a bounded
    /// number of re-plans the push gives up without committing.
    #[error(
        "the remote kept changing while pushing {name}; nothing was committed — run the push again"
    )]
    RemoteChangedDuringPush { name: String },
    /// The local head is not the one the caller scanned/decided on,
    /// so nothing was sent (the scan would not cover the new head).
    #[error("ref {name} moved since it was scanned; nothing was sent")]
    HeadMoved { name: String },
    /// Something the remote sent failed a check. Nothing from it was kept.
    #[error("the remote sent bad data: {reason}")]
    CorruptRemote { reason: String },
    /// The remote's index says it lacks an object one of its trees needs.
    #[error("the remote lacks object {id}, which one of its snapshots needs")]
    RemoteIncomplete { id: ObjectId },
    #[error("the first-parent chain is longer than {0} snapshots")]
    ChainTooLong(usize),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("background task failed: {0}")]
    Task(String),
}

fn owner_phrase(owner_name: &Option<String>) -> String {
    owner_name
        .as_deref()
        .map_or_else(String::new, |owner| format!(" to {owner}"))
}

fn fenced_phrase(side_ref: &Option<String>) -> String {
    match side_ref {
        Some(side) => format!("this machine's snapshot was saved there as {side}"),
        None => "this machine no longer holds it".to_owned(),
    }
}

/// A machine name from a sealed record, made safe to print: another key
/// holder chose it, so it may hold terminal control characters.
pub(crate) fn printable(name: Option<String>) -> Option<String> {
    name.map(|name| name.chars().filter(|c| !c.is_control()).collect())
}

impl SyncError {
    pub(crate) fn corrupt(reason: impl Into<String>) -> Self {
        Self::CorruptRemote {
            reason: reason.into(),
        }
    }
}

pub type Result<T, E = SyncError> = std::result::Result<T, E>;
