//! `apply_restore`: run a plan's checks, then its operations in the fixed
//! order, then record stat-cache rows for what was written.

use std::collections::HashMap;
use std::fs::{File, FileTimes, Permissions};
use std::io::Write;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;
use rustix::fs::{AtFlags, Mode, OFlags};
use tidepack_engine::{Checkout, Engine};
use tidepack_scan::{FileStat, now_ns};
use tidepack_store::{CommitRequest, StatRow, Store};

use crate::fork::ForkSource;
use crate::plan::FileWrite;
use crate::{RestoreError, RestorePlan, Result, SafeRoot, io_at, show, split_parent};

/// Temp names keep at most this much of the real name, so they stay under
/// the 255-byte name limit.
const TEMP_NAME_KEEP: usize = 200;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RestoreOptions {
    /// Delete out-of-scope files the restore would otherwise refuse to.
    pub force: bool,
    /// fsync every file and folder written.
    pub durable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreStats {
    pub files_written: u64,
    pub bytes_written: u64,
    /// Files whose content was right and only mode or mtime was fixed.
    pub files_fixed: u64,
    pub symlinks_written: u64,
    pub folders_created: u64,
    pub paths_deleted: u64,
}

/// Apply `plan` to `checkout`'s folder. Every check runs before the first
/// change; a failed check changes nothing.
pub fn apply_restore(
    engine: &Engine,
    checkout: &Checkout,
    plan: &RestorePlan,
    options: &RestoreOptions,
) -> Result<RestoreStats> {
    let (stats, rows) = apply_plan(engine, checkout, plan, options, None)?;
    if !rows.is_empty() {
        let txn = engine.store().begin_write()?;
        txn.commit(CommitRequest {
            snapshot: None,
            ref_update: None,
            stat_cache: rows,
            checkout: None,
            ..CommitRequest::default()
        })?;
    }
    Ok(stats)
}

/// Run `plan`; returns the stats and the stat-cache rows to record. With a
/// `source`, files it still holds unchanged are cloned or copied from it
/// instead of read from the store.
pub(crate) fn apply_plan(
    engine: &Engine,
    checkout: &Checkout,
    plan: &RestorePlan,
    options: &RestoreOptions,
    source: Option<&ForkSource<'_>>,
) -> Result<(RestoreStats, Vec<StatRow>)> {
    if !plan.losses.is_empty() && !options.force {
        return Err(RestoreError::OutOfScopeLosses {
            paths: plan.losses.clone(),
        });
    }
    let root = SafeRoot::open(&checkout.path)?;
    if !plan.case_pairs.is_empty() && case_insensitive(&root)? {
        return Err(RestoreError::CaseCollision {
            pairs: plan.case_pairs.clone(),
        });
    }
    let free = free_bytes(&root)?;
    if plan.bytes_to_write > free {
        return Err(RestoreError::NoSpace {
            needed: plan.bytes_to_write,
            available: free,
        });
    }

    let mut stats = RestoreStats::default();
    for (path, mode) in &plan.unlock {
        set_mode(&root.open_dir(path)?, *mode, path)?;
    }
    // 1. Temp files a killed restore left, then paths whose type changes.
    for path in &plan.stale_temps {
        root.remove_all(path)?;
        sync_parent(&root, path, options.durable)?;
    }
    for path in &plan.remove {
        root.remove_all(path)?;
        sync_parent(&root, path, options.durable)?;
    }
    // 2. Folders, created 0o700; their real mode is set last.
    for path in &plan.mkdirs {
        root.mkdir_all(path)?;
        sync_parent(&root, path, options.durable)?;
        stats.folders_created += 1;
    }
    // 3. Files, in parallel, in the order their first chunks sit in packs.
    let store = engine.store();
    let ordered = pack_order(store, &plan.writes)?;
    let written = AtomicU64::new(0);
    let done = AtomicU64::new(0);
    let half = (ordered.len() as u64).div_ceil(2);
    let mut rows: Vec<StatRow> = ordered
        .par_iter()
        .map(|file| {
            let copied = match source {
                Some(source) => source.write(&root, file, options.durable)?,
                None => None,
            };
            let stat = match copied {
                Some(stat) => stat,
                None => write_file(store, &root, file, options.durable)?,
            };
            written.fetch_add(file.size, Ordering::Relaxed);
            if done.fetch_add(1, Ordering::Relaxed) + 1 == half {
                tidepack_store::failpoint("restore.after_some_files");
            }
            Ok(row(plan, file, stat))
        })
        .collect::<Result<_>>()?;
    stats.files_written = ordered.len() as u64;
    stats.bytes_written = written.into_inner();
    if let Some((file, bytes)) = &plan.bound_settings {
        write_with(&root, file, true, |out| {
            out.write_all(bytes).map_err(io_at(&file.path))?;
            Ok(bytes.len() as u64)
        })?;
        stats.bytes_written += file.size;
        stats.files_written += 1;
    }
    for (file, expected) in &plan.fixups {
        if fix_file(&root, file, expected, options.durable)? {
            stats.files_fixed += 1;
        } else {
            let stat = write_file(store, &root, file, options.durable)?;
            rows.push(row(plan, file, stat));
            stats.files_written += 1;
            stats.bytes_written += file.size;
        }
    }
    // 4. Symlinks.
    for (path, target) in &plan.symlinks {
        write_symlink(&root, path, target, options.durable)?;
        stats.symlinks_written += 1;
    }
    // 5. In-scope paths the target doesn't have.
    for path in &plan.deletes {
        root.remove_all(path)?;
        sync_parent(&root, path, options.durable)?;
        stats.paths_deleted += 1;
    }
    // 6. Folder modes, deepest first, so a read-only folder is locked only
    // once its children are in place.
    for (path, mode) in &plan.dir_perms {
        let dir = root.open_dir(path)?;
        set_mode(&dir, *mode, path)?;
        if options.durable {
            sync_dir(&dir, path)?;
        }
    }
    Ok((stats, rows))
}

fn row(plan: &RestorePlan, file: &FileWrite, (stat, cached_at_ns): (FileStat, i64)) -> StatRow {
    StatRow {
        checkout: plan.checkout_key.clone(),
        path: file.path.clone(),
        size: stat.size,
        mtime_ns: stat.mtime_ns,
        ctime_ns: stat.ctime_ns,
        ino: stat.ino,
        dev: stat.dev,
        perm: stat.perm,
        chunks: file.chunks.clone(),
        cached_at_ns,
    }
}

/// Files sorted by where their first chunk is stored, so reads run through
/// each pack almost in order. Empty files come first.
fn pack_order<'a>(store: &Store, files: &'a [FileWrite]) -> Result<Vec<&'a FileWrite>> {
    let firsts: Vec<_> = files
        .iter()
        .filter_map(|file| file.chunks.first().copied())
        .collect();
    let found = store.db().lookup_many(&firsts)?;
    let locations: HashMap<_, _> = firsts.iter().zip(found).collect();
    let mut ordered: Vec<&FileWrite> = files.iter().collect();
    ordered.sort_by_cached_key(|file| {
        file.chunks
            .first()
            .and_then(|id| locations.get(id).cloned().flatten())
            .map(|location| (location.pack_id.0, location.pack_offset))
    });
    Ok(ordered)
}

