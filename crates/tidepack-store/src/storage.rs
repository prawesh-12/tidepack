//! The storage side of a store: what a remote keeps and serves without a
//! key. Packs arrive whole and are checked only by their hash and shape;
//! refs are hidden names, plaintext numbers and sealed records. Used by
//! the in-process remote and by `serve`.
//!
//! Nothing here can decrypt anything, and nothing here needs to.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::str::FromStr;

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;

use crate::db::{DbInit, MetaDb};
use crate::dirs::{StoreDirs, fsync_dir};
use crate::error::{Result, StoreError};
use crate::keys::RepoId;
use crate::lock::{LOCK_TIMEOUT, StoreLock};
use crate::pack::{MAX_FOOTER_LEN, PackId, check_pack_structure};
use crate::store::{now_ms, tool_version};

/// `list_packs` returns at most this many packs per page.
pub const LIST_PAGE: usize = 10_000;
/// At most this many ids per `has_packs` or `get_footers` request.
pub const MAX_IDS: usize = 10_000;

/// A gc sweep's outcome: deleted pack ids, and kept packs with the
/// reason each was kept.
pub type GcSweepOutcome = (Vec<PackId>, Vec<(PackId, String)>);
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
/// The longest ownership lease a ref may carry: 90 days.
pub const MAX_OWNER_LEASE_MS: u64 = 90 * 24 * 60 * 60 * 1000;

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

/// How a compare-and-swap changes a ref's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerChange {
    /// Nobody owns it any more; the fence goes up (a handoff).
    Release,
    /// The asking machine owns it, for `lease_ms`; the fence goes up.
    Claim { lease_ms: u64 },
    /// The owner keeps it for `lease_ms` more; only the owner may.
    Renew { lease_ms: u64 },
}

