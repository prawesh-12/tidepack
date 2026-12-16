//! The baseline a guarded restore is checked against: strict folder
//! comparison for [`verify_baseline`], and displaced-entry verification
//! at publication time for `apply_restore_guarded`.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;

use rayon::prelude::*;
use rustix::fs::{AtFlags, FileType, Mode, OFlags, RenameFlags, statat};
use rustix::io::Errno;
use tidepack_chunk::chunk_reader;
use tidepack_core::{Entry, ObjectId};
use tidepack_engine::{Checkout, Engine};
use tidepack_scan::{EntryKind, FileStat, ReadOutcome, ScanWarning, read_stable, scan};
use tidepack_store::Store;

use crate::safe::perm_bits;
use crate::{RestoreError, Result, SafeRoot, io_at, join, show};

/// What a folder held when it was saved for a guarded restore, by path.
#[derive(Debug)]
pub(crate) struct Guard {
    entries: HashMap<Vec<u8>, Entry>,
    root_identity: Option<(u64, u64)>,
}

impl Guard {
    pub(crate) fn new(
        engine: &Engine,
        baseline_snapshot: Option<ObjectId>,
        root_identity: Option<(u64, u64)>,
    ) -> Result<Self> {
        Ok(Self {
            entries: baseline_entries(engine, baseline_snapshot)?,
            root_identity,
        })
    }

    pub(crate) fn expected(&self, path: &[u8]) -> Option<&Entry> {
        self.entries.get(path)
    }

    pub(crate) fn check_root(&self, root: &SafeRoot) -> Result<()> {
        if let Some(expected) = self.root_identity
            && root.identity()? != expected
        {
            return Err(RestoreError::DestinationChanged {
                paths: vec![b".".to_vec()],
            });
        }
        Ok(())
    }
}

fn baseline_entries(
    engine: &Engine,
    baseline_snapshot: Option<ObjectId>,
) -> Result<HashMap<Vec<u8>, Entry>> {
    let mut entries = HashMap::new();
    if let Some(snapshot) = baseline_snapshot {
        let root = engine.store().get_snapshot(&snapshot)?.root;
        for item in engine.walk_tree(root) {
            let (path, entry) = item?;
            entries.insert(path, entry);
        }
    }
    Ok(entries)
}

/// Compare `checkout`'s folder strictly with the baseline snapshot
/// `baseline_snapshot` (no in-scope paths when `None`): bytes are chunked
/// afresh — the stat cache is never trusted — and modes, types and
/// symlink targets must match too. Unstable, unreadable or skipped
/// paths count as differences. `root_identity` is the folder's
/// (device, inode) when it was bound; a missing folder matches only an
/// absent baseline. A baseline snapshot the store no longer holds is
/// an error, never a match.
pub fn verify_baseline(
    engine: &Engine,
    checkout: &Checkout,
    baseline_snapshot: Option<ObjectId>,
    root_identity: Option<(u64, u64)>,
) -> Result<()> {
    let changed = |paths: Vec<Vec<u8>>| RestoreError::DestinationChanged { paths };
    match std::fs::symlink_metadata(&checkout.path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if baseline_snapshot.is_none() && root_identity.is_none() {
                return Ok(());
            }
            return Err(changed(vec![b".".to_vec()]));
        }
        Err(error) => {
            return Err(RestoreError::Io {
                path: checkout.path.display().to_string(),
                source: error,
            });
        }
    }

    let root = SafeRoot::open(&checkout.path)?;
    let mut mismatches: Vec<Vec<u8>> = Vec::new();
    if let Some(expected) = root_identity
        && root.identity()? != expected
    {
        mismatches.push(b".".to_vec());
    }
    let scanned = scan(&checkout.path, &engine.scan_rules(checkout)?)?;
    for warning in &scanned.warnings {
        mismatches.push(match warning {
            ScanWarning::Special { path, .. }
            | ScanWarning::MountPoint { path }
            | ScanWarning::Unreadable { path, .. } => path.clone(),
        });
    }

    let baseline = baseline_entries(engine, baseline_snapshot)?;
    let current: HashMap<&[u8], &tidepack_scan::ScanEntry> = scanned
        .entries
        .iter()
        .map(|entry| (entry.path.as_slice(), entry))
        .collect();

    let baseline_list: Vec<(&Vec<u8>, &Entry)> = baseline.iter().collect();
    let mut broken: Vec<Vec<u8>> = baseline_list
        .par_iter()
        .filter_map(|(path, entry)| {
            let seen = current.get(path.as_slice());
            let matches = match (entry, seen) {
                (Entry::Dir { perm, .. }, Some(found)) => {
                    found.kind == EntryKind::Dir && found.stat.perm == *perm
                }
                (
                    Entry::File {
                        perm, size, chunks, ..
                    },
                    Some(found),
                ) => {
                    found.kind == EntryKind::File
                        && found.stat.perm == *perm
                        && found.stat.size == *size
                        && fresh_chunks(engine, checkout, found).is_some_and(|ids| ids == *chunks)
                }
                (Entry::Symlink { target, .. }, Some(found)) => {
                    found.kind == EntryKind::Symlink
                        && found.symlink_target.as_deref() == Some(target.as_slice())
                }
                _ => false,
            };
            (!matches).then(|| (*path).clone())
        })
        .collect();
    mismatches.append(&mut broken);

    let extra: Vec<Vec<u8>> = scanned
        .entries
        .iter()
        .filter(|entry| !baseline.contains_key(&entry.path))
        .map(|entry| entry.path.clone())
        .collect();
    mismatches.extend(extra);

    if mismatches.is_empty() {
        Ok(())
    } else {
        mismatches.sort();
        mismatches.dedup();
        Err(changed(mismatches))
    }
}

