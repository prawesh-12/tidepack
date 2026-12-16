//! Publish imported sessions beneath the agent home and retain displaced inodes.
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{
    AtFlags, Mode, OFlags, RenameFlags, fsync, linkat, openat, renameat_with, unlinkat,
};
use rustix::io::Errno;
use tidepack_scan::beneath;

use super::{AgentsError, ImportOpts, ImportReport, Result, Verdict, io_at, os_str};

/// Classify each `(relative path, bytes)` pair at its destination under
/// `home/subdir`, exactly as `import_into` would treat it, without
/// writing anything.
pub(super) fn verdicts(
    home: &Path,
    subdir: &Path,
    files: &[(Vec<u8>, Vec<u8>)],
) -> Vec<(Vec<u8>, Verdict)> {
    files
        .iter()
        .map(|(rel, bytes)| {
            let relative = Path::new(os_str(rel));
            let valid = relative.components().next().is_some()
                && relative
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)));
            if !valid {
                return (rel.clone(), Verdict::Unsupported);
            }
            let path = subdir.join(relative);
            let verdict = match existing(home, &path) {
                Ok(None) => Verdict::Create,
                Ok(Some(before)) if before == *bytes => Verdict::Identical,
                Ok(Some(before)) if bytes.starts_with(&before) => Verdict::PrefixGrowth,
                Ok(Some(_)) => Verdict::Conflict,
                Err(_) => Verdict::Unsupported,
            };
            (rel.clone(), verdict)
        })
        .collect()
}

fn existing(root: &Path, path: &Path) -> io::Result<Option<Vec<u8>>> {
    let result = (|| {
        let (dir, name) = beneath::parent(root, path, false)?;
        let mut bytes = Vec::new();
        beneath::regular(&dir, name)?.read_to_end(&mut bytes)?;
        Ok(bytes)
    })();
    match result {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if io::Error::kind(&e) == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub(super) fn import_into(
    home: &Path,
    subdir: &Path,
    files: &[(Vec<u8>, Vec<u8>)],
    opts: &ImportOpts,
    now_ms: u64,
) -> Result<ImportReport> {
    let mut conflicts = Vec::new();
    let mut unsupported = Vec::new();
    let mut report = ImportReport::default();
    let mut pending = Vec::new();
    for (rel, bytes) in files {
        let relative = Path::new(os_str(rel));
        if relative.components().next().is_none()
            || !relative
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            unsupported.push(rel.clone());
            continue;
        }
        let path = subdir.join(relative);
        let before = match existing(home, &path) {
            Ok(before) => before,
            Err(_) => {
                unsupported.push(rel.clone());
                continue;
            }
        };
        if before.as_ref() == Some(bytes) {
            report.skipped.push(rel.clone());
        } else if !opts.force && before.as_ref().is_some_and(|b| !bytes.starts_with(b)) {
            conflicts.push(rel.clone());
        } else {
            pending.push((rel, bytes, path, before));
        }
    }
    // A directory, symlink or unreadable destination can never be
    // replaced by a file. `--force` authorizes backing up a regular
    // file, not turning an unsafe entry into one.
    if !unsupported.is_empty() {
        return Err(AgentsError::Unsupported { paths: unsupported });
    }
    if !conflicts.is_empty() {
        return Err(AgentsError::Conflict { paths: conflicts });
    }
    for (rel, bytes, path, before) in pending {
        let target = home.join(&path);
        // Reclassify at publication: a target that changed after the
        // preflight refusal is not silently overwritten.
        match existing(home, &path) {
            Ok(observed) if observed == before => {}
            Ok(_) => {
                return Err(io_at(&target)(io::Error::other(
                    "session changed after preflight; retry",
                )));
            }
            Err(_) => {
                return Err(AgentsError::Unsupported {
                    paths: vec![rel.clone()],
                });
            }
        }
        let (dir, name) = beneath::parent(home, &path, true).map_err(io_at(&target))?;
        let (candidate, mut file) = candidate(&dir, name, now_ms).map_err(io_at(&target))?;
        let mut place = || -> io::Result<()> {
            file.write_all(bytes)?;
            file.sync_all()?;
            if let Some(expected) = &before {
                let mut observed = Vec::new();
                beneath::regular(&dir, name)?.read_to_end(&mut observed)?;
                if observed != *expected {
                    return Err(io::Error::other("session changed during import; retry"));
                }
            }
            if before.is_some() {
                exchange(&dir, &candidate, name)?;
            } else {
                linkat(&dir, &candidate, &dir, name, AtFlags::empty())?;
            }
            Ok(())
        };
        if let Err(e) = place() {
            let _ = unlinkat(&dir, &candidate, AtFlags::empty());
            return Err(io_at(&target)(e));
        }
        if before.is_some() {
            report.backed_up.push(rel.clone());
            report.warnings.push(format!(
                "previous session retained at {}",
                target.with_file_name(&candidate).display()
            ));
        } else {
            unlinkat(&dir, &candidate, AtFlags::empty()).map_err(|e| io_at(&target)(e.into()))?;
        }
        fsync(&dir).map_err(|e| io_at(&target.with_file_name(&candidate))(e.into()))?;
        report.written.push(rel.clone());
    }
    Ok(report)
}

fn candidate(dir: &OwnedFd, name: &OsStr, stamp: u64) -> io::Result<(OsString, File)> {
    for attempt in 0..16 {
        let mut candidate = name.to_os_string();
        candidate.push(format!(".tidepack-bak-{stamp}"));
        if attempt > 0 {
            let mut random = [0u8; 8];
            getrandom::fill(&mut random).map_err(io::Error::other)?;
            candidate.push(format!("-{}", hex::encode(random)));
        }
        match openat(
            dir,
            &candidate,
            OFlags::WRONLY | OFlags::EXCL | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(fd) => return Ok((candidate, File::from(fd))),
            Err(Errno::EXIST) => continue,
            Err(e) => return Err(e.into()),
        }
    }
    Err(Errno::EXIST.into())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange(dir: &OwnedFd, backup: &OsStr, target: &OsStr) -> io::Result<()> {
    renameat_with(dir, backup, dir, target, RenameFlags::EXCHANGE).map_err(|error| match error {
        Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL => io::Error::new(
            io::ErrorKind::Unsupported,
            "session replacement needs atomic rename exchange on this filesystem",
        ),
        e => e.into(),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exchange(_: &OwnedFd, _: &OsStr, _: &OsStr) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "session replacement needs atomic rename exchange on this platform",
    ))
}
