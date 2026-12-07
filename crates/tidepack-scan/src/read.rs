//! Reading one file without recording a mix of old and new bytes.

use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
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
}

/// Read `root/relative` with `read`, checking its stats before and after.
/// `walked` is what the walk saw; a retry uses fresh stats.
pub fn read_stable<T, E: From<io::Error>>(
    root: &Path,
    relative: &[u8],
    walked: &FileStat,
    mut read: impl FnMut(&mut File, &FileStat) -> Result<T, E>,
) -> Result<ReadOutcome<T>, E> {
    let relative = Path::new(std::ffi::OsStr::from_bytes(relative));
    let (parent, name) = match crate::beneath::parent(root, relative, false) {
        Ok(pair) => pair,
        Err(error) if vanished(&error) => return Ok(ReadOutcome::Vanished),
        Err(error) => return Err(error.into()),
    };
    for attempt in 0..MAX_READ_ATTEMPTS {
        let file = match crate::beneath::regular(&parent, name) {
            Ok(file) => file,
            Err(error) if vanished(&error) || error.kind() == io::ErrorKind::InvalidInput => {
                return Ok(ReadOutcome::Vanished);
            }
            Err(error) => return Err(error.into()),
        };
        match read_once(file, (attempt == 0).then_some(walked), &mut read)? {
            Attempt::Done(value, stat) => return Ok(ReadOutcome::Read { value, stat }),
            Attempt::Changed => {}
        }
    }
    Ok(ReadOutcome::Unstable)
}

fn vanished(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) || error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error())
}

fn read_once<T, E: From<io::Error>>(
    mut file: File,
    expected: Option<&FileStat>,
    read: &mut impl FnMut(&mut File, &FileStat) -> Result<T, E>,
) -> Result<Attempt<T>, E> {
    let before = file.metadata()?;
    let before = FileStat::from_metadata(&before);
    if expected.is_some_and(|expected| *expected != before) {
        return Ok(Attempt::Changed);
    }
    let value = read(&mut file, &before)?;
    let after = FileStat::from_metadata(&file.metadata()?);
    if after != before {
        return Ok(Attempt::Changed);
    }
    Ok(Attempt::Done(value, before))
}
