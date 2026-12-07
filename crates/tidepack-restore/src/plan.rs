//! `plan_restore`: compare the target tree with the folder and list the
//! operations, without changing anything on disk.

use std::collections::{HashMap, HashSet};

use rustix::fs::{FileType, Stat};
use tidepack_core::{Entry, ObjectId};
use tidepack_engine::{Checkout, Engine};
use tidepack_scan::{EntryKind, ScanEntry, cache_reusable, scan};

use crate::apply::is_temp_name;
use crate::safe::{check_path, perm_bits};
use crate::{Result, SafeRoot, depth, join, split_parent};

/// One file to write, or whose mode and mtime to fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileWrite {
    pub path: Vec<u8>,
    pub perm: u32,
    pub mtime_sec: i64,
    pub mtime_nsec: u32,
    pub size: u64,
    pub chunks: Vec<ObjectId>,
}

/// What a restore will do, worked out before anything changes.
#[derive(Debug, Clone, Default)]
pub struct RestorePlan {
    pub(crate) checkout_key: Vec<u8>,
    pub(crate) bound_settings: Option<(FileWrite, Vec<u8>)>,
    /// Existing folders made writable before anything else, with the mode
    /// to give them until the last op.
    pub(crate) unlock: Vec<(Vec<u8>, u32)>,
    /// Paths whose type changes, removed first, deepest first.
    pub(crate) remove: Vec<Vec<u8>>,
    /// Folders to create, parents first.
    pub(crate) mkdirs: Vec<Vec<u8>>,
    pub(crate) writes: Vec<FileWrite>,
    /// Files whose content is already right but whose mode or mtime isn't.
    pub(crate) fixups: Vec<(FileWrite, tidepack_scan::FileStat)>,
    pub(crate) symlinks: Vec<(Vec<u8>, Vec<u8>)>,
    /// In-scope paths not in the target, deepest first.
    pub(crate) deletes: Vec<Vec<u8>>,
    /// Folder modes to set last, deepest first.
    pub(crate) dir_perms: Vec<(Vec<u8>, u32)>,
    pub(crate) losses: Vec<Vec<u8>>,
    pub(crate) case_pairs: Vec<(Vec<u8>, Vec<u8>)>,
    pub(crate) bytes_to_write: u64,
    /// Temp files an interrupted restore left behind, removed first.
    pub(crate) stale_temps: Vec<Vec<u8>>,
}

impl RestorePlan {
    /// Paths snapshots don't track that the restore would delete. Applying
    /// refuses while this is non-empty, unless forced.
    pub fn out_of_scope_losses(&self) -> &[Vec<u8>] {
        &self.losses
    }

    /// Names in one target folder that differ only by case.
    pub fn case_pairs(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.case_pairs
    }

    pub fn files_to_write(&self) -> usize {
        self.writes.len() + usize::from(self.bound_settings.is_some())
    }

    pub fn bytes_to_write(&self) -> u64 {
        self.bytes_to_write
    }

    pub fn deletions(&self) -> &[Vec<u8>] {
        &self.deletes
    }

    /// Whether applying would change nothing.
    pub fn is_empty(&self) -> bool {
        self.bound_settings.is_none()
            && self.remove.is_empty()
            && self.stale_temps.is_empty()
            && self.mkdirs.is_empty()
            && self.writes.is_empty()
            && self.fixups.is_empty()
            && self.symlinks.is_empty()
            && self.deletes.is_empty()
            && self.dir_perms.is_empty()
    }
}

/// What is at a target path now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    File,
    Symlink,
    Dir,
}

struct Existing<'a> {
    kind: Kind,
    perm: u32,
    /// The scan's entry, if the path is in scope.
    scanned: Option<&'a ScanEntry>,
}

fn kind_of_stat(stat: &Stat) -> Kind {
    match FileType::from_raw_mode(stat.st_mode as _) {
        FileType::Directory => Kind::Dir,
        FileType::Symlink => Kind::Symlink,
        // Sockets and FIFOs are replaced like files.
        _ => Kind::File,
    }
}

fn kind_of_entry(entry: &ScanEntry) -> Kind {
    match entry.kind {
        EntryKind::File => Kind::File,
        EntryKind::Symlink => Kind::Symlink,
        EntryKind::Dir => Kind::Dir,
    }
}

