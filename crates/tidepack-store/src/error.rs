use std::io;

use thiserror::Error;
use tidepack_core::{DecodeError, ObjectId};

use crate::crypto::CryptoError;
use crate::keys::KeyError;

/// Every way a store operation can fail.
#[derive(Debug, Error)]
pub enum StoreError {
    /// Bytes on disk failed a check. Never returned together with the bytes.
    #[error("{} is corrupt{}: {reason}", what(.pack), at(.id))]
    Corrupt {
        pack: Option<String>,
        id: Option<ObjectId>,
        reason: String,
    },
    #[error("object {0} is not in the store")]
    NotFound(ObjectId),
    #[error("another tidepack process{} is writing to this store", holder(.holder_pid))]
    StoreBusy { holder_pid: Option<u32> },
    #[error("cleanup declined: {0}")]
    CleanupConflict(&'static str),
    #[error("cleanup declined: unrecognized repository entry {}; move it elsewhere before deleting this repository", .0.display())]
    CleanupPath(std::path::PathBuf),
    #[error("this store was made by a newer Tidepack (schema {found}); upgrade to write to it")]
    ReadOnly { found: i64 },
    #[error("no store at {0}; run `tidepack init` first")]
    NoStore(String),
    #[error("object is {len} bytes, over the {cap}-byte limit for its kind")]
    TooLarge { len: usize, cap: usize },
    #[error("snapshot root {0} is not in the store")]
    MissingRoot(ObjectId),
    #[error("the store writer stopped unexpectedly")]
    WriterGone,
    /// A pack upload failed a check; nothing was kept.
    #[error("rejected upload: {0}")]
    BadUpload(String),
    /// A request asked for more than a remote serves at once.
    #[error("request over the limit: {0}")]
    Limit(String),
    #[error("pack {0} is not in the store")]
    PackNotFound(String),
    #[error("there is already a store at {0}")]
    StoreExists(String),
    #[error("the store belongs to repository {found}, not {expected}")]
    RepoMismatch {
        expected: crate::keys::RepoId,
        found: crate::keys::RepoId,
    },
    #[error("upload lease {0} is not held (expired or released)")]
    LeaseGone(String),
    #[error("release this connection's upload leases before starting another session")]
    OutstandingUploadLeases,
    /// A symlink or a non-folder where the store expects a folder or file.
    #[error("refusing {0}: it is a symlink or not what the store expects there")]
    UnsafePath(String),
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error(transparent)]
    Crypto(#[from] CryptoError),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error("database: {0}")]
    Db(#[from] rusqlite::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl StoreError {
    pub(crate) fn corrupt(
        pack: Option<String>,
        id: Option<ObjectId>,
        reason: impl Into<String>,
    ) -> Self {
        Self::Corrupt {
            pack,
            id,
            reason: reason.into(),
        }
    }
}

fn what(pack: &Option<String>) -> String {
    match pack {
        Some(pack) => format!("pack {pack}"),
        None => "store data".to_owned(),
    }
}

fn at(id: &Option<ObjectId>) -> String {
    match id {
        Some(id) => format!(" (object {})", id.short()),
        None => String::new(),
    }
}

fn holder(pid: &Option<u32>) -> String {
    match pid {
        Some(pid) => format!(" (pid {pid})"),
        None => String::new(),
    }
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

impl From<rustix::io::Errno> for StoreError {
    fn from(errno: rustix::io::Errno) -> Self {
        Self::Io(io::Error::from(errno))
    }
}
