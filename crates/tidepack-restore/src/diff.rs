//! What changed between two trees, or between a tree and the folder now.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use rayon::prelude::*;
use tidepack_chunk::chunk_reader;
use tidepack_core::{Entry, ObjectId, Tree};
use tidepack_engine::{Checkout, Engine};
use tidepack_scan::{EntryKind, ReadOutcome, ScanEntry, cache_reusable, read_stable, scan};
use tidepack_store::{Store, StoreError};

use crate::{RestoreError, Result, join};

/// One changed path. Printed by the CLI as its letter and the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Change {
    Added,
    Deleted,
    /// Content changed (or, with [`DiffOptions::mtime`], only the mtime).
    Modified,
    PermChanged,
    /// File, folder and symlink turned into one another.
    TypeChanged,
    SymlinkChanged,
}

impl Change {
    pub fn letter(self) -> char {
        match self {
            Self::Added => 'A',
            Self::Deleted => 'D',
            Self::Modified => 'M',
            Self::PermChanged => 'P',
            Self::TypeChanged => 'T',
            Self::SymlinkChanged => 'L',
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffOptions {
    /// Report files whose only change is their mtime, as `Modified`.
    pub mtime: bool,
}

/// Where diff reads trees from.
pub trait TreeSource {
    fn tree(&self, id: &ObjectId) -> Result<Arc<Tree>, StoreError>;
}

impl TreeSource for Store {
    fn tree(&self, id: &ObjectId) -> Result<Arc<Tree>, StoreError> {
        self.get_tree(id)
    }
}

/// Every path that differs between the trees `a` and `b`, sorted by path
/// bytes. A subtree with the same id on both sides is never read.
pub fn diff_trees(
    source: &impl TreeSource,
    a: ObjectId,
    b: ObjectId,
    options: DiffOptions,
) -> Result<Vec<(Vec<u8>, Change)>> {
    let mut changes = Vec::new();
    diff_dir(source, &[], a, b, options, &mut changes)?;
    changes.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(changes)
}

fn diff_dir(
    source: &impl TreeSource,
    prefix: &[u8],
    a: ObjectId,
    b: ObjectId,
    options: DiffOptions,
    changes: &mut Vec<(Vec<u8>, Change)>,
) -> Result<()> {
    if a == b {
        return Ok(());
    }
    let (left, right) = (source.tree(&a)?, source.tree(&b)?);
    let (mut left, mut right) = (
        left.entries().iter().peekable(),
        right.entries().iter().peekable(),
    );
    loop {
        let order = match (left.peek(), right.peek()) {
            (None, None) => return Ok(()),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(l), Some(r)) => l.name().cmp(r.name()),
        };
        match order {
            std::cmp::Ordering::Less => {
                if let Some(entry) = left.next() {
                    all_under(source, prefix, entry, Change::Deleted, changes)?;
                }
            }
            std::cmp::Ordering::Greater => {
                if let Some(entry) = right.next() {
                    all_under(source, prefix, entry, Change::Added, changes)?;
                }
            }
            std::cmp::Ordering::Equal => {
                if let (Some(l), Some(r)) = (left.next(), right.next()) {
                    let path = join(prefix, l.name());
                    match (l, r) {
                        (
                            Entry::Dir {
                                perm: lp, tree: lt, ..
                            },
                            Entry::Dir {
                                perm: rp, tree: rt, ..
                            },
                        ) => {
                            if lp != rp {
                                changes.push((path.clone(), Change::PermChanged));
                            }
                            diff_dir(source, &path, *lt, *rt, options, changes)?;
                        }
                        _ => {
                            if let Some(change) = compare(l, r, options) {
                                changes.push((path, change));
                            }
                        }
                    }
                }
            }
        }
    }
}

/// `entry` and, for a folder, everything under it.
fn all_under(
    source: &impl TreeSource,
    prefix: &[u8],
    entry: &Entry,
    change: Change,
    changes: &mut Vec<(Vec<u8>, Change)>,
) -> Result<()> {
    let path = join(prefix, entry.name());
    if let Entry::Dir { tree, .. } = entry {
        for child in source.tree(tree)?.entries() {
            all_under(source, &path, child, change, changes)?;
        }
    }
    changes.push((path, change));
    Ok(())
}

/// Two entries at the same path, not both folders.
fn compare(left: &Entry, right: &Entry, options: DiffOptions) -> Option<Change> {
    match (left, right) {
        (
            Entry::File {
                perm: lp,
                mtime_sec: ls,
                mtime_nsec: ln,
                chunks: lc,
                ..
            },
            Entry::File {
                perm: rp,
                mtime_sec: rs,
                mtime_nsec: rn,
                chunks: rc,
                ..
            },
        ) => file_change((lc, *lp, (*ls, *ln)), (rc, *rp, (*rs, *rn)), options),
        (Entry::Symlink { target: lt, .. }, Entry::Symlink { target: rt, .. }) => {
            (lt != rt).then_some(Change::SymlinkChanged)
        }
        (Entry::Dir { perm: lp, .. }, Entry::Dir { perm: rp, .. }) => {
            (lp != rp).then_some(Change::PermChanged)
        }
        _ => Some(Change::TypeChanged),
    }
}

type FileFacts<'a> = (&'a [ObjectId], u32, (i64, u32));

fn file_change(left: FileFacts<'_>, right: FileFacts<'_>, options: DiffOptions) -> Option<Change> {
    if left.0 != right.0 || (options.mtime && left.2 != right.2) {
        Some(Change::Modified)
    } else if left.1 != right.1 {
        Some(Change::PermChanged)
    } else {
        None
    }
}

/// Every path that differs between the tree `a` and `checkout`'s folder
/// now, sorted by path bytes. Changed files are chunked to compare them;
/// nothing is stored.
pub fn diff_with_folder(
    engine: &Engine,
    a: ObjectId,
    checkout: &Checkout,
    options: DiffOptions,
) -> Result<Vec<(Vec<u8>, Change)>> {
    let mut recorded: BTreeMap<Vec<u8>, Entry> = BTreeMap::new();
    for item in engine.walk_tree(a) {
        let (path, entry) = item?;
        recorded.insert(path, entry);
    }
    let folder = scan(&checkout.path, &engine.scan_rules(checkout)?)?;
    let (now, unstable) = folder_entries(engine, checkout, folder.entries)?;

    let paths: std::collections::BTreeSet<&Vec<u8>> = recorded.keys().chain(now.keys()).collect();
    let mut retyped: HashSet<&[u8]> = HashSet::new();
    let mut changes = Vec::new();
    for path in paths {
        if has_ancestor_in(path, &retyped) {
            continue;
        }
        let change = match (recorded.get(path), now.get(path)) {
            (Some(_), None) => Some(Change::Deleted),
            (None, Some(_)) => Some(Change::Added),
            // A file that kept changing differs from anything recorded.
            (Some(Entry::File { .. }), Some(Entry::File { .. })) if unstable.contains(path) => {
                Some(Change::Modified)
            }
            (Some(left), Some(right)) => {
                let change = compare(left, right, options);
                if change == Some(Change::TypeChanged) {
                    retyped.insert(path);
                }
                change
            }
            (None, None) => None,
        };
        if let Some(change) = change {
            changes.push((path.clone(), change));
        }
    }
    Ok(changes)
}

fn has_ancestor_in(path: &[u8], set: &HashSet<&[u8]>) -> bool {
    let mut end = path.len();
    while let Some(slash) = path[..end].iter().rposition(|byte| *byte == b'/') {
        if set.contains(&path[..slash]) {
            return true;
        }
        end = slash;
    }
    false
}

/// A folder's entries by path, and the files that kept changing.
type FolderEntries = (BTreeMap<Vec<u8>, Entry>, HashSet<Vec<u8>>);

/// A folder entry turned into a tree entry, or a file that kept changing.
enum Seen {
    Entry(Vec<u8>, Entry),
    Unstable(Vec<u8>, Entry),
    Vanished,
}

/// The folder's entries as tree entries, with chunk lists from the stat
/// cache where it can be trusted and from chunking the file otherwise.
/// Also returns the files that kept changing while read.
fn folder_entries(
    engine: &Engine,
    checkout: &Checkout,
    entries: Vec<ScanEntry>,
) -> Result<FolderEntries> {
    let store = engine.store();
    let cache = store.db().stat_cache_for(&Engine::checkout_key(checkout))?;
    let params = &store.config().chunk;
    let keys = &store.crypto().keys;
    let seen: Vec<Seen> = entries
        .into_par_iter()
        .map(|entry| {
            let name = entry.path.clone();
            let mut stable = true;
            let converted = match entry.kind {
                // Folders are compared by mode only; the tree id is unused.
                EntryKind::Dir => Entry::Dir {
                    name: Vec::new(),
                    perm: entry.stat.perm,
                    tree: ObjectId::from_bytes([0; 32]),
                },
                EntryKind::Symlink => Entry::Symlink {
                    name: Vec::new(),
                    target: entry.symlink_target.clone().unwrap_or_default(),
                },
                EntryKind::File => {
                    let cached = cache
                        .get(&entry.path)
                        .filter(|row| cache_reusable(row, &entry.stat));
                    let (chunks, stat) = match cached {
                        Some(row) => (row.chunks.clone(), entry.stat),
                        None => {
                            let outcome = read_stable(
                                &checkout.path,
                                &entry.path,
                                &entry.stat,
                                |file, stat| {
                                    chunk_reader(
                                        file,
                                        stat.size,
                                        params,
                                        keys.chunk_keys(),
                                        keys.id_key(),
                                    )
                                    .map(|chunk| chunk.map(|chunk| chunk.id))
                                    .collect::<std::io::Result<Vec<_>>>()
                                },
                            )
                            .map_err(|source| RestoreError::Io {
                                path: crate::show(&entry.path),
                                source,
                            })?;
                            match outcome {
                                ReadOutcome::Read { value, stat } => (value, stat),
                                ReadOutcome::Unstable => {
                                    stable = false;
                                    (Vec::new(), entry.stat)
                                }
                                ReadOutcome::Vanished => return Ok(Seen::Vanished),
                            }
                        }
                    };
                    Entry::File {
                        name: Vec::new(),
                        perm: stat.perm,
                        mtime_sec: stat.mtime_ns.div_euclid(1_000_000_000),
                        mtime_nsec: stat.mtime_ns.rem_euclid(1_000_000_000) as u32,
                        size: stat.size,
                        chunks,
                    }
                }
            };
            Ok(if stable {
                Seen::Entry(name, converted)
            } else {
                Seen::Unstable(name, converted)
            })
        })
        .collect::<Result<_>>()?;
    let mut now = BTreeMap::new();
    let mut unstable = HashSet::new();
    for item in seen {
        match item {
            Seen::Entry(path, entry) => {
                now.insert(path, entry);
            }
            Seen::Unstable(path, entry) => {
                unstable.insert(path.clone());
                now.insert(path, entry);
            }
            Seen::Vanished => {}
        }
    }
    Ok((now, unstable))
}
