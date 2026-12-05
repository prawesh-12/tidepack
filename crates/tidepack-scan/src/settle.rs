//! The double-scan consistency check for snapshots taken while the
//! workspace may be in use.

use std::collections::BTreeMap;
use std::path::Path;

use crate::ScanError;
use crate::rules::ScanRules;
use crate::walk::{ScanEntry, scan};

/// Rounds before a snapshot that keeps changing is recorded as fuzzy.
pub const MAX_ROUNDS: usize = 3;
/// How many changing paths a fuzzy result lists.
const LIST_AT_MOST: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Consistency {
    /// A fresh walk matched what was recorded.
    Settled { rounds: usize },
    /// Paths still changed after the last round.
    Fuzzy { changing: Vec<Vec<u8>> },
}

/// Walk again and compare with `recorded`; hand differing paths to
/// `reprocess` and repeat, up to [`MAX_ROUNDS`] walks in all.
///
/// `reprocess(changed, removed)` re-reads the changed or added entries and
/// returns them as they were recorded (their stats may be fresher than the
/// walk's); `recorded` is updated with them.
pub fn settle<F>(
    root: &Path,
    rules: &ScanRules,
    recorded: &mut Vec<ScanEntry>,
    mut reprocess: F,
) -> Result<Consistency, ScanError>
where
    F: FnMut(&[ScanEntry], &[Vec<u8>]) -> Result<Vec<ScanEntry>, ScanError>,
{
    let mut round = 1;
    loop {
        let fresh = scan(root, rules)?.entries;
        let (changed, removed) = differences(recorded, &fresh);
        if changed.is_empty() && removed.is_empty() {
            return Ok(Consistency::Settled { rounds: round });
        }
        if round == MAX_ROUNDS {
            let mut changing: Vec<Vec<u8>> = changed
                .iter()
                .map(|entry| entry.path.clone())
                .chain(removed)
                .collect();
            changing.sort();
            changing.truncate(LIST_AT_MOST);
            return Ok(Consistency::Fuzzy { changing });
        }
        let updated = reprocess(&changed, &removed)?;
        let mut by_path: BTreeMap<Vec<u8>, ScanEntry> = recorded
            .drain(..)
            .map(|entry| (entry.path.clone(), entry))
            .collect();
        for path in &removed {
            by_path.remove(path);
        }
        for entry in updated {
            by_path.insert(entry.path.clone(), entry);
        }
        recorded.extend(by_path.into_values());
        round += 1;
    }
}

/// Entries that are new or differ, and paths that are gone.
fn differences(recorded: &[ScanEntry], fresh: &[ScanEntry]) -> (Vec<ScanEntry>, Vec<Vec<u8>>) {
    let before: BTreeMap<&[u8], &ScanEntry> = recorded
        .iter()
        .map(|entry| (entry.path.as_slice(), entry))
        .collect();
    let after: BTreeMap<&[u8], &ScanEntry> = fresh
        .iter()
        .map(|entry| (entry.path.as_slice(), entry))
        .collect();
    let changed = fresh
        .iter()
        .filter(|entry| {
            before
                .get(entry.path.as_slice())
                .is_none_or(|old| !same(old, entry))
        })
        .cloned()
        .collect();
    let removed = recorded
        .iter()
        .filter(|entry| !after.contains_key(entry.path.as_slice()))
        .map(|entry| entry.path.clone())
        .collect();
    (changed, removed)
}

/// Kind, size, mtime, ctime, inode, permissions and symlink target.
fn same(old: &ScanEntry, new: &ScanEntry) -> bool {
    old.kind == new.kind
        && old.stat.size == new.stat.size
        && old.stat.mtime_ns == new.stat.mtime_ns
        && old.stat.ctime_ns == new.stat.ctime_ns
        && old.stat.ino == new.stat.ino
        && old.stat.perm == new.stat.perm
        && old.symlink_target == new.symlink_target
}
