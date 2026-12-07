use std::fs::{self, DirBuilder, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use tidepack_core::Paths;

use crate::error::{Result, StoreError};
use crate::keys::RepoId;
use crate::pack::PackId;

/// Folders are created `0700` and files `0600`, whatever the umask.
pub const DIR_MODE: u32 = 0o700;
pub const FILE_MODE: u32 = 0o600;

/// Every path inside one store: `$TIDEPACK_HOME/<repo-id>/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreDirs {
    root: PathBuf,
}

impl StoreDirs {
    pub fn new(paths: &Paths, repo_id: RepoId) -> Self {
        Self::at(paths.home().join(repo_id.to_string()))
    }

    /// A store at an explicit folder (remote stores, tests).
    pub fn at(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    // Hold the directory inode for the life of this store. A competing teardown
    // must obtain its exclusive lock before detaching the directory.
    pub(crate) fn pin(&self) -> Result<File> {
        use rustix::fs::{Mode, OFlags, open};
        let file = File::from(open(
            &self.root,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        file.lock_shared()?;
        let opened = file.metadata()?;
        let named = fs::symlink_metadata(&self.root)?;
        if (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
            return Err(StoreError::NoStore(self.root.display().to_string()));
        }
        Ok(file)
    }

    pub fn meta_db(&self) -> PathBuf {
        self.root.join("meta.db")
    }

    pub fn lock_file(&self) -> PathBuf {
        self.root.join("store.lock")
    }

    pub fn keys(&self) -> PathBuf {
        self.root.join("keys")
    }

    pub fn packs(&self) -> PathBuf {
        self.root.join("packs")
    }

    pub fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// `packs/<first 2 hex>/`
    pub fn pack_dir(&self, id: &PackId) -> PathBuf {
        self.packs().join(&id.to_string()[..2])
    }

    /// `packs/<first 2 hex>/<64 hex>.pack`
    pub fn pack_path(&self, id: &PackId) -> PathBuf {
        self.pack_dir(id).join(format!("{id}.pack"))
    }

    /// Create the store folder and its fixed sub-folders with private modes.
    pub fn create_all(&self) -> io::Result<()> {
        for dir in [self.root.clone(), self.keys(), self.packs(), self.tmp()] {
            create_private_dir(&dir)?;
        }
        Ok(())
    }

    /// Refuse a store folder another local user could write into.
    pub fn check_private(&self) -> io::Result<()> {
        let metadata = fs::metadata(&self.root)?;
        if metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "store folder {} is writable by other users (mode {:o}); run `chmod 700 {}`",
                    self.root.display(),
                    metadata.mode() & 0o777,
                    self.root.display()
                ),
            ));
        }
        Ok(())
    }
}

/// `mkdir` with mode `0700`; succeeds if the folder already exists.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(DIR_MODE).create(path) {
        Ok(()) => {
            // The umask can only remove bits, but a pre-set default ACL or an
            // odd umask must not leave the folder wider than 0700.
            fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(DIR_MODE))
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(error) => Err(error),
    }
}

/// Make a folder's entries durable (after a create, rename or unlink in it).
pub fn fsync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}
