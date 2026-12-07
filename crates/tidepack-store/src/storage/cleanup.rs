//! Guarded removal on file and SSH stores.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::TransactionBehavior;
use rustix::fs::{AtFlags, FileType, FlockOperation, flock};

use super::{
    GcSweepOutcome, PackId, RemoteRef, RepoId, StorageSide, StoreDirs, open_dir, unsafe_path,
};
use crate::dirs::fsync_dir;
use crate::error::{Result, StoreError};

/// Digest covering each hidden name, version and sealed record.
pub fn ref_set_digest(refs: &[RemoteRef]) -> [u8; 32] {
    let mut rows: Vec<_> = refs.iter().collect();
    rows.sort_unstable_by_key(|row| row.hidden);
    let mut hasher = blake3::Hasher::new();
    for row in rows {
        hasher.update(&row.hidden.0);
        hasher.update(&row.version.to_be_bytes());
        hasher.update(blake3::hash(&row.sealed).as_bytes());
    }
    *hasher.finalize().as_bytes()
}

/// BLAKE3 of the sorted, fixed-width physical pack IDs.
pub fn pack_set_digest(packs: &[PackId]) -> [u8; 32] {
    let mut packs = packs.to_vec();
    packs.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for pack in packs {
        hasher.update(&pack.0);
    }
    *hasher.finalize().as_bytes()
}

/// The minimum grace that remote storage applies to a pack, including
/// requests from clients that send a shorter duration.
pub fn remote_grace_ms(requested_ms: u64) -> u64 {
    requested_ms.max(3_600_000)
}