/// Chunk a file now, ignoring any stat-cache row. `None` when it
/// vanished, kept changing, or could not be read.
fn fresh_chunks(
    engine: &Engine,
    checkout: &Checkout,
    found: &tidepack_scan::ScanEntry,
) -> Option<Vec<ObjectId>> {
    let store = engine.store();
    let params = &store.config().chunk;
    let keys = &store.crypto().keys;
    let outcome = read_stable(&checkout.path, &found.path, &found.stat, |file, stat| {
        chunk_reader(file, stat.size, params, keys.chunk_keys(), keys.id_key())
            .map(|chunk| chunk.map(|chunk| chunk.id))
            .collect::<io::Result<Vec<_>>>()
    })
    .ok()?;
    match outcome {
        ReadOutcome::Read { value, .. } => Some(value),
        ReadOutcome::Unstable | ReadOutcome::Vanished => None,
    }
}

/// Whether the entry `name` in `parent` is exactly the baseline entry
/// `expected`: kind, mode, size and chunked bytes for a file; kind and
/// target for a symlink. `None` expects absence. Anything unreadable
/// or still changing does not match.
pub(crate) fn entry_matches(
    parent: &OwnedFd,
    name: &[u8],
    expected: Option<&Entry>,
    store: &Store,
) -> bool {
    let stat = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return expected.is_none(),
        Err(_) => return false,
    };
    let Some(expected) = expected else {
        return false;
    };
    match expected {
        Entry::File {
            perm, size, chunks, ..
        } => {
            if FileType::from_raw_mode(stat.st_mode as _) != FileType::RegularFile
                || perm_bits(&stat) != *perm
                || !u64::try_from(stat.st_size).is_ok_and(|actual| actual == *size)
            {
                return false;
            }
            let Ok(fd) = rustix::fs::openat(
                parent,
                name,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            ) else {
                return false;
            };
            let mut file = File::from(fd);
            let Ok(before) = file.metadata().map(|meta| FileStat::from_metadata(&meta)) else {
                return false;
            };
            let params = &store.config().chunk;
            let keys = &store.crypto().keys;
            let ids: io::Result<Vec<ObjectId>> = chunk_reader(
                &mut file,
                before.size,
                params,
                keys.chunk_keys(),
                keys.id_key(),
            )
            .map(|chunk| chunk.map(|chunk| chunk.id))
            .collect();
            let Ok(ids) = ids else {
                return false;
            };
            let after = file.metadata().map(|meta| FileStat::from_metadata(&meta));
            ids == *chunks && after.is_ok_and(|stat| stat == before)
        }
        Entry::Symlink { target, .. } => {
            FileType::from_raw_mode(stat.st_mode as _) == FileType::Symlink
                && rustix::fs::readlinkat(parent, name, Vec::new())
                    .is_ok_and(|found| found.as_bytes() == target.as_slice())
        }
        Entry::Dir { .. } => false,
    }
}

