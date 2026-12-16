//! Every filesystem change in this crate goes through [`SafeRoot`]: paths
//! are walked one component at a time with `openat(O_NOFOLLOW |
//! O_DIRECTORY)`, so a symlink swapped in mid-restore can't redirect a write
//! outside the workspace.

use std::os::fd::OwnedFd;
use std::path::Path;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat};
use rustix::io::Errno;

use crate::{RestoreError, Result, io_at, join, show, split_parent};

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// The workspace folder, opened once.
#[derive(Debug)]
pub struct SafeRoot {
    root: OwnedFd,
}

impl SafeRoot {
    /// Open the workspace folder. The path itself may go through symlinks
    /// (`/tmp` on macOS is one); nothing below it may.
    pub fn open(path: &Path) -> Result<Self> {
        let root = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|errno| RestoreError::Io {
            path: path.display().to_string(),
            source: errno.into(),
        })?;
        Ok(Self { root })
    }

    /// The folder at `relative` (`""` is the root), never through a symlink.
    pub fn open_dir(&self, relative: &[u8]) -> Result<OwnedFd> {
        check_path(relative, true)?;
        let mut current = rustix::io::dup(&self.root).map_err(|errno| io_at(b"")(errno.into()))?;
        if relative.is_empty() {
            return Ok(current);
        }
        let mut walked = 0;
        for component in relative.split(|byte| *byte == b'/') {
            walked += component.len() + usize::from(walked > 0);
            current = rustix::fs::openat(&current, component, DIR_FLAGS, Mode::empty()).map_err(
                |errno| match errno {
                    Errno::LOOP | Errno::NOTDIR => RestoreError::Unsafe {
                        path: show(&relative[..walked]),
                    },
                    other => io_at(&relative[..walked])(other.into()),
                },
            )?;
        }
        Ok(current)
    }

    /// The parent folder of `relative` and the last component's name.
    pub fn open_parent(&self, relative: &[u8]) -> Result<(OwnedFd, Vec<u8>)> {
        check_path(relative, false)?;
        let (parent, name) = split_parent(relative);
        Ok((self.open_dir(parent)?, name.to_vec()))
    }

    /// The entry at `relative` without following a final symlink, or `None`
    /// if nothing is there.
    pub fn lstat(&self, relative: &[u8]) -> Result<Option<Stat>> {
        let (parent, name) = match self.open_parent(relative) {
            Ok(found) => found,
            Err(RestoreError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        match rustix::fs::statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::NOENT) => Ok(None),
            Err(errno) => Err(io_at(relative)(errno.into())),
        }
    }

    /// Create `relative` and any missing parents, mode `0o700`.
    pub fn mkdir_all(&self, relative: &[u8]) -> Result<()> {
        check_path(relative, false)?;
        let mut current = self.open_dir(b"")?;
        let mut walked = 0;
        for component in relative.split(|byte| *byte == b'/') {
            walked += component.len() + usize::from(walked > 0);
            match rustix::fs::mkdirat(&current, component, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(errno) => return Err(io_at(&relative[..walked])(errno.into())),
            }
            current = rustix::fs::openat(&current, component, DIR_FLAGS, Mode::empty()).map_err(
                |errno| match errno {
                    Errno::LOOP | Errno::NOTDIR => RestoreError::Unsafe {
                        path: show(&relative[..walked]),
                    },
                    other => io_at(&relative[..walked])(other.into()),
                },
            )?;
        }
        Ok(())
    }

    /// Like [`SafeRoot::mkdir_all`], but the final component must not
    /// already exist: a guarded restore creates only what its plan
    /// found missing, and anything appearing since is a destination
    /// change, not a folder to reuse.
    pub(crate) fn mkdir_new(&self, relative: &[u8]) -> Result<()> {
        check_path(relative, false)?;
        let components: Vec<&[u8]> = relative.split(|byte| *byte == b'/').collect();
        let last = components.len() - 1;
        let mut current = self.open_dir(b"")?;
        let mut walked = 0;
        for (index, component) in components.iter().enumerate() {
            walked += component.len() + usize::from(walked > 0);
            match rustix::fs::mkdirat(&current, *component, Mode::from_raw_mode(0o700)) {
                Ok(()) => {}
                Err(Errno::EXIST) if index == last => {
                    return Err(RestoreError::DestinationChanged {
                        paths: vec![relative.to_vec()],
                    });
                }
                Err(Errno::EXIST) => {}
                Err(errno) => return Err(io_at(&relative[..walked])(errno.into())),
            }
            current = rustix::fs::openat(&current, *component, DIR_FLAGS, Mode::empty()).map_err(
                |errno| match errno {
                    Errno::LOOP | Errno::NOTDIR => RestoreError::Unsafe {
                        path: show(&relative[..walked]),
                    },
                    other => io_at(&relative[..walked])(other.into()),
                },
            )?;
        }
        Ok(())
    }

    /// The root folder's identity (device, inode).
    #[cfg_attr(
        target_os = "linux",
        expect(
            clippy::useless_conversion,
            reason = "st_dev and st_ino are u64 on Linux but narrower on macOS"
        )
    )]
    pub(crate) fn identity(&self) -> Result<(u64, u64)> {
        let stat = rustix::fs::fstat(&self.root).map_err(|errno| io_at(b"")(errno.into()))?;
        Ok((stat.st_dev.into(), stat.st_ino.into()))
    }

    /// Remove `relative` and everything below it. A symlink is removed
    /// itself, never followed. Missing is fine.
    pub fn remove_all(&self, relative: &[u8]) -> Result<()> {
        let (parent, name) = self.open_parent(relative)?;
        let stat = match rustix::fs::statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(()),
            Err(errno) => return Err(io_at(relative)(errno.into())),
        };
        if FileType::from_raw_mode(stat.st_mode as _) == FileType::Directory {
            let dir = rustix::fs::openat(&parent, &name, DIR_FLAGS, Mode::empty())
                .map_err(|errno| io_at(relative)(errno.into()))?;
            empty_dir(&dir, relative)?;
            rustix::fs::unlinkat(&parent, &name, AtFlags::REMOVEDIR)
        } else {
            rustix::fs::unlinkat(&parent, &name, AtFlags::empty())
        }
        .map_err(|errno| io_at(relative)(errno.into()))
    }

    /// Every path below the folder `relative`, relative to the root.
    pub fn list_all(&self, relative: &[u8]) -> Result<Vec<Vec<u8>>> {
        let dir = self.open_dir(relative)?;
        let mut found = Vec::new();
        list_into(&dir, relative, &mut found)?;
        Ok(found)
    }
}