impl StorageSide {
    /// Evaluate marks, grace and active leases without mutating the repository.
    /// Destructive callers must hold the store lock and validate their ref set.
    pub fn preview_sweep(&self, packs: &[PackId], grace_ms: u64) -> Result<GcSweepOutcome> {
        let now_ms = crate::store::now_ms();
        let grace_ms = remote_grace_ms(grace_ms);
        let marks: std::collections::HashMap<_, _> = self.gc_marks(packs)?.into_iter().collect();
        let mut present = self
            .db
            .conn()
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM packs WHERE pack_id=?1)")?;
        let leased = !self.live_leases()?.is_empty();
        let mut eligible = Vec::new();
        let mut kept = Vec::new();
        for pack in packs {
            let reason = match marks.get(pack) {
                _ if !present.query_row([pack.0.as_slice()], |r| r.get::<_, bool>(0))? => {
                    "not found"
                }
                None => "not marked",
                Some(marked) if now_ms.saturating_sub(*marked) < grace_ms => "grace",
                Some(_) if leased => "lease",
                Some(_) => {
                    eligible.push(*pack);
                    continue;
                }
            };
            kept.push((*pack, reason.to_owned()));
        }
        Ok((eligible, kept))
    }

    pub(super) fn has_pending_unlinks(&self) -> Result<bool> {
        Ok(self.db.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM meta WHERE key GLOB 'gc_unlink:*')",
            [],
            |r| r.get(0),
        )?)
    }

    // The caller holds store.lock. A reupload can already have restored the
    // row, even if it came from a writer unaware of the unlink journal.
    pub(super) fn finish_unlinks(&self) -> Result<()> {
        let conn = self.db.conn();
        let keys = conn
            .prepare("SELECT key FROM meta WHERE key GLOB 'gc_unlink:*'")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for key in keys {
            let pack: PackId = key["gc_unlink:".len()..]
                .parse()
                .map_err(|_| StoreError::corrupt(None, None, "invalid pending unlink pack ID"))?;
            if self.has_packs(&[pack])? == [false] {
                let name = pack.to_string();
                let dir = self.dir(&["packs", &name[..2]], false);
                match dir {
                    Ok(dir) => {
                        match rustix::fs::unlinkat(
                            &dir,
                            format!("{name}.pack"),
                            rustix::fs::AtFlags::empty(),
                        ) {
                            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                            Err(e) => return Err(e.into()),
                        }
                        File::from(dir).sync_all()?;
                    }
                    Err(StoreError::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            conn.execute("DELETE FROM meta WHERE key=?1", [key])?;
        }
        Ok(())
    }

    /// Remove only packs checked against this exact ref observation.
    pub fn gc_sweep(
        &mut self,
        packs: &[PackId],
        grace_ms: u64,
        expected_refs: &[u8; 32],
    ) -> Result<GcSweepOutcome> {
        self.db.check_writable()?;
        let _lock = self.lock()?;
        if &ref_set_digest(&self.list_refs()?) != expected_refs {
            return Ok((
                Vec::new(),
                packs
                    .iter()
                    .map(|p| (*p, "refs changed".to_owned()))
                    .collect(),
            ));
        }
        let (eligible, kept) = self.preview_sweep(packs, grace_ms)?;
        if !eligible.is_empty() {
            let tx = self
                .db
                .conn_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for pack in &eligible {
                tx.execute("DELETE FROM objects WHERE pack_id=?1", [pack.0.as_slice()])?;
                tx.execute("DELETE FROM packs WHERE pack_id=?1", [pack.0.as_slice()])?;
                tx.execute("DELETE FROM meta WHERE key=?1", [format!("gc_mark:{pack}")])?;
                tx.execute(
                    "INSERT OR IGNORE INTO meta(key,value) VALUES(?1, X'')",
                    [format!("gc_unlink:{pack}")],
                )?;
            }
            tx.commit()?;
            crate::failpoint("remote_gc.after_unindex");
        }
        self.finish_unlinks()?;
        Ok((eligible, kept))
    }

    /// Close this session and atomically retire a complete, eligible repository.
    pub fn drop_repo(
        self,
        expected_packs: &[u8; 32],
        grace_ms: u64,
        expected_refs: &[u8; 32],
    ) -> Result<GcSweepOutcome> {
        self.db.check_writable()?;
        let parent = self
            .dirs
            .root()
            .parent()
            .ok_or_else(|| unsafe_path(self.dirs.root()))?
            .to_owned();
        let _lifecycle = lock_parent(&parent)?;
        let _lock = self.lock()?;
        let repo_id = self.repo_id();
        let mut packs = Vec::new();
        loop {
            let (page, more) = self.list_packs(packs.last().copied())?;
            packs.extend(page.iter().map(|p| p.id));
            if !more {
                break;
            }
        }
        if &ref_set_digest(&self.list_refs()?) != expected_refs
            || &pack_set_digest(&packs) != expected_packs
        {
            return Err(StoreError::CleanupConflict(
                "repository changed; repeat the deletion",
            ));
        }
        let (eligible, kept) = self.preview_sweep(&packs, grace_ms)?;
        if !kept.is_empty() {
            return Ok((Vec::new(), kept));
        }
        if !self.live_leases()?.is_empty() {
            return Err(StoreError::CleanupConflict(
                "an upload lease is active; retry after the upload finishes",
            ));
        }
        flock(self.root.as_fd(), FlockOperation::NonBlockingLockExclusive).map_err(
            |e| match e {
                rustix::io::Errno::AGAIN => StoreError::CleanupConflict(
                    "repository directory in use; close other sessions and retry",
                ),
                other => other.into(),
            },
        )?;
        // Earlier binaries don't pin the directory. Their open WAL
        // connections still exclude SQLite's exclusive locking mode.
        let conn = self.db.conn();
        conn.busy_timeout(Duration::ZERO)?;
        conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
        conn.execute_batch("BEGIN EXCLUSIVE; COMMIT;")
            .map_err(|e| match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
                    StoreError::CleanupConflict(
                        "repository database in use; close other sessions and retry",
                    )
                }
                _ => e.into(),
            })?;

        reap(&parent, repo_id)?;
        let (retired, receipt) = retirement_paths(&parent, repo_id);
        if retired.symlink_metadata().is_ok() {
            return Err(unsafe_path(&retired));
        }
        visit_owned(self.dirs.root(), self.dirs.root(), self.root.as_fd(), false)?;
        let inode = receipt_value(&self.dirs.root().symlink_metadata()?);
        symlink(inode, &receipt)?;
        fsync_dir(&parent)?;
        crate::failpoint("remote_gc.before_detach");
        fs::rename(self.dirs.root(), &retired)?;
        // Close SQLite while the parent still excludes recreation, including
        // when making the rename durable fails.
        let synced = fsync_dir(&parent);
        drop(self);
        synced?;
        crate::failpoint("remote_gc.after_detach");
        reap(&parent, repo_id)?;
        Ok((eligible, Vec::new()))
    }
}

fn retirement_paths(parent: &Path, id: RepoId) -> (PathBuf, PathBuf) {
    (
        parent.join(format!(".retired-{id}")),
        parent.join(format!(".retired-{id}.receipt")),
    )
}

fn receipt_value(metadata: &fs::Metadata) -> PathBuf {
    format!(
        "tidepack-retirement-v1-{}-{}",
        metadata.dev(),
        metadata.ino()
    )
    .into()
}

pub(super) fn lock_parent(parent: &Path) -> Result<File> {
    let guard = File::open(parent)?;
    guard.lock()?;
    Ok(guard)
}

