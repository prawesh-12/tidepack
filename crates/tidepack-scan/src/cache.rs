//! The stat-cache rule: when a file's previous chunk list may be reused.

use tidepack_store::StatRow;

use crate::walk::FileStat;

/// A cached row is trusted only if the file was at least this old when the
/// caching scan started. Timestamps can be coarser than nanoseconds, so a
/// file written within one tick of the scan could change again unseen.
pub const RACY_MARGIN_NS: i64 = 1_000_000_000;

/// Whether `cached` still describes the file whose stats are `now`.
pub fn cache_reusable(cached: &StatRow, now: &FileStat) -> bool {
    cached.size == now.size
        && cached.mtime_ns == now.mtime_ns
        && cached.ctime_ns == now.ctime_ns
        && cached.ino == now.ino
        && cached.dev == now.dev
        && cached.perm == now.perm
        && now.mtime_ns.saturating_add(RACY_MARGIN_NS) <= cached.cached_at_ns
}
