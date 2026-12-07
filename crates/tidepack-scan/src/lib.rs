#![forbid(unsafe_code)]

//! Deciding which files make up a workspace, listing them with their stats,
//! the stat-cache rule that lets unchanged files be skipped, reading a file
//! without tearing, and the double-scan consistency check.

pub mod beneath;
pub mod cache;
pub mod read;
pub mod rules;
pub mod secrets;
pub mod settle;
pub mod walk;

use thiserror::Error;

pub use cache::{RACY_MARGIN_NS, cache_reusable};
pub use read::{MAX_READ_ATTEMPTS, ReadOutcome, read_stable};
pub use rules::{DEFAULT_EXCLUDES, ExcludeReason, Matchers, ScanRules};
pub use secrets::{
    AllowList, FileToScan, Finding, ScanOutcome, SecretsError, changed_files, scan_bytes,
    scan_files, scan_snapshots, tree_files,
};
pub use settle::{Consistency, MAX_ROUNDS, settle};
pub use walk::{EntryKind, Excluded, FileStat, ScanEntry, ScanResult, ScanWarning, now_ns, scan};

#[derive(Debug, Error)]
pub enum ScanError {
    #[error("invalid glob {0}")]
    BadGlob(String),
    #[error("cannot scan {path}: {source}")]
    Root {
        path: String,
        source: std::io::Error,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
