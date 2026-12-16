//! `Store`: one repository's folder, keys and index, opened together.

use std::fs;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use lru::LruCache;
use tidepack_chunk::ChunkParams;
use tidepack_core::{Decode, ObjectId, ObjectKind, Paths, Snapshot, Tree};

use crate::config::RepoConfig;
use crate::crypto::RepoCrypto;
use crate::db::{DbInit, MetaDb};
use crate::dirs::{StoreDirs, create_private_dir, fsync_dir};
use crate::error::{Result, StoreError};
use crate::keys::{MasterKey, RepoId, RepoKeys, unlock, unlock_master, write_key_file};
use crate::lock::StoreLock;
use crate::pack::{PackEntry, PackId, PackReader};
use crate::writer::{WriteOptions, WriteTxn};

/// Open pack files kept for reads.
const READER_CACHE: usize = 64;
/// Decoded trees kept for reads: unchanged folders are read again and again
/// by diff and restore.
const TREE_CACHE: usize = 4096;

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
/// Shareable between threads; writes go through [`Store::begin_write`].
pub struct Store {
    dirs: StoreDirs,
    db: Mutex<MetaDb>,
    _root_pin: fs::File,
    crypto: Arc<RepoCrypto>,
    config: RepoConfig,
    readers: Mutex<LruCache<PackId, Arc<PackReader>>>,
    trees: Mutex<LruCache<ObjectId, Arc<Tree>>>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("root", &self.dirs.root())
            .field("repo_id", &self.crypto.repo_id)
            .finish_non_exhaustive()
    }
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
        let root_pin = final_dirs.pin()?;
        let db = MetaDb::open(&final_dirs.meta_db())?;
        Ok(Self::assemble(
            final_dirs,
            root_pin,
            db,
            crypto,
            RepoConfig {
                workspace_name: params.workspace_name,
                chunk: params.chunk,
            },
        ))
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
        let store = Self::open_index(dirs, repo_id, identities, MetaDb::open)?;
        let indexed = store.catch_up()?;
        if indexed > 0 {
            tracing::debug!(packs = indexed, "indexed received packs");
        }
        Ok(store)
    }

    /// Open for inspection without migrating the index or indexing incoming packs.
    pub fn open_readonly(
        paths: &Paths,
        repo_id: RepoId,
        identities: &[Box<dyn age::Identity>],
    ) -> Result<Self> {
        Self::open_index(
            StoreDirs::new(paths, repo_id),
            repo_id,
            identities,
            MetaDb::open_readonly,
        )
    }

    fn open_index(
        dirs: StoreDirs,
        repo_id: RepoId,
        identities: &[Box<dyn age::Identity>],
        open: fn(&std::path::Path) -> Result<MetaDb>,
    ) -> Result<Self> {
        if !dirs.root().is_dir() {
            return Err(StoreError::NoStore(dirs.root().display().to_string()));
        }
        dirs.check_private()?;
        let root_pin = dirs.pin()?;
        let db = open(&dirs.meta_db())?;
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
        Ok(Self::assemble(dirs, root_pin, db, crypto, config))
    }

    fn assemble(
        dirs: StoreDirs,
        root_pin: fs::File,
        db: MetaDb,
        crypto: RepoCrypto,
        config: RepoConfig,
    ) -> Self {
        let cache = |size: usize| NonZeroUsize::new(size).unwrap_or(NonZeroUsize::MIN);
        Self {
            dirs,
            db: Mutex::new(db),
            _root_pin: root_pin,
            crypto: Arc::new(crypto),
            config,
            readers: Mutex::new(LruCache::new(cache(READER_CACHE))),
            trees: Mutex::new(LruCache::new(cache(TREE_CACHE))),
        }
    }

    /// Wrap the master key for one more recipient, in a new key file.
    /// `identities` must open an existing key file. Returns the new file.
    pub fn add_key(
        &self,
        identities: &[Box<dyn age::Identity>],
        recipient: &dyn age::Recipient,
    ) -> Result<std::path::PathBuf> {
        let _lock = StoreLock::acquire(&self.dirs.lock_file(), crate::lock::LOCK_TIMEOUT)?;
        let master = unlock_master(&self.dirs.keys(), self.crypto.repo_id, identities)?;
        Ok(write_key_file(
            &self.dirs.keys(),
            self.crypto.repo_id,
            &master,
            &[recipient],
        )?)
    }

    /// Encrypt a wrap for `recipient` and stage it privately without
    /// publishing: enrolment binds this exact prepared identity
    /// durably before [`Store::publish_prepared_key`] links it in.
    pub fn prepare_key(
        &self,
        identities: &[Box<dyn age::Identity>],
        recipient: &dyn age::Recipient,
    ) -> Result<crate::keys::PreparedKeyFile> {
        let _lock = StoreLock::acquire(&self.dirs.lock_file(), crate::lock::LOCK_TIMEOUT)?;
        let master = unlock_master(&self.dirs.keys(), self.crypto.repo_id, identities)?;
        Ok(crate::keys::prepare_key_file(
            &self.dirs.keys(),
            self.crypto.repo_id,
            &master,
            &[recipient],
        )?)
    }

    /// Publish a previously prepared wrap by no-clobber link.
    pub fn publish_prepared_key(
        &self,
        prepared: &crate::keys::PreparedKeyFile,
    ) -> Result<std::path::PathBuf> {
        let _lock = StoreLock::acquire(&self.dirs.lock_file(), crate::lock::LOCK_TIMEOUT)?;
        Ok(crate::keys::publish_prepared_key_file(
            &self.dirs.keys(),
            prepared,
        )?)
    }

    pub fn dirs(&self) -> &StoreDirs {
        &self.dirs
    }

    /// The read connection. Never used for writes.
    pub fn db(&self) -> MutexGuard<'_, MetaDb> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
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

    /// Whether a committed object with this id exists.
    pub fn has(&self, id: &ObjectId) -> Result<bool> {
        Ok(self.db().lookup(id)?.is_some())
    }

    /// Ensure the indexed representation of a protected chunk is uncompressed.
    /// An older compressed representation can remain in a pack until collection.
    pub fn put_raw_chunk(&self, txn: &WriteTxn, id: ObjectId, plain: &[u8]) -> Result<usize> {
        let kind = ObjectKind::Chunk;
        let cap = crate::pack::cap_for(kind);
        if plain.len() > cap {
            return Err(StoreError::TooLarge {
                len: plain.len(),
                cap,
            });
        }
        let location = self.db().lookup(&id)?;
        if let Some(location) = &location {
            if location.kind != kind {
                return Err(StoreError::corrupt(
                    None,
                    Some(id),
                    "expected chunk in protected file",
                ));
            }
            let reader = self.reader(&location.pack_id)?;
            let entry = PackEntry {
                id,
                kind,
                offset: location.pack_offset,
                stored_len: location.stored_len,
            };
            let (compression, _) = reader.read_with_compression(&entry)?;
            if compression == tidepack_chunk::Compression::None {
                return Ok(0);
            }
        }
        let stored = crate::seal_object(
            &self.crypto.keys,
            self.repo_id(),
            &id,
            kind,
            tidepack_chunk::Compression::None,
            plain.len() as u32,
            plain,
        )?;
        let len = stored.len();
        let entry = crate::StoredEntry { id, kind, stored };
        match location {
            Some(location) => txn.relocate(entry, location.pack_id)?,
            None => txn.put_stored(entry)?,
        }
        Ok(len)
    }

    /// The object's checked plaintext and kind.
    pub fn get_with_kind(&self, id: &ObjectId) -> Result<(ObjectKind, Vec<u8>)> {
        let (kind, _, plain) = self.get_with_encoding(id)?;
        Ok((kind, plain))
    }

    /// Read the authenticated encoding as well as the checked content when re-chunking.
    pub fn get_with_encoding(
        &self,
        id: &ObjectId,
    ) -> Result<(ObjectKind, tidepack_chunk::Compression, Vec<u8>)> {
        let location = self.db().lookup(id)?.ok_or(StoreError::NotFound(*id))?;
        let reader = self.reader(&location.pack_id)?;
        let entry = PackEntry {
            id: *id,
            kind: location.kind,
            offset: location.pack_offset,
            stored_len: location.stored_len,
        };
        let (encoding, bytes) = reader.read_with_compression(&entry)?;
        Ok((location.kind, encoding, bytes))
    }

    /// The object's plaintext, decrypted and checked against its id.
    pub fn get(&self, id: &ObjectId) -> Result<Vec<u8>> {
        Ok(self.get_with_kind(id)?.1)
    }

    pub fn get_tree(&self, id: &ObjectId) -> Result<Arc<Tree>> {
        let cached = self
            .trees
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned();
        if let Some(tree) = cached {
            return Ok(tree);
        }
        let tree = Arc::new(Tree::decode(&self.get_kind(id, ObjectKind::Tree)?)?);
        self.trees
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .put(*id, tree.clone());
        Ok(tree)
    }

    pub fn get_snapshot(&self, id: &ObjectId) -> Result<Snapshot> {
        Ok(Snapshot::decode(&self.get_kind(id, ObjectKind::Snapshot)?)?)
    }

    fn get_kind(&self, id: &ObjectId, kind: ObjectKind) -> Result<Vec<u8>> {
        let (found, bytes) = self.get_with_kind(id)?;
        if found != kind {
            return Err(StoreError::corrupt(
                None,
                Some(*id),
                format!("expected a {kind:?}, found a {found:?}"),
            ));
        }
        Ok(bytes)
    }

    fn reader(&self, pack: &PackId) -> Result<Arc<PackReader>> {
        let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(reader) = readers.get(pack) {
            return Ok(reader.clone());
        }
        let reader = Arc::new(PackReader::open(
            &self.dirs.pack_path(pack),
            self.crypto.clone(),
        )?);
        readers.put(*pack, reader.clone());
        Ok(reader)
    }

    /// Take the store lock and start the writer thread.
    pub fn begin_write(&self) -> Result<WriteTxn> {
        self.begin_write_with(WriteOptions::default())
    }

    pub fn begin_write_with(&self, options: WriteOptions) -> Result<WriteTxn> {
        self.db().check_writable()?;
        let lock = StoreLock::acquire(&self.dirs.lock_file(), options.lock_timeout)?;
        WriteTxn::start(self.dirs.clone(), self.crypto.clone(), lock, options)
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