/// The permission bits of `stat` (`st_mode` is `u16` on macOS).
#[cfg_attr(
    target_os = "linux",
    expect(clippy::unnecessary_cast, reason = "st_mode is u32 on Linux only")
)]
pub(crate) fn perm_bits(stat: &Stat) -> u32 {
    stat.st_mode as u32 & 0o777
}

/// Reject anything but a plain relative path: no empty, `.` or `..`
/// components, no NUL, no leading `/`.
pub(crate) fn check_path(relative: &[u8], allow_root: bool) -> Result<()> {
    let bad = |reason| RestoreError::BadPath {
        path: show(relative),
        reason,
    };
    if relative.is_empty() {
        return if allow_root {
            Ok(())
        } else {
            Err(bad("empty path"))
        };
    }
    if relative.contains(&0) {
        return Err(bad("contains NUL"));
    }
    for component in relative.split(|byte| *byte == b'/') {
        match component {
            b"" => return Err(bad("empty component")),
            b"." | b".." => return Err(bad("dot component")),
            _ => {}
        }
    }
    Ok(())
}

/// The names in a folder, without `.` and `..`.
fn entries(dir: &OwnedFd, at: &[u8]) -> Result<Vec<(Vec<u8>, FileType)>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir).map_err(|errno| io_at(at)(errno.into()))? {
        let entry = entry.map_err(|errno| io_at(at)(errno.into()))?;
        let name = entry.file_name().to_bytes();
        if name == b"." || name == b".." {
            continue;
        }
        let mut kind = entry.file_type();
        if kind == FileType::Unknown {
            let stat = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|errno| io_at(at)(errno.into()))?;
            kind = FileType::from_raw_mode(stat.st_mode as _);
        }
        names.push((name.to_vec(), kind));
    }
    Ok(names)
}

/// Delete everything inside `dir`, making read-only folders writable first.
fn empty_dir(dir: &OwnedFd, at: &[u8]) -> Result<()> {
    rustix::fs::fchmod(dir, Mode::from_raw_mode(0o700)).map_err(|errno| io_at(at)(errno.into()))?;
    for (name, kind) in entries(dir, at)? {
        let path = join(at, &name);
        if kind == FileType::Directory {
            let child = rustix::fs::openat(dir, &name, DIR_FLAGS, Mode::empty())
                .map_err(|errno| io_at(&path)(errno.into()))?;
            empty_dir(&child, &path)?;
            rustix::fs::unlinkat(dir, &name, AtFlags::REMOVEDIR)
        } else {
            rustix::fs::unlinkat(dir, &name, AtFlags::empty())
        }
        .map_err(|errno| io_at(&path)(errno.into()))?;
    }
    Ok(())
}

fn list_into(dir: &OwnedFd, at: &[u8], found: &mut Vec<Vec<u8>>) -> Result<()> {
    for (name, kind) in entries(dir, at)? {
        let path = join(at, &name);
        if kind == FileType::Directory {
            let child = rustix::fs::openat(dir, &name, DIR_FLAGS, Mode::empty())
                .map_err(|errno| io_at(&path)(errno.into()))?;
            found.push(path.clone());
            list_into(&child, &path, found)?;
        } else {
            found.push(path);
        }
    }
    Ok(())
}
