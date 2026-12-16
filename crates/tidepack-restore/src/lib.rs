#![forbid(unsafe_code)]

//! Putting a folder back as a snapshot recorded it, writing as little as
//! possible and never outside the workspace; and listing what changed
//! between two trees, or between a tree and the folder now.

mod apply;
mod diff;
mod fork;
mod guard;
mod plan;
mod portability;
mod safe;

use thiserror::Error;
use tidepack_engine::EngineError;
use tidepack_scan::ScanError;
use tidepack_store::StoreError;

pub use apply::{RestoreOptions, RestoreStats, apply_restore, apply_restore_guarded};
pub use diff::{Change, DiffOptions, TreeSource, diff_trees, diff_with_folder};
pub use fork::{ForkStats, fork};
pub use guard::verify_baseline;
pub use plan::{RestorePlan, plan_restore};
pub use portability::{GitLayout, live_layout, snapshot_layout};
pub use safe::SafeRoot;

#[derive(Debug, Error)]
pub enum RestoreError {
    #[error(transparent)]
    Engine(#[from] EngineError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Scan(#[from] ScanError),
    /// A path from a tree that is not a plain relative path.
    #[error("refusing path {path:?}: {reason}")]
    BadPath { path: String, reason: &'static str },
    /// A folder on the way to `path` is a symlink or not a folder.
    #[error("refusing to write through {path}: it is a symlink or not a folder")]
    Unsafe { path: String },
    #[error("{path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("{path}: wrote {got} bytes, the snapshot says {expected}")]
    SizeMismatch {
        path: String,
        expected: u64,
        got: u64,
    },
    #[error(
        "the restore would delete {} file(s) that snapshots don't track, such as {}",
        paths.len(),
        show_first(paths)
    )]
    OutOfScopeLosses { paths: Vec<Vec<u8>> },
    #[error(
        "this filesystem ignores case, and the snapshot has names that differ only by case, such as {}",
        show_pair(pairs)
    )]
    CaseCollision { pairs: Vec<(Vec<u8>, Vec<u8>)> },
    #[error("the restore needs {needed} bytes but only {available} are free")]
    NoSpace { needed: u64, available: u64 },
    #[error("{path} already exists")]
    TargetExists { path: String },
    #[error("{path} is inside the workspace")]
    InsideWorkspace { path: String },
    #[error("the ref '{name}' already exists")]
    RefExists { name: String },
    /// The checkout's Git metadata lives outside the checkout, so a copy
    /// of it would not work on its own.
    #[error("the checkout's Git metadata is outside it")]
    NotPortable { layout: portability::GitLayout },
    /// The folder no longer matches the baseline it was saved under.
    #[error(
        "the destination changed since it was saved: {}",
        show_paths_limited(paths, 3)
    )]
    DestinationChanged { paths: Vec<Vec<u8>> },
    /// An entry changed while a guarded restore was publishing it. The
    /// displaced entry was moved aside, never deleted or overwritten.
    #[error("{path} changed during restore; its previous contents were kept at {recovery}")]
    Preserved { path: String, recovery: String },
}

impl RestoreError {
    /// What the user can do about it.
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            Self::OutOfScopeLosses { .. } => {
                Some("move those files away, or pass --force to delete them")
            }
            Self::CaseCollision { .. } => {
                Some("restore on a case-sensitive filesystem, or rename one of each pair")
            }
            Self::NoSpace { .. } => Some("free some disk space and run the restore again"),
            Self::TargetExists { .. } => {
                Some("pick another fork name, or give a new folder with --to")
            }
            Self::InsideWorkspace { .. } => {
                Some("put the fork outside the workspace, or snapshots would capture it")
            }
            Self::RefExists { .. } => {
                Some("pick another fork name; `tidepack log --all-refs` lists refs")
            }
            _ => None,
        }
    }
}

pub type Result<T, E = RestoreError> = std::result::Result<T, E>;

pub(crate) fn show(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

fn show_first(paths: &[Vec<u8>]) -> String {
    paths.first().map(|path| show(path)).unwrap_or_default()
}

fn show_paths_limited(paths: &[Vec<u8>], limit: usize) -> String {
    paths
        .iter()
        .take(limit)
        .map(|path| show(path))
        .collect::<Vec<_>>()
        .join(", ")
}

fn show_pair(pairs: &[(Vec<u8>, Vec<u8>)]) -> String {
    pairs
        .first()
        .map(|(a, b)| format!("{} and {}", show(a), show(b)))
        .unwrap_or_default()
}

pub(crate) fn io_at(path: &[u8]) -> impl FnOnce(std::io::Error) -> RestoreError + '_ {
    move |source| RestoreError::Io {
        path: show(path),
        source,
    }
}

/// Split `a/b/c` into (`a/b`, `c`); a top-level name has parent `""`.
pub(crate) fn split_parent(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|byte| *byte == b'/') {
        Some(slash) => (&path[..slash], &path[slash + 1..]),
        None => (b"", path),
    }
}

pub(crate) fn join(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        name.to_vec()
    } else {
        [prefix, b"/", name].concat()
    }
}

pub(crate) fn depth(path: &[u8]) -> usize {
    path.iter().filter(|byte| **byte == b'/').count()
}
