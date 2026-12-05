//! Reading one file without recording a mix of old and new bytes.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::walk::FileStat;

/// Attempts before a file that keeps changing is reported as unstable.
pub const MAX_READ_ATTEMPTS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOutcome<T> {
    /// The file did not change while it was read; `stat` is what it was.
    Read { value: T, stat: FileStat },
    /// It kept changing through every attempt.
    Unstable,
    /// It was deleted, or is no longer a regular file.
    Vanished,
}

enum Attempt<T> {
    Done(T, FileStat),
    Changed,
    Gone,
}

/// Read `root/relative` with `read`, checking its stats before and after.
/// `walked` is what the walk saw; a retry uses fresh stats.
pub fn read_stable<T, E: From<io::Error>>(
    root: &Path,
    relative: &[u8],
    walked: &FileStat,
    mut read: impl FnMut(&mut File, &FileStat) -> Result<T, E>,
) -> Result<ReadOutcome<T>, E> {
    let path = root.join(std::ffi::OsStr::from_bytes(relative));
    let mut expected = *walked;
    for attempt in 0..MAX_READ_ATTEMPTS {
        if attempt > 0 {
            match std::fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() => expected = FileStat::from_metadata(&metadata),
                Ok(_) => return Ok(ReadOutcome::Vanished),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(ReadOutcome::Vanished);
                }
                Err(error) => return Err(error.into()),
            }
        }
        match read_once(&path, &expected, &mut read)? {
            Attempt::Done(value, stat) => return Ok(ReadOutcome::Read { value, stat }),
            Attempt::Gone => return Ok(ReadOutcome::Vanished),
            Attempt::Changed => {}
        }
    }
    Ok(ReadOutcome::Unstable)
}

fn read_once<T, E: From<io::Error>>(
    path: &Path,
    expected: &FileStat,
    read: &mut impl FnMut(&mut File, &FileStat) -> Result<T, E>,
) -> Result<Attempt<T>, E> {
    // O_NOFOLLOW: if the path became a symlink since the walk, don't read
    // whatever it points at.
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Attempt::Gone),
        Err(error) if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            return Ok(Attempt::Changed);
        }
        Err(error) => return Err(error.into()),
    };
    let before = file.metadata()?;
    if !before.is_file() {
        return Ok(Attempt::Changed);
    }
    let before = FileStat::from_metadata(&before);
    if before.size != expected.size
        || before.mtime_ns != expected.mtime_ns
        || before.ino != expected.ino
    {
        return Ok(Attempt::Changed);
    }
    let value = read(&mut file, &before)?;
    let after = FileStat::from_metadata(&file.metadata()?);
    if after.size != before.size || after.mtime_ns != before.mtime_ns {
        return Ok(Attempt::Changed);
    }
    Ok(Attempt::Done(value, before))
}
