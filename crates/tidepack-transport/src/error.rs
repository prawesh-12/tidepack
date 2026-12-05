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
    /// The ref moved while this sync ran.
    #[error("ref {name} moved while syncing")]
    Conflict { name: String },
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

impl SyncError {
    pub(crate) fn corrupt(reason: impl Into<String>) -> Self {
        Self::CorruptRemote {
            reason: reason.into(),
        }
    }
}

pub type Result<T, E = SyncError> = std::result::Result<T, E>;