fn sync_dir(dir: &OwnedFd, path: &[u8]) -> Result<()> {
    rustix::fs::fsync(dir).map_err(|errno| io_at(path)(errno.into()))
}

fn sync_parent(root: &SafeRoot, path: &[u8], durable: bool) -> Result<()> {
    if durable {
        let parent = split_parent(path).0;
        sync_dir(&root.open_dir(parent)?, parent)?;
    }
    Ok(())
}

/// A temp file or link, removed on drop unless it was renamed into place.
struct TempName<'d> {
    parent: &'d OwnedFd,
    name: Vec<u8>,
    armed: bool,
}

impl Drop for TempName<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = rustix::fs::unlinkat(self.parent, &self.name, AtFlags::empty());
        }
    }
}

const TEMP_MARK: &[u8] = b".tidepack-tmp-";

/// Whether `name` is exactly a name [`temp_name`] makes.
pub(crate) fn is_temp_name(name: &[u8]) -> bool {
    let Some(rest) = name.strip_prefix(b".") else {
        return false;
    };
    let Some(split) = rest.len().checked_sub(TEMP_MARK.len() + 8) else {
        return false;
    };
    let (kept, tail) = rest.split_at(split);
    (1..=TEMP_NAME_KEEP).contains(&kept.len())
        && tail.starts_with(TEMP_MARK)
        && tail[TEMP_MARK.len()..]
            .iter()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// `.<name>.tidepack-tmp-<8 hex>`, next to the target.
fn temp_name(name: &[u8]) -> Result<Vec<u8>> {
    let mut random = [0u8; 4];
    getrandom::fill(&mut random).map_err(|error| RestoreError::Io {
        path: show(name),
        source: std::io::Error::other(error.to_string()),
    })?;
    let kept = &name[..name.len().min(TEMP_NAME_KEEP)];
    Ok([b".", kept, TEMP_MARK, hex::encode(random).as_bytes()].concat())
}

fn create_temp<'d, T>(
    parent: &'d OwnedFd,
    name: &[u8],
    path: &[u8],
    mut create: impl FnMut(&[u8]) -> rustix::io::Result<T>,
) -> Result<(TempName<'d>, T)> {
    for _ in 0..16 {
        let candidate = temp_name(name)?;
        match create(&candidate) {
            Ok(value) => {
                return Ok((
                    TempName {
                        parent,
                        name: candidate,
                        armed: true,
                    },
                    value,
                ));
            }
            Err(rustix::io::Errno::EXIST) => continue,
            Err(errno) => return Err(io_at(path)(errno.into())),
        }
    }
    Err(io_at(path)(rustix::io::Errno::EXIST.into()))
}