/// Whether the whole folder subtree at `displaced` (relative to the
/// workspace root) is exactly the baseline subtree at `base`.
pub(crate) fn dir_matches(
    root: &SafeRoot,
    displaced: &[u8],
    base: &[u8],
    guard: &Guard,
    store: &Store,
) -> bool {
    let Some(Entry::Dir { perm, .. }) = guard.expected(base) else {
        return false;
    };
    let Ok(Some(stat)) = root.lstat(displaced) else {
        return false;
    };
    if FileType::from_raw_mode(stat.st_mode as _) != FileType::Directory
        || perm_bits(&stat) != *perm
    {
        return false;
    }
    let Ok(listed) = root.list_all(displaced) else {
        return false;
    };
    let mut actual: HashSet<Vec<u8>> = HashSet::new();
    for path in &listed {
        let Some(suffix) = path.strip_prefix(displaced) else {
            return false;
        };
        actual.insert(join(base, suffix.strip_prefix(b"/").unwrap_or(suffix)));
    }
    let mut expected: HashSet<Vec<u8>> = HashSet::new();
    for key in guard.entries.keys() {
        if key == base
            || (key.len() > base.len()
                && key.starts_with(base)
                && key.get(base.len()) == Some(&b'/'))
        {
            expected.insert(key.clone());
        }
    }
    // Entries below `base` itself, plus `base` (checked above).
    expected.remove(base);
    if actual.len() != expected.len() || !actual.iter().all(|path| expected.contains(path)) {
        return false;
    }
    for path in &actual {
        let Some(entry) = guard.expected(path) else {
            return false;
        };
        let target = displaced_target(displaced, base, path);
        match entry {
            Entry::Dir { perm, .. } => {
                let Ok(Some(stat)) = root.lstat(&target) else {
                    return false;
                };
                if FileType::from_raw_mode(stat.st_mode as _) != FileType::Directory
                    || perm_bits(&stat) != *perm
                {
                    return false;
                }
            }
            Entry::File { .. } | Entry::Symlink { .. } => {
                let Ok(found) = displaced_parent(root, &target) else {
                    return false;
                };
                let (parent, name) = found;
                if !entry_matches(&parent, &name, Some(entry), store) {
                    return false;
                }
            }
        }
    }
    true
}

fn displaced_target(displaced: &[u8], base: &[u8], path: &[u8]) -> Vec<u8> {
    let suffix = path.strip_prefix(base).unwrap_or(b"");
    join(displaced, suffix.strip_prefix(b"/").unwrap_or(suffix))
}

fn displaced_parent(root: &SafeRoot, path: &[u8]) -> Result<(OwnedFd, Vec<u8>)> {
    root.open_parent(path)
}

/// A fresh `.<name>.tidepack-kept-<16 hex>` name in `parent` that does
/// not exist there yet.
pub(crate) fn kept_name(parent: &OwnedFd, name: &[u8], path: &[u8]) -> Result<Vec<u8>> {
    let kept = name[..name.len().min(200)].to_vec();
    for _ in 0..16 {
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(|error| RestoreError::Io {
            path: show(path),
            source: io::Error::other(error.to_string()),
        })?;
        let candidate = [
            b".",
            kept.as_slice(),
            b".tidepack-kept-",
            hex::encode(random).as_bytes(),
        ]
        .concat();
        match statat(parent, &candidate, AtFlags::SYMLINK_NOFOLLOW) {
            Err(Errno::NOENT) => return Ok(candidate),
            Ok(_) => continue,
            Err(errno) => return Err(io_at(path)(errno.into())),
        }
    }
    Err(io_at(path)(io::Error::from(io::ErrorKind::AlreadyExists)))
}

/// Atomically exchange two names in one folder. Platforms without it
/// refuse the guarded replacement instead of falling back to rename.
pub(crate) fn exchange(parent: &OwnedFd, first: &[u8], second: &[u8], path: &[u8]) -> Result<()> {
    exchange_inner(parent, first, second).map_err(|error| match error.kind() {
        io::ErrorKind::Unsupported => RestoreError::Io {
            path: show(path),
            source: io::Error::new(
                io::ErrorKind::Unsupported,
                "guarded replacement needs atomic rename exchange on this filesystem",
            ),
        },
        _ => io_at(path)(error),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange_inner(parent: &OwnedFd, first: &[u8], second: &[u8]) -> io::Result<()> {
    rustix::fs::renameat_with(parent, first, parent, second, RenameFlags::EXCHANGE).map_err(
        |error| match error {
            Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL => io::Error::new(
                io::ErrorKind::Unsupported,
                "session replacement needs atomic rename exchange on this filesystem",
            ),
            other => other.into(),
        },
    )
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exchange_inner(_parent: &OwnedFd, _first: &[u8], _second: &[u8]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "guarded replacement needs atomic rename exchange on this platform",
    ))
}

/// The workspace-relative path of `name` under `parent_path`.
pub(crate) fn child_path(parent_path: &[u8], name: &[u8]) -> Vec<u8> {
    join(parent_path, name)
}
