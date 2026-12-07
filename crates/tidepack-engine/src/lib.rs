#![forbid(unsafe_code)]

//! Building snapshots: scan, read, chunk and store files in parallel, build
//! trees bottom-up, and commit the snapshot and its ref in one transaction.
//! Also reads trees back for diff and restore.

pub mod binding;
mod snap;
mod trees;

use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tidepack_core::{CaptureMethod, ObjectId, RefName};
use tidepack_scan::{ScanError, ScanRules};
use tidepack_store::{RefState, Store, StoreError};

pub use trees::TreeWalk;

/// One folder on this machine, following one ref.
#[derive(Debug, Clone)]
pub struct Checkout {
    /// Absolute path of the workspace folder.
    pub path: PathBuf,
    pub ref_name: RefName,
    pub rules: ScanRules,
}

/// Who is taking snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Machine {
    /// Random, stable per machine.
    pub id: String,
    /// Human name, such as `laptop`.
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapMethod {
    /// Taken while the agent is idle: no consistency rounds.
    Hook,
    /// Taken while the workspace may be in use: double scan.
    Manual,
}

#[derive(Debug, Clone)]
pub struct SnapOptions {
    pub message: String,
    pub method: SnapMethod,
    /// A tree of captured agent session files, put in the same transaction.
    pub sessions: Option<ObjectId>,
    /// Make a snapshot even if nothing changed.
    pub allow_empty: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapStats {
    pub files: u64,
    pub files_read: u64,
    pub bytes_read: u64,
    pub new_chunks: u64,
    pub new_bytes_stored: u64,
    pub trees: u64,
    pub new_trees: u64,
    pub method: Option<CaptureMethod>,
    /// Files that kept changing while read, left out of the snapshot.
    pub unstable: Vec<Vec<u8>>,
    pub elapsed: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapOutcome {
    Created {
        id: ObjectId,
        stats: SnapStats,
        /// Set when the ref is owned by another machine (or was handed
        /// off): the snapshot went to this side ref instead.
        side_ref: Option<SideRef>,
        /// Paths the walk could not capture (unreadable, special
        /// files, mount points), so callers can tell the user what
        /// the snapshot left out.
        warnings: Vec<tidepack_scan::ScanWarning>,
    },
    NoChanges {
        head: ObjectId,
    },
    /// Another process kept moving the ref; nothing was recorded.
    RefMoved {
        current: Option<RefState>,
    },
}

/// Where a snapshot went instead of a ref another machine owns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideRef {
    pub name: RefName,
    /// The ref's owner, by name; `None` while it is handed off and not
    /// yet claimed.
    pub owner_name: Option<String>,
}

/// What a snap is doing, for a progress display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Scanning,
    Reading,
    Settling,
    BuildingTrees,
    Committing,
}

pub trait Progress: Sync {
    fn scanned(&self, files: u64);
    fn read_bytes(&self, bytes: u64);
    fn stored_bytes(&self, bytes: u64);
    fn stage(&self, stage: Stage);
}

/// A progress sink that ignores everything.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProgress;

impl Progress for NoProgress {
    fn scanned(&self, _: u64) {}
    fn read_bytes(&self, _: u64) {}
    fn stored_bytes(&self, _: u64) {}
    fn stage(&self, _: Stage) {}
}

#[derive(Debug, Error)]
pub enum EngineError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Scan(#[from] ScanError),
    #[error("{path}: {reason}")]
    BadEntry { path: String, reason: String },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T, E = EngineError> = std::result::Result<T, E>;

/// Snapshots and tree reads for one store.
#[derive(Debug, Clone)]
pub struct Engine {
    store: Arc<Store>,
    machine: Machine,
}

impl Engine {
    pub fn new(store: Arc<Store>, machine: Machine) -> Self {
        Self { store, machine }
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn machine(&self) -> &Machine {
        &self.machine
    }

    /// The checkout's scan rules, plus the store's own folder when it lives
    /// inside the workspace: a store must never snapshot or restore itself.
    pub fn scan_rules(&self, checkout: &Checkout) -> Result<ScanRules> {
        let mut rules = checkout.rules.clone();
        let root = checkout.path.canonicalize()?;
        let store = self.store.dirs().root().canonicalize()?;
        if root.starts_with(&store) {
            return Err(std::io::Error::other("the workspace is inside the active store").into());
        }
        let home = store.parent().unwrap_or(&store);
        let protected = if root == home { &store } else { home };
        if let Ok(inside) = protected.strip_prefix(&root) {
            rules.skip_dirs.push(inside.as_os_str().as_bytes().to_vec());
        }
        Ok(rules)
    }

    /// The stat-cache key of a checkout: its path bytes.
    pub fn checkout_key(checkout: &Checkout) -> Vec<u8> {
        checkout.path.as_os_str().as_bytes().to_vec()
    }
}
