//! The storage side of a store: what a remote keeps and serves without a
//! key. Packs arrive whole and are checked only by their hash and shape;
//! refs are hidden names, plaintext numbers and sealed records. Used by
//! the in-process remote and by `serve`.
//!
//! Nothing here can decrypt anything, and nothing here needs to.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::str::FromStr;

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::db::{DbInit, MetaDb};
use crate::dirs::{FILE_MODE, StoreDirs, create_private_dir, fsync_dir};
use crate::error::{Result, StoreError};
use crate::keys::RepoId;
use crate::lock::{LOCK_TIMEOUT, StoreLock};
use crate::pack::{MAX_FOOTER_LEN, PackId, check_pack_structure};
use crate::store::{now_ms, tool_version};

/// `list_packs` returns at most this many packs per page.
pub const LIST_PAGE: usize = 10_000;
/// At most this many ids per `has_packs` or `get_footers` request.
pub const MAX_IDS: usize = 10_000;
/// At most this many ranges per `get_ranges` request…
pub const MAX_RANGES: usize = 1024;
/// …and at most this many bytes in all.
pub const MAX_RANGE_BYTES: u64 = 64 * 1024 * 1024;
/// The largest pack a remote accepts. Packs are sealed near 32 MiB of
/// entries; one more object and the footer fit well inside this.
pub const MAX_PACK_LEN: u64 = 64 * 1024 * 1024;
/// The largest key file, sealed config or sealed ref record accepted.
pub const MAX_SMALL_BLOB: usize = 64 * 1024;
/// Upload leases may not be asked for longer than this.
pub const MAX_LEASE_MS: u64 = 24 * 60 * 60 * 1000;

/// A ref's hidden name: `keyed_hash(name_key, name)`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HiddenRef(pub [u8; 32]);

impl fmt::Display for HiddenRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for HiddenRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HiddenRef({self})")
    }
}

impl FromStr for HiddenRef {
    type Err = StoreError;

    fn from_str(text: &str) -> Result<Self> {
        let mut bytes = [0u8; 32];
        if text.len() != 64 || hex::decode_to_slice(text, &mut bytes).is_err() {
            return Err(StoreError::Limit("a hidden ref name is 64 hex".to_owned()));
        }
        Ok(Self(bytes))
    }
}

/// A ref as a remote stores it: the numbers compare-and-swap needs, and a
/// sealed record only a key holder can open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRef {
    pub hidden: HiddenRef,
    pub version: u64,
    pub fence: u64,
    pub owner: Option<String>,
    pub lease_expires_ms: Option<u64>,
    pub sealed: Vec<u8>,
}

/// Move a ref from `expect_version` to the sealed record `new_sealed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasRequest {
    pub hidden: HiddenRef,
    /// `None`: the ref must not exist yet.
    pub expect_version: Option<u64>,
    /// The machine asking (its random id).
    pub machine: String,
    /// The fencing token the client holds (ownership); 0 for unowned refs.
    pub fence: u64,
    pub new_sealed: Vec<u8>,
    /// The fence the client sealed into `new_sealed`. The remote refuses
    /// with a conflict if its own result differs, so a record's numbers
    /// always match the row they are stored in.
    pub expect_new_fence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    Ok {
        version: u64,
        fence: u64,
    },
    /// The ref is not at the expected version (or the fence differs).
    Conflict {
        current: Option<RemoteRef>,
    },
}

/// One pack a remote holds: all it knows about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackInfo {
    pub id: PackId,
    pub size: u64,
    pub is_tree: bool,
}

/// An age-encrypted key file, `<16 hex>.age`, where the hex is the start
/// of the BLAKE3 of its bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for KeyFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyFile")
            .field("name", &self.name)
            .field("len", &self.bytes.len())
            .finish()
    }
}

impl KeyFile {
    /// Check the name is the one its bytes give it.
    pub fn check(&self) -> Result<()> {
        if self.bytes.len() > MAX_SMALL_BLOB {
            return Err(StoreError::Limit("key file is over 64 KiB".to_owned()));
        }
        let expected = format!(
            "{}.age",
            hex::encode(&blake3::hash(&self.bytes).as_bytes()[..8])
        );
        if self.name != expected {
            return Err(StoreError::BadUpload(
                "key file name does not match its contents".to_owned(),
            ));
        }
        Ok(())
    }

