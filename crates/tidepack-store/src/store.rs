//! `Store`: one repository's folder, keys and index, opened together.

use std::fs;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use tidepack_chunk::ChunkParams;
use tidepack_core::Paths;

use crate::config::RepoConfig;
use crate::crypto::RepoCrypto;
use crate::db::{DbInit, MetaDb};
use crate::dirs::{StoreDirs, create_private_dir, fsync_dir};
use crate::error::{Result, StoreError};
use crate::keys::{MasterKey, RepoId, RepoKeys, unlock, write_key_file};

/// What `tidepack init` decides for a new repository.
pub struct InitParams {
    pub workspace_name: String,
    pub chunk: ChunkParams,
    /// One key file is written per recipient. The first is normally the
    /// machine's own identity, so the creator can always open the store.
    pub recipients: Vec<Box<dyn age::Recipient + Send>>,
}

/// The tool version recorded in new stores and snapshots.
pub fn tool_version() -> String {
    format!("tidepack {}", env!("CARGO_PKG_VERSION"))
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

/// An open repository: its folders, its keys and a read connection.
#[derive(Debug)]
pub struct Store {
    dirs: StoreDirs,
    db: MetaDb,
    crypto: Arc<RepoCrypto>,
    config: RepoConfig,
}

impl Store {
    /// Create a new repository. The store is built in a staging folder and
    /// renamed into place last, so a failure leaves no half-made store.
    pub fn init(paths: &Paths, params: InitParams) -> Result<Self> {
        params.chunk.validate().map_err(|error| {
            StoreError::corrupt(None, None, format!("invalid chunk parameters: {error}"))
        })?;
        if params.recipients.is_empty() {
            return Err(StoreError::Key(crate::keys::KeyError::Age(
                "a new repository needs at least one recipient".to_owned(),
            )));
        }
        let repo_id = RepoId::generate()?;
        let master = MasterKey::generate()?;
        let crypto = RepoCrypto {
            repo_id,
            keys: RepoKeys::derive(&master)?,
        };

        if let Some(parent) = paths.home().parent() {
            fs::create_dir_all(parent)?;
        }
        create_private_dir(paths.home())?;
        let staging = StoreDirs::at(paths.home().join(format!(".init-{repo_id}.tmp")));
        let built = build_store(&staging, &crypto, &master, &params);
        let final_dirs = StoreDirs::new(paths, repo_id);
        let placed = built.and_then(|()| {
            fs::rename(staging.root(), final_dirs.root())?;
            fsync_dir(paths.home())?;
            Ok(())
        });
        if let Err(error) = placed {
            let _ = fs::remove_dir_all(staging.root());
            return Err(error);
        }
        let db = MetaDb::open(&final_dirs.meta_db())?;
        Ok(Self {
            dirs: final_dirs,
            db,
            crypto: Arc::new(crypto),
            config: RepoConfig {
                workspace_name: params.workspace_name,
                chunk: params.chunk,
            },
        })
    }

    /// Open an existing repository with the given age identities.
    pub fn open(
        paths: &Paths,
        repo_id: RepoId,
        identities: &[Box<dyn age::Identity>],
    ) -> Result<Self> {
        Self::open_dirs(StoreDirs::new(paths, repo_id), repo_id, identities)
    }

    /// Open a store at an explicit folder.
    pub fn open_dirs(
        dirs: StoreDirs,
        repo_id: RepoId,
        identities: &[Box<dyn age::Identity>],
    ) -> Result<Self> {
        if !dirs.root().is_dir() {
            return Err(StoreError::NoStore(dirs.root().display().to_string()));
        }
        dirs.check_private()?;
        let db = MetaDb::open(&dirs.meta_db())?;
        if db.meta().repo_id != repo_id {
            return Err(StoreError::corrupt(
                None,
                None,
                "meta.db belongs to another repository",
            ));
        }
        let keys = unlock(&dirs.keys(), repo_id, identities)?;
        let crypto = RepoCrypto { repo_id, keys };
        let config = RepoConfig::open(&crypto, &db.meta().sealed_config)?;
        Ok(Self {
            dirs,
            db,
            crypto: Arc::new(crypto),
            config,
        })
    }

    pub fn dirs(&self) -> &StoreDirs {
        &self.dirs
    }

    pub fn db(&self) -> &MetaDb {
        &self.db
    }

    pub fn crypto(&self) -> &Arc<RepoCrypto> {
        &self.crypto
    }

    pub fn repo_id(&self) -> RepoId {
        self.crypto.repo_id
    }

    pub fn config(&self) -> &RepoConfig {
        &self.config
    }
}

fn build_store(
    dirs: &StoreDirs,
    crypto: &RepoCrypto,
    master: &MasterKey,
    params: &InitParams,
) -> Result<()> {
    dirs.create_all()?;
    let config = RepoConfig {
        workspace_name: params.workspace_name.clone(),
        chunk: params.chunk.clone(),
    };
    let db = MetaDb::create(
        &dirs.meta_db(),
        &DbInit {
            repo_id: crypto.repo_id,
            sealed_config: config.seal(crypto)?,
            created_at_ms: now_ms(),
            created_by_version: tool_version(),
        },
    )?;
    drop(db);
    for recipient in &params.recipients {
        let recipient: &dyn age::Recipient = recipient.as_ref();
        write_key_file(&dirs.keys(), crypto.repo_id, master, &[recipient])?;
    }
    fsync_dir(dirs.root())?;
    Ok(())
}
