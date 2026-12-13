//! Crash points for the crash tests.
//!
//! Built only with the `failpoints` feature. With it, [`failpoint`] aborts
//! the process (no destructors, like `kill -9`) when `TIDEPACK_FAILPOINT`
//! is `name`, or on the N-th hit when it is `name:N`. Without the feature
//! it compiles to nothing.

/// Every crash point, in write order.
pub const FAILPOINTS: &[&str] = &[
    "pack.after_append",
    "pack.after_fsync_before_rename",
    "pack.after_rename_before_dirsync",
    "commit.after_seal_before_begin",
    "commit.after_inserts_before_commit",
    "commit.after_commit_before_reply",
    "restore.after_some_files",
    "remote_gc.after_unindex",
    "remote_gc.before_detach",
    "remote_gc.after_detach",
    "remote_gc.after_reap_entry",
    "handoff.after_sending_intent",
    "handoff.after_cas_before_record",
    "resume.after_claim_before_restore",
    "resume.after_restore_before_import",
];

#[cfg(feature = "failpoints")]
mod armed {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// The configured name and which hit aborts.
    fn target() -> Option<&'static (String, u64)> {
        static TARGET: OnceLock<Option<(String, u64)>> = OnceLock::new();
        TARGET
            .get_or_init(|| {
                let value = std::env::var("TIDEPACK_FAILPOINT").ok()?;
                Some(match value.rsplit_once(':') {
                    Some((name, hit)) => (name.to_owned(), hit.parse().ok()?),
                    None => (value, 1),
                })
            })
            .as_ref()
    }

    pub fn hit(name: &str) {
        static HITS: AtomicU64 = AtomicU64::new(0);
        if let Some((wanted, on_hit)) = target()
            && wanted == name
            && HITS.fetch_add(1, Ordering::SeqCst) + 1 == *on_hit
        {
            std::process::abort();
        }
    }
}

/// Abort here if the crash tests asked for it; nothing otherwise.
#[inline(always)]
pub fn failpoint(name: &'static str) {
    debug_assert!(FAILPOINTS.contains(&name), "unknown failpoint {name}");
    #[cfg(feature = "failpoints")]
    armed::hit(name);
}