pub(super) fn recover_retirement(dirs: &StoreDirs, id: RepoId) -> Result<()> {
    let parent = dirs
        .root()
        .parent()
        .ok_or_else(|| unsafe_path(dirs.root()))?;
    if retirement_paths(parent, id).1.symlink_metadata().is_ok() {
        let _guard = lock_parent(parent)?;
        reap(parent, id)?;
    }
    Ok(())
}

// The sibling symlink is an atomic, create-only receipt, never traversed.
// Durable before detachment, it names the directory inode we can reap even
// if an interruption has already removed meta.db or all of the children.
pub(super) fn reap(parent: &Path, id: RepoId) -> Result<()> {
    let (retired, receipt) = retirement_paths(parent, id);
    let value = match fs::read_link(&receipt) {
        Ok(value) => value,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let is_receipt = value
        .to_str()
        .and_then(|s| s.strip_prefix("tidepack-retirement-v1-"))
        .and_then(|s| s.split_once('-'))
        .is_some_and(|(d, i)| d.parse::<u64>().is_ok() && i.parse::<u64>().is_ok());
    if !is_receipt {
        return Err(unsafe_path(&receipt));
    }
    match retired.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() && receipt_value(&metadata) == value => {
            let fd = File::from(open_dir(rustix::fs::CWD, &retired)?);
            if receipt_value(&fd.metadata()?) != value {
                return Err(unsafe_path(&retired));
            }
            visit_owned(&retired, &retired, fd.as_fd(), true)?;
            fs::remove_dir(&retired)?;
            fsync_dir(parent)?;
        }
        Ok(_) => return Err(unsafe_path(&retired)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    fs::remove_file(&receipt)?;
    fsync_dir(parent)?;
    Ok(())
}

fn hex_name(name: &str, len: usize) -> bool {
    name.len() == len
        && name
            .bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
}

// Unknown files, links and directories stay in place with the entire live
// repository. The same grammar accepts a partially reaped retired directory.
fn visit_owned(root: &Path, dir: &Path, fd: BorrowedFd<'_>, remove: bool) -> Result<()> {
    let relative = dir.strip_prefix(root).map_err(|_| unsafe_path(dir))?;
    for entry in rustix::fs::Dir::read_from(fd)? {
        let entry = entry?;
        let raw_name = entry.file_name();
        if matches!(raw_name.to_bytes(), b"." | b"..") {
            continue;
        }
        let name = OsStr::from_bytes(raw_name.to_bytes());
        let path = dir.join(name);
        let name = name
            .to_str()
            .ok_or_else(|| StoreError::CleanupPath(path.clone()))?;
        let status = rustix::fs::statat(fd, raw_name, AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = FileType::from_raw_mode(status.st_mode);
        let owned = if relative.as_os_str().is_empty() {
            (kind == FileType::RegularFile
                && matches!(
                    name,
                    "meta.db" | "meta.db-wal" | "meta.db-shm" | "store.lock"
                ))
                || (kind == FileType::Directory && matches!(name, "packs" | "keys" | "tmp"))
        } else if relative == Path::new("keys") {
            let key_id = name.strip_suffix(".age").or_else(|| {
                let temp = name.strip_prefix('.')?.strip_suffix(".tmp")?;
                Some(temp.strip_suffix(".age").unwrap_or(temp))
            });
            kind == FileType::RegularFile && key_id.is_some_and(|s| hex_name(s, 16))
        } else if relative == Path::new("tmp") {
            kind == FileType::RegularFile
                && [".pack.tmp", ".upload.tmp"]
                    .iter()
                    .any(|suffix| name.strip_suffix(suffix).is_some_and(|s| hex_name(s, 16)))
        } else if relative == Path::new("packs") {
            kind == FileType::Directory && hex_name(name, 2)
        } else {
            kind == FileType::RegularFile
                && name.strip_suffix(".pack").is_some_and(|s| {
                    hex_name(s, 64) && relative.file_name() == Some(s[..2].as_ref())
                })
        };
        if !owned {
            return Err(StoreError::CleanupPath(path));
        }
        if kind == FileType::Directory {
            let child = open_dir(fd, Path::new(name))?;
            visit_owned(root, &path, child.as_fd(), remove)?;
            if remove {
                rustix::fs::unlinkat(fd, raw_name, AtFlags::REMOVEDIR)?;
            }
        } else if remove {
            rustix::fs::unlinkat(fd, raw_name, AtFlags::empty())?;
            crate::failpoint("remote_gc.after_reap_entry");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