/// Move a ref from `expect_version` to the sealed record `new_sealed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasRequest {
    pub hidden: HiddenRef,
    /// `None`: the ref must not exist yet.
    pub expect_version: Option<u64>,
    /// The machine asking (its random id).
    pub machine: String,
    /// The fencing token the client holds: a push carrying less than the
    /// ref's fence is refused. 0 for a machine that never claimed the ref.
    pub fence: u64,
    pub new_sealed: Vec<u8>,
    /// The fence the client sealed into `new_sealed`. The remote refuses
    /// with a conflict if its own result differs, so a record's numbers
    /// always match the row they are stored in.
    pub expect_new_fence: u64,
    pub owner_change: Option<OwnerChange>,
    /// Claim even from a live owner.
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    Ok {
        version: u64,
        fence: u64,
    },
    /// The ref is not at the expected version, is owned by another
    /// machine whose lease is live, or the fence differs.
    Conflict {
        current: Option<RemoteRef>,
    },
    /// The request's fence is below the ref's: the ref was handed off
    /// since this machine last held it.
    Fenced {
        current: RemoteRef,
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
    /// A key file named after its contents.
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            name: key_file_name(&bytes),
            bytes,
        }
    }

    /// Check the name is the one its bytes give it.
    pub fn check(&self) -> Result<()> {
        if self.bytes.len() > MAX_SMALL_BLOB {
            return Err(StoreError::Limit("key file is over 64 KiB".to_owned()));
        }
        if self.name != key_file_name(&self.bytes) {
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

/// A store opened without keys. Every file inside it is reached from the
/// store folder one name at a time, never following a symlink, so nothing
/// it reads or writes can be outside that folder.
#[derive(Debug)]
pub struct StorageSide {
    dirs: StoreDirs,
    root: OwnedFd,
    db: MetaDb,
}

impl StorageSide {
    /// Open the store at `dirs`; `None` if there is none.
    pub fn open(dirs: StoreDirs, repo_id: RepoId) -> Result<Option<Self>> {
        Self::open_inner(dirs, repo_id, false)
    }

    /// Like `open`, but the database is opened strictly read-only:
    /// no WAL setup, no migration, no writes (for `serve --read-only`).
    pub fn open_readonly(dirs: StoreDirs, repo_id: RepoId) -> Result<Option<Self>> {
        Self::open_inner(dirs, repo_id, true)
    }

    fn open_inner(dirs: StoreDirs, repo_id: RepoId, read_only: bool) -> Result<Option<Self>> {
        match fs::symlink_metadata(dirs.root()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(metadata) if !metadata.is_dir() => return Err(unsafe_path(dirs.root())),
            Ok(_) => {}
        }
        match fs::symlink_metadata(dirs.meta_db()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(metadata) if !metadata.is_file() => return Err(unsafe_path(&dirs.meta_db())),
            Ok(_) => {}
        }
        dirs.check_private()?;
        let root = open_dir(rustix::fs::CWD, dirs.root())?;
        let db = if read_only {
            MetaDb::open_readonly(&dirs.meta_db())?
        } else {
            MetaDb::open(&dirs.meta_db())?
        };
        if db.meta().repo_id != repo_id {
            return Err(StoreError::RepoMismatch {
                expected: repo_id,
                found: db.meta().repo_id,
            });
        }
        Ok(Some(Self { dirs, root, db }))
    }

    /// The folder `names` below the store folder, created (mode 0700) if
    /// asked. A symlink or a file anywhere on the way is refused.
    fn dir(&self, names: &[&str], create: bool) -> Result<OwnedFd> {
        let mut current = rustix::io::dup(&self.root)?;
        for name in names {
            current = dir_at(current.as_fd(), name, create)?;
        }
        Ok(current)
    }

    fn lock(&self) -> Result<StoreLock> {
        StoreLock::acquire(&self.dirs.lock_file(), LOCK_TIMEOUT)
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
        if fs::symlink_metadata(dirs.root()).is_ok() {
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
            let keys = open_dir(rustix::fs::CWD, &staging.keys())?;
            for key_file in key_files {
                write_new(keys.as_fd(), &key_file.name, &key_file.bytes)?;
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
        let root = open_dir(rustix::fs::CWD, dirs.root())?;
        let db = MetaDb::open(&dirs.meta_db())?;
        Ok(Self { dirs, root, db })
    }

    pub fn repo_id(&self) -> RepoId {
        self.db.meta().repo_id
    }

    pub fn sealed_config(&self) -> &[u8] {
        &self.db.meta().sealed_config
    }

    /// Every key file, sorted by name.
    pub fn key_files(&self) -> Result<Vec<KeyFile>> {
        let keys = self.dir(&["keys"], false)?;
        let mut names = Vec::new();
        for entry in rustix::fs::Dir::read_from(&keys)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.len() == 20 && name.ends_with(".age") && !name.starts_with('.') {
                names.push(name);
            }
        }
        names.sort();
        let mut files = Vec::with_capacity(names.len());
        for name in names {
            let mut file = open_file(keys.as_fd(), &name)?;
            let mut bytes = Vec::new();
            (&mut file)
                .take(MAX_SMALL_BLOB as u64 + 1)
                .read_to_end(&mut bytes)?;
            files.push(KeyFile { name, bytes });
        }
        Ok(files)
    }

    /// Add a key file. Create-only: the same file again is a no-op, and a
    /// name is never overwritten (it is a hash of the contents).
    pub fn put_key_file(&self, key_file: &KeyFile) -> Result<()> {
        key_file.check()?;
        let _lock = self.lock()?;
        let keys = self.dir(&["keys"], true)?;
        if open_file(keys.as_fd(), &key_file.name).is_ok() {
            return Ok(());
        }
        let temp = format!(".{}.tmp", key_file.name);
        let _ = rustix::fs::unlinkat(&keys, &temp, rustix::fs::AtFlags::empty());
        write_new(keys.as_fd(), &temp, &key_file.bytes)?;
        rustix::fs::renameat(&keys, &temp, &keys, &key_file.name)?;
        File::from(keys).sync_all()?;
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
        let _lock = self.lock()?;
        if self.has_packs(&[id])?.first() == Some(&true) {
            return Ok(());
        }
        let mut random = [0u8; 8];
        getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
        let tmp = self.dir(&["tmp"], true)?;
        let temp = format!("{}.upload.tmp", hex::encode(random));
        let remove_temp = || {
            let _ = rustix::fs::unlinkat(&tmp, &temp, rustix::fs::AtFlags::empty());
        };
        let checked = receive(tmp.as_fd(), &temp, id, source).and_then(|size| {
            let mut file = open_file(tmp.as_fd(), &temp)?;
            match check_pack_structure(&mut file, size) {
                Ok(shape) => Ok((size, shape.is_tree_pack)),
                Err(StoreError::Corrupt { reason, .. }) => Err(StoreError::BadUpload(reason)),
                Err(other) => Err(other),
            }
        });
        let (size, is_tree) = match checked {
            Ok(checked) => checked,
            Err(error) => {
                remove_temp();
                return Err(error);
            }
        };

        let name = id.to_string();
        let packs = self.dir(&["packs"], true)?;
        let pack_dir = match dir_at(packs.as_fd(), &name[..2], false) {
            Ok(dir) => dir,
            Err(_) => {
                let dir = dir_at(packs.as_fd(), &name[..2], true)?;
                File::from(packs).sync_all()?;
                dir
            }
        };
        if let Err(error) = rustix::fs::renameat(&tmp, &temp, &pack_dir, format!("{name}.pack")) {
            remove_temp();
            return Err(error.into());
        }
        File::from(pack_dir).sync_all()?;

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
        let name = id.to_string();
        let dir = self.dir(&["packs", &name[..2]], false)?;
        open_file(dir.as_fd(), &format!("{name}.pack"))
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

    /// Compare-and-swap one ref in one immediate transaction, with
    /// fencing and owner changes. Lease times are this machine's clock
    /// only. The stored record is the client's, as sealed; only the
    /// numbers are checked.
    pub fn cas_ref(&mut self, request: &CasRequest) -> Result<CasOutcome> {
        // Under the store lock, like gc_sweep: a sweep's lease check
        // and this CAS must exclude each other (see gc_sweep).
        let _lock = self.lock()?;
        if request.new_sealed.len() > MAX_SMALL_BLOB {
            return Err(StoreError::Limit(
                "sealed ref record is over 64 KiB".to_owned(),
            ));
        }
        if request.machine.is_empty() || request.machine.len() > 64 {
            return Err(StoreError::Limit(
                "a machine id is 1 to 64 bytes".to_owned(),
            ));
        }
        if let Some(OwnerChange::Claim { lease_ms } | OwnerChange::Renew { lease_ms }) =
            request.owner_change
            && (lease_ms == 0 || lease_ms > MAX_OWNER_LEASE_MS)
        {
            return Err(StoreError::Limit(
                "an ownership lease lasts 1 ms to 90 days".to_owned(),
            ));
        }
        let now = now_ms();
        let tx = self
            .db
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = read_ref_row(&tx, &request.hidden)?;
        let conflict = |current: Option<RemoteRef>| Ok(CasOutcome::Conflict { current });

        // 1. The version.
        if current.as_ref().map(|current| current.version) != request.expect_version {
            return conflict(current);
        }
        // 2. The fence.
        if let Some(cur) = &current
            && request.fence < cur.fence
        {
            return Ok(CasOutcome::Fenced {
                current: cur.clone(),
            });
        }
        let live_owner = current.as_ref().and_then(|cur| {
            cur.owner
                .clone()
                .filter(|_| cur.lease_expires_ms.is_some_and(|expires| expires > now))
        });
        // 3. A claim from a live owner needs `force`.
        if matches!(request.owner_change, Some(OwnerChange::Claim { .. }))
            && live_owner
                .as_ref()
                .is_some_and(|owner| *owner != request.machine)
            && !request.force
        {
            return conflict(current);
        }
        // 4. and 5. The new numbers.
        let version = current.as_ref().map_or(1, |cur| cur.version + 1);
        let cur_fence = current.as_ref().map_or(0, |cur| cur.fence);
        let cur_owner = current.as_ref().and_then(|cur| cur.owner.clone());
        let cur_lease = current.as_ref().and_then(|cur| cur.lease_expires_ms);
        let (fence, owner, lease_expires_ms) = match request.owner_change {
            None => (cur_fence, cur_owner, cur_lease),
            Some(OwnerChange::Release) => (cur_fence + 1, None, None),
            Some(OwnerChange::Claim { lease_ms }) => (
                cur_fence + 1,
                Some(request.machine.clone()),
                Some(now + lease_ms),
            ),
            Some(OwnerChange::Renew { lease_ms }) => {
                if cur_owner.as_deref() != Some(request.machine.as_str()) {
                    return conflict(current);
                }
                (cur_fence, cur_owner, Some(now + lease_ms))
            }
        };
        if fence != request.expect_new_fence {
            return conflict(current);
        }
        // 6. Store the numbers and the client's record.
        tx.execute(
            "INSERT INTO refs(hidden, version, owner, fence, lease_expires_ms, sealed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(hidden) DO UPDATE
               SET version = ?2, owner = ?3, fence = ?4, lease_expires_ms = ?5, sealed = ?6",
            params![
                request.hidden.0.as_slice(),
                version as i64,
                owner,
                fence as i64,
                lease_expires_ms.map(|ms| ms as i64),
                request.new_sealed
            ],
        )?;
        tx.commit()?;
        Ok(CasOutcome::Ok { version, fence })
    }

    /// Start an upload lease of `ttl_ms`.
    pub fn acquire_lease(&mut self, ttl_ms: u64) -> Result<Lease> {
        // Under the store lock: gc_sweep's lease snapshot must be
        // atomic with lease creation, or a push could acquire a
        // lease and skip an upload for a pack mid-sweep.
        let _lock = self.lock()?;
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
        let _lock = self.lock()?;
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
        let _lock = self.lock()?;
        self.db
            .conn()
            .execute("DELETE FROM leases WHERE lease_id = ?1", [id])?;
        Ok(())
    }

    /// Record gc marks for packs this store holds (its own clock), one
    /// `gc_mark:<pack>` meta row each, keeping the earliest mark.
    /// Returns the marks recorded, in request order.
    pub fn gc_mark(&mut self, packs: &[PackId], now_ms: u64) -> Result<Vec<(PackId, u64)>> {
        let _lock = self.lock()?;
        let tx = self
            .db
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut out = Vec::new();
        for pack in packs {
            let exists: bool = tx.query_row(
                "SELECT count(*) > 0 FROM packs WHERE pack_id = ?1",
                [pack.0.as_slice()],
                |row| row.get(0),
            )?;
            if !exists {
                continue;
            }
            let key = format!("gc_mark:{pack}");
            tx.execute(
                "INSERT OR IGNORE INTO meta(key, value) VALUES (?1, ?2)",
                params![key, now_ms.to_string().into_bytes()],
            )?;
            let value: Vec<u8> =
                tx.query_row("SELECT value FROM meta WHERE key = ?1", [&key], |row| {
                    row.get(0)
                })?;
            let marked = std::str::from_utf8(&value)
                .ok()
                .and_then(|text| text.parse::<u64>().ok())
                .unwrap_or(now_ms);
            out.push((*pack, marked));
        }
        tx.commit()?;
        Ok(out)
    }

    /// The gc marks recorded so far for these packs (read-only).
    pub fn gc_marks(&self, packs: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        let conn = self.db.conn();
        let mut out = Vec::new();
        for pack in packs {
            let key = format!("gc_mark:{pack}");
            let value: Option<Vec<u8>> = conn
                .query_row("SELECT value FROM meta WHERE key = ?1", [&key], |row| {
                    row.get(0)
                })
                .optional()?;
            if let Some(value) = value
                && let Ok(text) = std::str::from_utf8(&value)
                && let Ok(marked) = text.parse::<u64>()
            {
                out.push((*pack, marked));
            }
        }
        Ok(out)
    }

    /// Delete marked packs whose grace has passed and which no older
    /// active upload lease protects. Index rows go first in one
    /// transaction, pack files after it commits. Returns (deleted,
    /// kept-with-reason).
    pub fn gc_sweep(
        &mut self,
        packs: &[PackId],
        grace_ms: u64,
        now_ms: u64,
    ) -> Result<GcSweepOutcome> {
        let _lock = self.lock()?;
        let mut eligible: Vec<PackId> = Vec::new();
        let mut kept: Vec<(PackId, String)> = Vec::new();
        {
            let conn = self.db.conn();
            let mut lease_created: Vec<i64> = Vec::new();
            {
                let mut stmt =
                    conn.prepare_cached("SELECT created_ms FROM leases WHERE expires_ms > ?1")?;
                let rows = stmt.query_map([now_ms as i64], |row| row.get::<_, i64>(0))?;
                for row in rows {
                    lease_created.push(row?);
                }
            }
            for pack in packs {
                let exists: bool = conn.query_row(
                    "SELECT count(*) > 0 FROM packs WHERE pack_id = ?1",
                    [pack.0.as_slice()],
                    |row| row.get(0),
                )?;
                if !exists {
                    kept.push((*pack, "not found".to_owned()));
                    continue;
                }
                let key = format!("gc_mark:{pack}");
                let marked: Option<Vec<u8>> = conn
                    .query_row("SELECT value FROM meta WHERE key = ?1", [&key], |row| {
                        row.get(0)
                    })
                    .optional()?;
                let Some(marked) = marked
                    .as_deref()
                    .and_then(|bytes| std::str::from_utf8(bytes).ok())
                    .and_then(|text| text.parse::<u64>().ok())
                else {
                    kept.push((*pack, "not marked".to_owned()));
                    continue;
                };
                if now_ms.saturating_sub(marked) < grace_ms {
                    kept.push((*pack, "grace".to_owned()));
                    continue;
                }
                // Any active upload lease blocks: a push in flight
                // right now may be about to reference this pack, and
                // the lease table check under the store lock is what
                // makes that exclusion atomic with the sweep.
                if !lease_created.is_empty() {
                    kept.push((*pack, "lease".to_owned()));
                    continue;
                }
                eligible.push(*pack);
            }
        }
        if !eligible.is_empty() {
            let tx = self
                .db
                .conn_mut()
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            for pack in &eligible {
                tx.execute(
                    "DELETE FROM objects WHERE pack_id = ?1",
                    params![pack.0.as_slice()],
                )?;
                tx.execute(
                    "DELETE FROM packs WHERE pack_id = ?1",
                    params![pack.0.as_slice()],
                )?;
                tx.execute(
                    "DELETE FROM meta WHERE key = ?1",
                    params![format!("gc_mark:{pack}")],
                )?;
            }
            tx.commit()?;
            for pack in &eligible {
                let path = self.dirs.pack_path(pack);
                match fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
                if let Ok(dir) = fs::File::open(self.dirs.pack_dir(pack)) {
                    let _ = dir.sync_all();
                }
            }
        }
        Ok((eligible, kept))
    }

    /// Remove every file of this repository from the store folder and
    /// the folder itself. Links are unlinked, never followed.
    pub fn drop_repo(&self) -> Result<()> {
        let _lock = self.lock()?;
        fn remove_contents(dir: &Path) -> io::Result<()> {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    remove_contents(&path)?;
                    fs::remove_dir(&path)?;
                } else {
                    fs::remove_file(&path)?;
                }
            }
            Ok(())
        }
        let root = self.dirs.root();
        remove_contents(root)?;
        fs::remove_dir(root)?;
        if let Some(parent) = root.parent()
            && let Ok(fd) = fs::File::open(parent)
        {
            let _ = fd.sync_all();
        }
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

// A key file's name: the first 8 bytes of its plain BLAKE3, in hex. This
// is a content name for an age file, not an object id.
fn key_file_name(bytes: &[u8]) -> String {
    format!("{}.age", hex::encode(&blake3::hash(bytes).as_bytes()[..8]))
}

/// Stream `source` into a new file `name` in `dir`, hashing as it goes; the
/// hash must be `id`. Returns the size. The file is synced.
fn receive(dir: BorrowedFd<'_>, name: &str, id: PackId, source: &mut dyn Read) -> Result<u64> {
    let mut file = create_file(dir, name)?;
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

fn write_new(dir: BorrowedFd<'_>, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file = create_file(dir, name)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn unsafe_path(path: &Path) -> StoreError {
    StoreError::UnsafePath(path.display().to_string())
}

/// Open a folder, refusing a symlink.
fn open_dir(parent: BorrowedFd<'_>, path: &Path) -> Result<OwnedFd> {
    rustix::fs::openat(
        parent,
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| match errno {
        Errno::NOTDIR | Errno::LOOP => unsafe_path(path),
        other => io::Error::from(other).into(),
    })
}

/// The folder `name` in `parent`, created if asked and missing.
fn dir_at(parent: BorrowedFd<'_>, name: &str, create: bool) -> Result<OwnedFd> {
    match open_dir(parent, Path::new(name)) {
        Err(StoreError::Io(error)) if create && error.kind() == io::ErrorKind::NotFound => {
            match rustix::fs::mkdirat(parent, name, Mode::from_raw_mode(0o700)) {
                Ok(()) | Err(Errno::EXIST) => {}
                Err(errno) => return Err(io::Error::from(errno).into()),
            }
            open_dir(parent, Path::new(name))
        }
        other => other,
    }
}

/// Open an existing file for reading, refusing a symlink.
fn open_file(dir: BorrowedFd<'_>, name: &str) -> Result<File> {
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|errno| match errno {
        Errno::LOOP => unsafe_path(Path::new(name)),
        other => io::Error::from(other).into(),
    })?;
    let file = File::from(fd);
    if !file.metadata()?.is_file() {
        return Err(unsafe_path(Path::new(name)));
    }
    Ok(file)
}

/// Create a new file (mode 0600); fails if anything has the name.
fn create_file(dir: BorrowedFd<'_>, name: &str) -> Result<File> {
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(io::Error::from)?;
    Ok(File::from(fd))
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