    /// Every key file in a store's `keys/` folder, sorted by name.
    pub fn read_all(dirs: &StoreDirs) -> Result<Vec<Self>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dirs.keys())? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".age") || !entry.file_type()?.is_file() {
                continue;
            }
            files.push(Self {
                bytes: fs::read(entry.path())?,
                name,
            });
        }
        files.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(files)
    }
}

/// An upload lease: while it is live, gc keeps packs that no ref reaches
/// yet (a push in progress).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lease {
    pub id: String,
    pub expires_ms: u64,
}

/// A store opened without keys.
#[derive(Debug)]
pub struct StorageSide {
    dirs: StoreDirs,
    db: MetaDb,
}

impl StorageSide {
    /// Open the store at `dirs`; `None` if there is none.
    pub fn open(dirs: StoreDirs, repo_id: RepoId) -> Result<Option<Self>> {
        if !dirs.meta_db().is_file() {
            return Ok(None);
        }
        dirs.check_private()?;
        let db = MetaDb::open(&dirs.meta_db())?;
        if db.meta().repo_id != repo_id {
            return Err(StoreError::RepoMismatch {
                expected: repo_id,
                found: db.meta().repo_id,
            });
        }
        Ok(Some(Self { dirs, db }))
    }

    /// Create an empty store holding only a sealed config and key files.
    /// Built in a staging folder and renamed into place, like a local
    /// `init`, so it is either all there or not at all.
    pub fn init(
        dirs: StoreDirs,
        repo_id: RepoId,
        sealed_config: &[u8],
        key_files: &[KeyFile],
    ) -> Result<Self> {
        if sealed_config.len() > MAX_SMALL_BLOB {
            return Err(StoreError::Limit("sealed config is over 64 KiB".to_owned()));
        }
        if key_files.is_empty() || key_files.len() > 64 {
            return Err(StoreError::Limit(
                "a new repository needs 1 to 64 key files".to_owned(),
            ));
        }
        for key_file in key_files {
            key_file.check()?;
        }
        if dirs.root().exists() {
            return Err(StoreError::StoreExists(dirs.root().display().to_string()));
        }
        let parent = dirs
            .root()
            .parent()
            .ok_or_else(|| StoreError::NoStore(dirs.root().display().to_string()))?;
        fs::create_dir_all(parent)?;
        let staging = StoreDirs::at(parent.join(format!(".init-{repo_id}.tmp")));
        let _ = fs::remove_dir_all(staging.root());
        let built = (|| -> Result<()> {
            staging.create_all()?;
            drop(MetaDb::create(
                &staging.meta_db(),
                &DbInit {
                    repo_id,
                    sealed_config: sealed_config.to_vec(),
                    created_at_ms: now_ms(),
                    created_by_version: tool_version(),
                },
            )?);
            for key_file in key_files {
                write_new(&staging.keys().join(&key_file.name), &key_file.bytes)?;
            }
            fsync_dir(&staging.keys())?;
            fsync_dir(staging.root())?;
            fs::rename(staging.root(), dirs.root())?;
            fsync_dir(parent)?;
            Ok(())
        })();
        if let Err(error) = built {
            let _ = fs::remove_dir_all(staging.root());
            return Err(error);
        }
        let db = MetaDb::open(&dirs.meta_db())?;
        Ok(Self { dirs, db })
    }

    pub fn repo_id(&self) -> RepoId {
        self.db.meta().repo_id
    }

    pub fn sealed_config(&self) -> &[u8] {
        &self.db.meta().sealed_config
    }

    pub fn key_files(&self) -> Result<Vec<KeyFile>> {
        KeyFile::read_all(&self.dirs)
    }

    /// Add a key file. Create-only: the same file again is a no-op, and a
    /// name is never overwritten (it is a hash of the contents).
    pub fn put_key_file(&self, key_file: &KeyFile) -> Result<()> {
        key_file.check()?;
        let path = self.dirs.keys().join(&key_file.name);
        if path.exists() {
            return Ok(());
        }
        let _lock = StoreLock::acquire(&self.dirs.lock_file(), LOCK_TIMEOUT)?;
        let temp = self.dirs.keys().join(format!(".{}.tmp", key_file.name));
        write_new(&temp, &key_file.bytes)?;
        fs::rename(&temp, &path)?;
        fsync_dir(&self.dirs.keys())?;
        Ok(())
    }