/// Plan restoring `checkout`'s folder to the tree `target_root`.
pub fn plan_restore(
    engine: &Engine,
    checkout: &Checkout,
    target_root: ObjectId,
) -> Result<RestorePlan> {
    let store = engine.store();
    let rules = engine.scan_rules(checkout)?;
    let scanned = scan(&checkout.path, &rules)?;
    let protect = |path: &[u8], replaces_directory: bool| -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        let relative = std::path::Path::new(std::ffi::OsStr::from_bytes(path));
        for skip in &rules.skip_dirs {
            let skipped = std::path::Path::new(std::ffi::OsStr::from_bytes(skip));
            if relative.starts_with(skipped)
                || (replaces_directory && skipped.starts_with(relative))
            {
                return Err(crate::RestoreError::BadPath {
                    path: crate::show(path),
                    reason: "restore would change the protected store folder",
                });
            }
        }
        Ok(())
    };
    let current: HashMap<&[u8], &ScanEntry> = scanned
        .entries
        .iter()
        .map(|entry| (entry.path.as_slice(), entry))
        .collect();
    let checkout_key = Engine::checkout_key(checkout);
    let cache = store.db().stat_cache_for(&checkout_key)?;
    let root = SafeRoot::open(&checkout.path)?;

    let mut plan = RestorePlan {
        checkout_key,
        ..RestorePlan::default()
    };
    // The scan always skips restore's own temp names; any it saw were left
    // by a restore that was killed mid-write. Never a folder: restore makes
    // none under a temp name.
    for excluded in &scanned.excluded {
        let (_, name) = split_parent(&excluded.path);
        if is_temp_name(name)
            && root
                .lstat(&excluded.path)?
                .is_some_and(|stat| kind_of_stat(&stat) != Kind::Dir)
        {
            plan.stale_temps.push(excluded.path.clone());
        }
    }
    let mut target_paths: HashSet<Vec<u8>> = HashSet::new();
    // Folders created or replaced by this restore: nothing is under them yet.
    let mut fresh: HashSet<Vec<u8>> = HashSet::new();
    let mut names: HashMap<Vec<u8>, Vec<Vec<u8>>> = HashMap::new();

    for item in engine.walk_tree(target_root) {
        let (path, entry) = item?;
        check_path(&path, false)?;
        protect(&path, !matches!(entry, Entry::Dir { .. }))?;
        let (parent, name) = split_parent(&path);
        names
            .entry(parent.to_vec())
            .or_default()
            .push(name.to_vec());
        target_paths.insert(path.clone());

        let existing = if fresh.contains(parent) {
            None
        } else if let Some(scanned) = current.get(path.as_slice()) {
            Some(Existing {
                kind: kind_of_entry(scanned),
                perm: scanned.stat.perm,
                scanned: Some(scanned),
            })
        } else {
            root.lstat(&path)?.map(|stat| Existing {
                kind: kind_of_stat(&stat),
                perm: perm_bits(&stat),
                scanned: None,
            })
        };

        let settings = path == tidepack_engine::binding::WORKSPACE_FILE.as_bytes();
        if settings && !matches!(&entry, Entry::File { .. }) {
            return Err(crate::RestoreError::BadPath {
                path: crate::show(&path),
                reason: "workspace settings must be a regular file",
            });
        }
        let wanted = match &entry {
            Entry::File { .. } => Kind::File,
            Entry::Symlink { .. } => Kind::Symlink,
            Entry::Dir { .. } => Kind::Dir,
        };
        // Anything of another type is removed first. A file or symlink of
        // another type is renamed over, unless a folder must go there.
        let existing = match existing {
            Some(found)
                if found.kind != wanted && (found.kind == Kind::Dir || wanted == Kind::Dir) =>
            {
                plan.note_losses(&root, &path, &found, &current)?;
                plan.remove.push(path.clone());
                None
            }
            other => other,
        };

        match entry {
            Entry::Dir { perm, .. } => match existing {
                None => {
                    plan.mkdirs.push(path.clone());
                    plan.dir_perms.push((path.clone(), perm));
                    fresh.insert(path);
                }
                Some(found) => {
                    let locked = found.perm & 0o700 != 0o700;
                    if locked {
                        plan.unlock.push((path.clone(), found.perm | 0o700));
                    }
                    if locked || found.perm != perm {
                        plan.dir_perms.push((path, perm));
                    }
                }
            },
            Entry::File {
                perm,
                mtime_sec,
                mtime_nsec,
                size,
                chunks,
                ..
            } => {
                let write = FileWrite {
                    path,
                    perm,
                    mtime_sec,
                    mtime_nsec,
                    size,
                    chunks,
                };
                if settings {
                    let bytes = tidepack_engine::binding::stored_settings(store, &write.chunks)?;
                    if let Some(bound) = tidepack_engine::binding::rebind(
                        &bytes,
                        store.repo_id(),
                        &Default::default(),
                    )
                    .map_err(crate::io_at(&write.path))?
                    {
                        let mut write = write;
                        write.size = bound.len() as u64;
                        plan.bytes_to_write += write.size;
                        plan.bound_settings = Some((write, bound));
                        continue;
                    }
                }
                let same_content = existing
                    .as_ref()
                    .and_then(|found| found.scanned)
                    .filter(|scanned| scanned.kind == EntryKind::File)
                    .and_then(|scanned| {
                        let row = cache.get(&scanned.path)?;
                        (cache_reusable(row, &scanned.stat) && row.chunks == write.chunks)
                            .then_some(scanned)
                    });
                match same_content {
                    Some(scanned) => {
                        if scanned.stat.perm != perm || scanned.stat.mtime_ns != write.mtime_ns() {
                            plan.fixups.push((write, scanned.stat));
                        }
                    }
                    None => {
                        plan.bytes_to_write += write.size;
                        plan.writes.push(write);
                    }
                }
            }
            Entry::Symlink { target, .. } => {
                let same = existing
                    .as_ref()
                    .and_then(|found| found.scanned)
                    .and_then(|scanned| scanned.symlink_target.as_ref())
                    .is_some_and(|current| *current == target);
                if !same {
                    plan.symlinks.push((path, target));
                }
            }
        }
    }

    // In-scope paths the target doesn't have. Only the top of a removed
    // folder is listed; what's under it goes with it.
    let mut gone: HashSet<Vec<u8>> = plan.remove.iter().cloned().collect();
    for entry in &scanned.entries {
        if target_paths.contains(&entry.path) || has_gone_ancestor(&entry.path, &gone) {
            continue;
        }
        if entry.path == tidepack_engine::binding::WORKSPACE_FILE.as_bytes() {
            continue;
        }
        protect(&entry.path, true)?;
        if entry.kind == EntryKind::Dir {
            let found = Existing {
                kind: Kind::Dir,
                perm: entry.stat.perm,
                scanned: Some(entry),
            };
            plan.note_losses(&root, &entry.path, &found, &current)?;
            gone.insert(entry.path.clone());
        }
        plan.deletes.push(entry.path.clone());
    }

    plan.remove
        .sort_by_key(|path| std::cmp::Reverse(depth(path)));
    plan.deletes
        .sort_by_key(|path| std::cmp::Reverse(depth(path)));
    plan.dir_perms
        .sort_by_key(|(path, _)| std::cmp::Reverse(depth(path)));
    plan.losses.sort();
    plan.losses.dedup();
    plan.case_pairs = case_pairs(names);
    Ok(plan)
}

