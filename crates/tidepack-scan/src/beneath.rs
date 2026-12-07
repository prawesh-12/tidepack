//! Descriptor-relative access to regular files beneath a caller-selected root.
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Component, Path};

use rustix::fs::{Mode, OFlags, mkdirat, open, openat};
use rustix::io::Errno;

/// Open the directory containing a relative file, rejecting symlinks on the way.
pub fn parent<'a>(
    root: &Path,
    relative: &'a Path,
    create: bool,
) -> io::Result<(OwnedFd, &'a OsStr)> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a relative file beneath the root",
        )
    };
    let name = relative.file_name().ok_or_else(invalid)?;
    let parent = directory(root, relative.parent().ok_or_else(invalid)?, create)?;
    Ok((parent, name))
}

pub fn directory(root: &Path, relative: &Path, create: bool) -> io::Result<OwnedFd> {
    let components = relative.components();
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    if create {
        std::fs::create_dir_all(root)?;
    }
    let mut dir = open(root, flags, Mode::empty())?;
    for component in components {
        let Component::Normal(part) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "directory is outside the selected root",
            ));
        };
        dir = match openat(&dir, part, flags, Mode::empty()) {
            Err(Errno::NOENT) if create => {
                match mkdirat(&dir, part, Mode::from_raw_mode(0o700)) {
                    Ok(()) => rustix::fs::fsync(&dir)?,
                    Err(Errno::EXIST) => (),
                    Err(error) => return Err(error.into()),
                }
                openat(&dir, part, flags, Mode::empty())?
            }
            res => res?,
        };
    }
    Ok(dir)
}

pub fn regular(dir: &OwnedFd, name: &OsStr) -> io::Result<File> {
    let fd = openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}