/// Write one file from the store to a temp name, check its size, set mode
/// and mtime, and rename it into place. Returns its stats and the
/// stat-cache time.
fn write_file(
    store: &Store,
    root: &SafeRoot,
    file: &FileWrite,
    durable: bool,
) -> Result<(FileStat, i64)> {
    write_with(root, file, durable, |out| {
        let mut got = 0u64;
        for id in &file.chunks {
            let bytes = store.get(id)?;
            out.write_all(&bytes).map_err(io_at(&file.path))?;
            got += bytes.len() as u64;
        }
        Ok(got)
    })
}

/// The temp-name, size-check, mode, mtime and rename rules for one file;
/// `fill` writes the content and returns how many bytes it wrote.
pub(crate) fn write_with(
    root: &SafeRoot,
    file: &FileWrite,
    durable: bool,
    fill: impl FnOnce(&mut File) -> Result<u64>,
) -> Result<(FileStat, i64)> {
    let (parent_path, name) = split_parent(&file.path);
    let parent = root.open_dir(parent_path)?;
    let (mut temp, fd) = create_temp(&parent, name, &file.path, |candidate| {
        rustix::fs::openat(
            &parent,
            candidate,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
    })?;
    let mut out = File::from(fd);
    let at = io_at(&file.path);
    let got = fill(&mut out)?;
    // Never rename a short or long file into place.
    if got != file.size {
        return Err(RestoreError::SizeMismatch {
            path: show(&file.path),
            expected: file.size,
            got,
        });
    }
    finish(&out, file).map_err(io_at(&file.path))?;
    if durable {
        out.sync_all().map_err(io_at(&file.path))?;
    }
    let cached_at = now_ns();
    rustix::fs::renameat(&parent, &temp.name, &parent, name).map_err(|errno| at(errno.into()))?;
    temp.armed = false;
    if durable {
        sync_dir(&parent, parent_path)?;
    }
    // Renaming changes ctime, so the stats are read after it, from the
    // still-open file.
    let metadata = out.metadata().map_err(io_at(&file.path))?;
    Ok((FileStat::from_metadata(&metadata), cached_at))
}

/// Fix mode and mtime of a file whose content is already right. Returns false
/// if the file no longer matches the scan, the caller rewrites it.
fn fix_file(root: &SafeRoot, file: &FileWrite, expected: &FileStat, durable: bool) -> Result<bool> {
    let (parent_path, name) = split_parent(&file.path);
    let parent = root.open_dir(parent_path)?;
    let Ok(fd) = rustix::fs::openat(
        &parent,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return Ok(false);
    };
    let opened = File::from(fd);
    let metadata = opened.metadata().map_err(io_at(&file.path))?;
    if !metadata.is_file() || FileStat::from_metadata(&metadata) != *expected {
        return Ok(false);
    }
    finish(&opened, file).map_err(io_at(&file.path))?;
    if durable {
        opened.sync_all().map_err(io_at(&file.path))?;
    }
    Ok(true)
}

/// Mode, then mtime: the mtime must be the last change to the file.
fn finish(out: &File, file: &FileWrite) -> std::io::Result<()> {
    out.set_permissions(Permissions::from_mode(file.perm))?;
    out.set_times(FileTimes::new().set_modified(system_time(file.mtime_sec, file.mtime_nsec)))
}

fn system_time(sec: i64, nsec: u32) -> SystemTime {
    let base = if sec >= 0 {
        UNIX_EPOCH.checked_add(Duration::from_secs(sec.unsigned_abs()))
    } else {
        UNIX_EPOCH.checked_sub(Duration::from_secs(sec.unsigned_abs()))
    };
    base.and_then(|time| time.checked_add(Duration::from_nanos(u64::from(nsec))))
        .unwrap_or(UNIX_EPOCH)
}

/// Create the link under a temp name, then rename it over whatever is there.
fn write_symlink(root: &SafeRoot, path: &[u8], target: &[u8], durable: bool) -> Result<()> {
    let (parent_path, name) = split_parent(path);
    let parent = root.open_dir(parent_path)?;
    let (mut temp, ()) = create_temp(&parent, name, path, |candidate| {
        rustix::fs::symlinkat(target, &parent, candidate)
    })?;
    rustix::fs::renameat(&parent, &temp.name, &parent, name)
        .map_err(|errno| io_at(path)(errno.into()))?;
    temp.armed = false;
    if durable {
        sync_dir(&parent, parent_path)?;
    }
    Ok(())
}

fn set_mode(dir: &OwnedFd, mode: u32, path: &[u8]) -> Result<()> {
    rustix::fs::fchmod(dir, Mode::from_raw_mode(mode as _))
        .map_err(|errno| io_at(path)(errno.into()))
}

/// Create a probe file and look for it under its upper-case name.
fn case_insensitive(root: &SafeRoot) -> Result<bool> {
    let dir = root.open_dir(b"")?;
    let (probe, fd) = create_temp(&dir, b"tidepack-case-probe", b"", |candidate| {
        rustix::fs::openat(
            &dir,
            candidate,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )
    })?;
    drop(fd);
    let upper = probe.name.to_ascii_uppercase();
    let folds = rustix::fs::statat(&dir, &upper, AtFlags::SYMLINK_NOFOLLOW).is_ok();
    drop(probe);
    Ok(folds)
}

fn free_bytes(root: &SafeRoot) -> Result<u64> {
    let dir = root.open_dir(b"")?;
    let stats = rustix::fs::fstatvfs(&dir).map_err(|errno| io_at(b"")(errno.into()))?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}