    /// Packs sorted by id, starting after `after`; `true` when more follow.
    pub fn list_packs(&self, after: Option<PackId>) -> Result<(Vec<PackInfo>, bool)> {
        let after = after.map_or_else(Vec::new, |id| id.0.to_vec());
        let mut stmt = self.db.conn().prepare_cached(
            "SELECT pack_id, size, is_tree FROM packs WHERE pack_id > ?1 ORDER BY pack_id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![after, LIST_PAGE as i64 + 1], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, bool>(2)?,
            ))
        })?;
        let mut packs = Vec::new();
        for row in rows {
            let (id, size, is_tree) = row?;
            packs.push(PackInfo {
                id: PackId(
                    id.try_into().map_err(|_| {
                        StoreError::corrupt(None, None, "packs row has a bad pack id")
                    })?,
                ),
                size: size as u64,
                is_tree,
            });
        }
        let more = packs.len() > LIST_PAGE;
        packs.truncate(LIST_PAGE);
        Ok((packs, more))
    }

    pub fn has_packs(&self, ids: &[PackId]) -> Result<Vec<bool>> {
        check_count(ids.len(), MAX_IDS, "pack ids")?;
        let mut stmt = self
            .db
            .conn()
            .prepare_cached("SELECT count(*) > 0 FROM packs WHERE pack_id = ?1")?;
        ids.iter()
            .map(|id| Ok(stmt.query_row([id.0.as_slice()], |row| row.get(0))?))
            .collect()
    }

    /// Receive one pack, hashing it as it arrives. A pack the store already
    /// has is a no-op; a pack that fails a check leaves nothing behind.
    pub fn put_pack(&mut self, id: PackId, source: &mut dyn Read) -> Result<()> {
        let _lock = StoreLock::acquire(&self.dirs.lock_file(), LOCK_TIMEOUT)?;
        if self.has_packs(&[id])?.first() == Some(&true) {
            return Ok(());
        }
        let mut name = [0u8; 8];
        getrandom::fill(&mut name).map_err(|error| io::Error::other(error.to_string()))?;
        create_private_dir(&self.dirs.tmp())?;
        let temp = self
            .dirs
            .tmp()
            .join(format!("{}.upload.tmp", hex::encode(name)));
        let received = receive(&temp, id, source);
        let size = match received {
            Ok(size) => size,
            Err(error) => {
                let _ = fs::remove_file(&temp);
                return Err(error);
            }
        };
        let is_tree = {
            let mut file = File::open(&temp)?;
            match check_pack_structure(&mut file, size) {
                Ok(shape) => shape.is_tree_pack,
                Err(StoreError::Corrupt { reason, .. }) => {
                    let _ = fs::remove_file(&temp);
                    return Err(StoreError::BadUpload(reason));
                }
                Err(other) => {
                    let _ = fs::remove_file(&temp);
                    return Err(other);
                }
            }
        };

        let pack_dir = self.dirs.pack_dir(&id);
        if !pack_dir.is_dir() {
            create_private_dir(&self.dirs.packs())?;
            create_private_dir(&pack_dir)?;
            fsync_dir(&self.dirs.packs())?;
        }
        fs::rename(&temp, self.dirs.pack_path(&id))?;
        fsync_dir(&pack_dir)?;

        let tx = self
            .db
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO packs(pack_id, is_tree, size, created_at, indexed)
             VALUES (?1, ?2, ?3, ?4, 0)",
            params![id.0.as_slice(), is_tree, size as i64, now_ms() as i64],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Each pack's header and sealed footer, in the order asked.
    pub fn footers(&self, ids: &[PackId]) -> Result<Vec<(PackId, Vec<u8>)>> {
        check_count(ids.len(), MAX_IDS, "pack ids")?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let mut file = self.open_pack(id)?;
            let size = file.metadata()?.len();
            let shape = check_pack_structure(&mut file, size)?;
            if shape.footer_len > MAX_FOOTER_LEN {
                return Err(StoreError::Limit(format!(
                    "pack {id} has an oversized footer"
                )));
            }
            let mut blob = vec![0u8; 8 + shape.footer_len as usize];
            blob[..8].copy_from_slice(&shape.header);
            file.read_exact_at(&mut blob[8..], shape.footer_offset)?;
            out.push((*id, blob));
        }
        Ok(out)
    }

    /// The bytes at each `(offset, len)` of one pack, exactly.
    pub fn ranges(&self, id: &PackId, ranges: &[(u64, u32)]) -> Result<Vec<Vec<u8>>> {
        check_count(ranges.len(), MAX_RANGES, "ranges")?;
        let total: u64 = ranges.iter().map(|(_, len)| u64::from(*len)).sum();
        if total > MAX_RANGE_BYTES {
            return Err(StoreError::Limit("ranges ask for over 64 MiB".to_owned()));
        }
        let file = self.open_pack(id)?;
        let size = file.metadata()?.len();
        ranges
            .iter()
            .map(|(offset, len)| {
                if offset
                    .checked_add(u64::from(*len))
                    .is_none_or(|end| end > size)
                {
                    return Err(StoreError::Limit(format!(
                        "range past the end of pack {id}"
                    )));
                }
                let mut bytes = vec![0u8; *len as usize];
                file.read_exact_at(&mut bytes, *offset)?;
                Ok(bytes)
            })
            .collect()
    }

    fn open_pack(&self, id: &PackId) -> Result<File> {
        if self.has_packs(&[*id])?.first() != Some(&true) {
            return Err(StoreError::PackNotFound(id.to_string()));
        }
        Ok(File::open(self.dirs.pack_path(id))?)
    }

    pub fn read_ref(&self, hidden: &HiddenRef) -> Result<Option<RemoteRef>> {
        read_ref_row(self.db.conn(), hidden)
    }

    /// Every ref, sorted by hidden name.
    pub fn list_refs(&self) -> Result<Vec<RemoteRef>> {
        let mut stmt = self.db.conn().prepare_cached(
            "SELECT hidden, version, fence, owner, lease_expires_ms, sealed FROM refs ORDER BY hidden",
        )?;
        let rows = stmt.query_map([], ref_from_row)?;
        rows.map(|row| row?).collect()
    }

    /// Compare-and-swap one ref in one immediate transaction. The stored
    /// record is the client's, as sealed; only the numbers are checked.
    pub fn cas_ref(&mut self, request: &CasRequest) -> Result<CasOutcome> {
        if request.new_sealed.len() > MAX_SMALL_BLOB {
            return Err(StoreError::Limit(
                "sealed ref record is over 64 KiB".to_owned(),
            ));
        }
        let tx = self
            .db
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_ref_row(&tx, &request.hidden)?;
        let (version, fence) = match (&current, request.expect_version) {
            (None, None) => (1, 0),
            (Some(current), Some(expected)) if current.version == expected => {
                (expected + 1, current.fence)
            }
            _ => return Ok(CasOutcome::Conflict { current }),
        };
        if fence != request.expect_new_fence {
            return Ok(CasOutcome::Conflict { current });
        }
        tx.execute(
            "INSERT INTO refs(hidden, version, owner, fence, lease_expires_ms, sealed)
             VALUES (?1, ?2, NULL, ?3, NULL, ?4)
             ON CONFLICT(hidden) DO UPDATE SET version = ?2, fence = ?3, sealed = ?4",
            params![
                request.hidden.0.as_slice(),
                version as i64,
                fence as i64,
                request.new_sealed
            ],
        )?;
        tx.commit()?;
        Ok(CasOutcome::Ok { version, fence })
    }

    /// Start an upload lease of `ttl_ms`.
    pub fn acquire_lease(&mut self, ttl_ms: u64) -> Result<Lease> {
        let ttl_ms = check_ttl(ttl_ms)?;
        let mut id = [0u8; 16];
        getrandom::fill(&mut id).map_err(|error| io::Error::other(error.to_string()))?;
        let lease = Lease {
            id: hex::encode(id),
            expires_ms: now_ms() + ttl_ms,
        };
        self.db.conn().execute(
            "INSERT INTO leases(lease_id, holder, created_ms, expires_ms) VALUES (?1, 'upload', ?2, ?3)",
            params![lease.id, now_ms() as i64, lease.expires_ms as i64],
        )?;
        Ok(lease)
    }

    /// Push a live lease's expiry to `ttl_ms` from now.
    pub fn renew_lease(&mut self, id: &str, ttl_ms: u64) -> Result<Lease> {
        let ttl_ms = check_ttl(ttl_ms)?;
        let expires_ms = now_ms() + ttl_ms;
        let changed = self.db.conn().execute(
            "UPDATE leases SET expires_ms = ?2 WHERE lease_id = ?1 AND expires_ms > ?3",
            params![id, expires_ms as i64, now_ms() as i64],
        )?;
        if changed == 0 {
            return Err(StoreError::LeaseGone(id.to_owned()));
        }
        Ok(Lease {
            id: id.to_owned(),
            expires_ms,
        })
    }

    /// End a lease. Releasing one that is already gone is not an error.
    pub fn release_lease(&mut self, id: &str) -> Result<()> {
        self.db
            .conn()
            .execute("DELETE FROM leases WHERE lease_id = ?1", [id])?;
        Ok(())
    }

    /// Leases that have not expired.
    pub fn live_leases(&self) -> Result<Vec<Lease>> {
        let mut stmt = self.db.conn().prepare_cached(
            "SELECT lease_id, expires_ms FROM leases WHERE expires_ms > ?1 ORDER BY lease_id",
        )?;
        let rows = stmt.query_map([now_ms() as i64], |row| {
            Ok(Lease {
                id: row.get(0)?,
                expires_ms: row.get::<_, i64>(1)? as u64,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// Stream `source` into a new file at `temp`, hashing as it goes; the hash
/// must be `id`. Returns the size. The file is synced.
fn receive(temp: &std::path::Path, id: PackId, source: &mut dyn Read) -> Result<u64> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(temp)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        size += read as u64;
        if size > MAX_PACK_LEN {
            return Err(StoreError::Limit("pack is over 64 MiB".to_owned()));
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])?;
    }
    if hasher.finalize().as_bytes() != &id.0 {
        return Err(StoreError::BadUpload(
            "pack bytes do not hash to its id".to_owned(),
        ));
    }
    file.sync_all()?;
    Ok(size)
}

fn write_new(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn check_count(count: usize, cap: usize, what: &str) -> Result<()> {
    if count > cap {
        return Err(StoreError::Limit(format!(
            "over {cap} {what} in one request"
        )));
    }
    Ok(())
}

fn check_ttl(ttl_ms: u64) -> Result<u64> {
    if ttl_ms == 0 || ttl_ms > MAX_LEASE_MS {
        return Err(StoreError::Limit(
            "a lease lasts 1 ms to 24 hours".to_owned(),
        ));
    }
    Ok(ttl_ms)
}

fn read_ref_row(conn: &rusqlite::Connection, hidden: &HiddenRef) -> Result<Option<RemoteRef>> {
    let mut stmt = conn.prepare_cached(
        "SELECT hidden, version, fence, owner, lease_expires_ms, sealed FROM refs WHERE hidden = ?1",
    )?;
    stmt.query_row([hidden.0.as_slice()], ref_from_row)
        .optional()?
        .transpose()
}

fn ref_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<RemoteRef>> {
    let hidden: Vec<u8> = row.get(0)?;
    let version: i64 = row.get(1)?;
    let fence: i64 = row.get(2)?;
    let owner: Option<String> = row.get(3)?;
    let lease_expires_ms: Option<i64> = row.get(4)?;
    let sealed: Vec<u8> = row.get(5)?;
    Ok(hidden
        .try_into()
        .map(|hidden| RemoteRef {
            hidden: HiddenRef(hidden),
            version: version as u64,
            fence: fence as u64,
            owner,
            lease_expires_ms: lease_expires_ms.map(|ms| ms as u64),
            sealed,
        })
        .map_err(|_| StoreError::corrupt(None, None, "ref row has a bad hidden name")))
}