impl FileWrite {
    pub(crate) fn mtime_ns(&self) -> i64 {
        self.mtime_sec
            .saturating_mul(1_000_000_000)
            .saturating_add(i64::from(self.mtime_nsec))
    }
}

impl RestorePlan {
    /// Out-of-scope paths lost by removing `path`: everything there that
    /// the scan didn't list.
    fn note_losses(
        &mut self,
        root: &SafeRoot,
        path: &[u8],
        found: &Existing<'_>,
        current: &HashMap<&[u8], &ScanEntry>,
    ) -> Result<()> {
        if found.scanned.is_none() {
            self.losses.push(path.to_vec());
        }
        if found.kind == Kind::Dir {
            self.losses.extend(
                root.list_all(path)?
                    .into_iter()
                    .filter(|inside| !current.contains_key(inside.as_slice())),
            );
        }
        Ok(())
    }
}

fn has_gone_ancestor(path: &[u8], gone: &HashSet<Vec<u8>>) -> bool {
    let mut end = path.len();
    while let Some(slash) = path[..end].iter().rposition(|byte| *byte == b'/') {
        if gone.contains(&path[..slash]) {
            return true;
        }
        end = slash;
    }
    false
}

/// Names in one folder that a case-insensitive filesystem would treat as
/// the same. Folding is Unicode lower-casing for UTF-8 names and ASCII
/// lower-casing otherwise; names are never normalised.
fn case_pairs(names: HashMap<Vec<u8>, Vec<Vec<u8>>>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut pairs = Vec::new();
    for (folder, list) in names {
        let mut seen: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
        for name in list {
            let folded = match std::str::from_utf8(&name) {
                Ok(text) => text.to_lowercase().into_bytes(),
                Err(_) => name.to_ascii_lowercase(),
            };
            if let Some(first) = seen.get(&folded) {
                pairs.push((join(&folder, first), join(&folder, &name)));
            } else {
                seen.insert(folded, name);
            }
        }
    }
    pairs.sort();
    pairs
}
