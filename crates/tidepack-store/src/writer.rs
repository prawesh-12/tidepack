//! The store writer: one thread appends every new object to packs and, at
//! commit, seals them and records everything in one SQLite transaction.

use std::collections::HashSet;
use std::fs;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, bounded};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use tidepack_core::{ObjectId, ObjectKind, RefName};

use crate::crypto::RepoCrypto;
use crate::db::{CheckoutRow, MetaDb, SnapshotRow, StatRow, join_ids};
use crate::dirs::StoreDirs;
use crate::error::{Result, StoreError};
use crate::failpoint::failpoint;
use crate::lock::StoreLock;
use crate::pack::{PACK_TARGET, PackEntry, PackId, PackReader, PackWriter, SealedPack, seal_plain};
use crate::refs::{
    DEFAULT_LEASE_MS, Ownership, RefState, hidden_ref_name, open_ref_record, seal_ref_record,
};
use crate::store::now_ms;

/// At most this many objects wait between producers and the writer. One
/// message holds one sealed object (at most about 4.2 MiB), which bounds
/// queued memory; a full queue blocks producers.
pub const WRITER_QUEUE: usize = 64;
/// Dedupe lookups against `objects` are batched this many at a time.
const LOOKUP_EVERY: usize = 256;

/// Settings for one write transaction.
#[derive(Debug, Clone, Copy)]
pub struct WriteOptions {
    /// Seal a pack when the next entry would take it past this many bytes.
    pub pack_target: u64,
    /// How long to wait for the store lock before giving up.
    pub lock_timeout: std::time::Duration,
}

impl Default for WriteOptions {
    fn default() -> Self {
        Self {
            pack_target: PACK_TARGET,
            lock_timeout: crate::lock::LOCK_TIMEOUT,
        }
    }
}

/// An object already in its stored (compressed, sealed) form.
#[derive(Debug, Clone)]
pub struct StoredEntry {
    pub id: ObjectId,
    pub kind: ObjectKind,
    pub stored: Vec<u8>,
}

/// A local compare-and-swap on one ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefUpdate {
    pub name: RefName,
    /// `None`: the ref must not exist yet. `Some(v)`: it must be at version `v`.
    pub expect_version: Option<u64>,
    pub new_snapshot: ObjectId,
    /// New owner and fence (a claim, a release, or a mirror of a remote's);
    /// `None` keeps the ref's.
    pub ownership: Option<Ownership>,
}

/// A change to the `meta` rows a commit may make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaChange {
    /// Remember (or, with `None`, forget) the side ref this machine's
    /// snapshots of `of` go to while another machine owns it.
    ActiveSideRef { of: RefName, side: Option<RefName> },
}

impl MetaChange {
    pub(crate) fn key(of: &RefName) -> String {
        format!("active_side_ref:{}", of.as_str())
    }
}

/// Everything recorded by one commit, in one SQLite transaction.
#[derive(Debug, Clone, Default)]
pub struct CommitRequest {
    /// The snapshot object must have been put in this transaction or exist.
    pub snapshot: Option<SnapshotRow>,
    pub ref_update: Option<RefUpdate>,
    pub stat_cache: Vec<StatRow>,
    pub checkout: Option<CheckoutRow>,
    /// Snapshots fetched from elsewhere (a pull), oldest first. Each must
    /// have been put in this transaction or exist, like `snapshot`.
    pub imported: Vec<SnapshotRow>,
    /// More refs moved in the same transaction, after `ref_update`. A
    /// conflict on any of them records nothing.
    pub extra_ref_updates: Vec<RefUpdate>,
    /// `meta` rows to change, after the refs.
    pub meta: Vec<MetaChange>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    Committed {
        new_ref_version: Option<u64>,
    },
    /// The ref moved since the caller read it; nothing was recorded.
    RefConflict {
        current: Option<RefState>,
    },
}

enum Message {
    Put(StoredEntry),
    /// Move an object already stored elsewhere into this transaction's
    /// packs (gc repacking), recording its old pack for the commit-time
    /// location update.
    Relocate(StoredEntry, PackId),
    /// The flag keeps the transaction open after a ref conflict.
    Commit(Box<CommitRequest>, bool, Sender<Result<CommitOutcome>>),
    Abort(Sender<Result<()>>),
}

/// An open write transaction. Holds the store lock until it ends.
pub struct WriteTxn {
    sender: Option<Sender<Message>>,
    handle: Option<JoinHandle<()>>,
    crypto: Arc<RepoCrypto>,
    _lock: StoreLock,
}

impl std::fmt::Debug for WriteTxn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteTxn").finish_non_exhaustive()
    }
}

impl WriteTxn {
    pub(crate) fn start(
        dirs: StoreDirs,
        crypto: Arc<RepoCrypto>,
        lock: StoreLock,
        options: WriteOptions,
    ) -> Result<Self> {
        let db = MetaDb::open(&dirs.meta_db())?;
        db.check_writable()?;
        let (sender, receiver) = bounded(WRITER_QUEUE);
        let writer = Writer {
            dirs,
            crypto: crypto.clone(),
            db,
            options,
            pending: HashSet::new(),
            queue: Vec::new(),
            relocations: Vec::new(),
            data: None,
            trees: None,
            sealed: Vec::new(),
            failed: None,
        };
        let handle = thread::Builder::new()
            .name("tidepack-writer".to_owned())
            .spawn(move || writer.run(&receiver))?;
        Ok(Self {
            sender: Some(sender),
            handle: Some(handle),
            crypto,
            _lock: lock,
        })
    }

    fn send(&self, message: Message) -> Result<()> {
        self.sender
            .as_ref()
            .ok_or(StoreError::WriterGone)?
            .send(message)
            .map_err(|_| StoreError::WriterGone)
    }

    /// The keyed id `plaintext` would get.
    pub fn id_of(&self, kind: ObjectKind, plaintext: &[u8]) -> ObjectId {
        self.crypto.keys.id_key().id(kind, plaintext)
    }

    /// Compress and seal in the calling thread, then queue for the writer.
    /// Blocks while the queue is full.
    pub fn put(&self, kind: ObjectKind, plaintext: &[u8]) -> Result<ObjectId> {
        let id = self.id_of(kind, plaintext);
        self.put_with_id(id, kind, plaintext)?;
        Ok(id)
    }

    /// Like [`WriteTxn::put`] when the caller already hashed the bytes.
    /// Returns the sealed (stored) length.
    pub fn put_with_id(&self, id: ObjectId, kind: ObjectKind, plaintext: &[u8]) -> Result<usize> {
        let stored = seal_plain(&self.crypto, id, kind, plaintext)?;
        let len = stored.len();
        self.put_stored(StoredEntry { id, kind, stored })?;
        Ok(len)
    }

    /// Bytes already stored elsewhere (a pull or a repack). The caller has
    /// opened and checked them against `entry.id`.
    pub fn put_stored(&self, entry: StoredEntry) -> Result<()> {
        self.send(Message::Put(entry))
    }

    /// Move `entry` (already indexed in `from`) into this transaction's
    /// packs: its stored bytes are appended like a put, but the commit
    /// updates the existing object row's location instead of inserting
    /// a new one. Used by gc repacking.
    pub fn relocate(&self, entry: StoredEntry, from: PackId) -> Result<()> {
        self.send(Message::Relocate(entry, from))
    }

    /// Seal packs, then one SQLite transaction. Returns after COMMIT.
    pub fn commit(mut self, request: CommitRequest) -> Result<CommitOutcome> {
        let (reply, answer) = bounded(1);
        self.send(Message::Commit(Box::new(request), false, reply))?;
        let outcome = answer.recv().map_err(|_| StoreError::WriterGone)?;
        self.finish()?;
        outcome
    }

    /// Like [`WriteTxn::commit`], but a ref conflict leaves the transaction
    /// open with everything put so far: the caller can put a new snapshot
    /// object (with the moved ref as its parent) and commit again without
    /// putting the rest again. Any other outcome ends the transaction.
    pub fn commit_or_retry(&mut self, request: CommitRequest) -> Result<CommitOutcome> {
        let (reply, answer) = bounded(1);
        self.send(Message::Commit(Box::new(request), true, reply))?;
        let outcome = answer.recv().map_err(|_| StoreError::WriterGone)?;
        if !matches!(outcome, Ok(CommitOutcome::RefConflict { .. })) {
            self.finish()?;
        }
        outcome
    }

    /// Delete this transaction's packs and record nothing.
    pub fn abort(mut self) -> Result<()> {
        let (reply, answer) = bounded(1);
        self.send(Message::Abort(reply))?;
        let outcome = answer.recv().map_err(|_| StoreError::WriterGone)?;
        self.finish()?;
        outcome
    }

    fn finish(&mut self) -> Result<()> {
        self.sender = None;
        match self.handle.take().map(JoinHandle::join) {
            Some(Err(_)) => Err(StoreError::WriterGone),
            _ => Ok(()),
        }
    }
}

impl Drop for WriteTxn {
    fn drop(&mut self) {
        // Closing the channel makes the writer abandon its packs and exit.
        let _ = self.finish();
    }
}

struct Writer {
    dirs: StoreDirs,
    crypto: Arc<RepoCrypto>,
    db: MetaDb,
    options: WriteOptions,
    /// Ids appended in this transaction.
    pending: HashSet<ObjectId>,
    /// Puts waiting for one batched dedupe lookup, tagged with the pack
    /// to relocate from when it is a relocation rather than a put.
    queue: Vec<(StoredEntry, Option<PackId>)>,
    /// Objects moved by this transaction: (id, pack it moves from).
    relocations: Vec<(ObjectId, PackId)>,
    data: Option<PackWriter>,
    trees: Option<PackWriter>,
    sealed: Vec<SealedPack>,
    /// The first error hit while appending; reported at commit.
    failed: Option<StoreError>,
}

impl Writer {
    fn run(mut self, receiver: &Receiver<Message>) {
        for message in receiver {
            match message {
                Message::Put(entry) => {
                    if self.failed.is_none() {
                        self.queue.push((entry, None));
                        if self.queue.len() >= LOOKUP_EVERY
                            && let Err(error) = self.drain_queue()
                        {
                            self.failed = Some(error);
                        }
                    }
                }
                Message::Relocate(entry, from) => {
                    if self.failed.is_none() {
                        self.queue.push((entry, Some(from)));
                        if self.queue.len() >= LOOKUP_EVERY
                            && let Err(error) = self.drain_queue()
                        {
                            self.failed = Some(error);
                        }
                    }
                }
                Message::Commit(request, keep_on_conflict, reply) => {
                    let outcome = self.commit(*request);
                    let conflict = matches!(outcome, Ok(CommitOutcome::RefConflict { .. }));
                    if outcome.is_err() || (conflict && !keep_on_conflict) {
                        // Nothing in meta.db points at these packs.
                        self.discard();
                    }
                    let _ = reply.send(outcome);
                    if !(conflict && keep_on_conflict) {
                        return;
                    }
                }
                Message::Abort(reply) => {
                    self.discard();
                    let _ = reply.send(Ok(()));
                    return;
                }
            }
        }
        // The transaction was dropped without commit or abort.
        self.discard();
    }

    /// Dedupe the queued puts and append the new ones to packs.
    fn drain_queue(&mut self) -> Result<()> {
        let queue = std::mem::take(&mut self.queue);
        let ids: Vec<ObjectId> = queue.iter().map(|(entry, _)| entry.id).collect();
        let stored = self.db.lookup_many(&ids)?;
        for ((entry, from), location) in queue.into_iter().zip(stored) {
            match from {
                Some(old_pack) => {
                    // Already indexed (in `old_pack`): append its stored
                    // bytes to the new packs and remember the move. The
                    // commit updates the row; the dedupe lookup must not
                    // skip it.
                    if self.pending.insert(entry.id) {
                        self.append(&entry)?;
                        self.relocations.push((entry.id, old_pack));
                    }
                }
                None => {
                    if location.is_some() || !self.pending.insert(entry.id) {
                        continue;
                    }
                    self.append(&entry)?;
                }
            }
        }
        Ok(())
    }

    fn append(&mut self, entry: &StoredEntry) -> Result<()> {
        let is_tree = !matches!(entry.kind, ObjectKind::Chunk);
        let target = self.options.pack_target;
        let slot = if is_tree {
            &mut self.trees
        } else {
            &mut self.data
        };
        if let Some(open) = slot
            && !open.is_empty()
            && (open.footer_full() || open.data_len() + entry.stored.len() as u64 > target)
            && let Some(full) = slot.take()
        {
            self.sealed.push(full.seal()?);
        }
        let slot = if is_tree {
            &mut self.trees
        } else {
            &mut self.data
        };
        let writer = match slot {
            Some(writer) => writer,
            None => slot.insert(PackWriter::create(
                &self.dirs,
                is_tree,
                self.crypto.clone(),
            )?),
        };
        writer.append(entry.id, entry.kind, &entry.stored)?;
        Ok(())
    }

    /// Delete everything this transaction wrote. Nothing in `meta.db`
    /// points at these packs, and the store lock is held.
    fn discard(&mut self) {
        for writer in [self.data.take(), self.trees.take()].into_iter().flatten() {
            writer.abandon();
        }
        for pack in self.sealed.drain(..) {
            let _ = fs::remove_file(self.dirs.pack_path(&pack.id));
        }
    }

    fn commit(&mut self, request: CommitRequest) -> Result<CommitOutcome> {
        if let Some(error) = self.failed.take() {
            return Err(error);
        }
        self.drain_queue()?;

        // 1. Seal the open packs: fsync file, rename, fsync folder. After
        //    this every pack the snapshot needs is durable.
        for writer in [self.data.take(), self.trees.take()].into_iter().flatten() {
            if writer.is_empty() {
                writer.abandon();
            } else {
                self.sealed.push(writer.seal()?);
            }
        }

        failpoint("commit.after_seal_before_begin");
        let crypto = self.crypto.clone();
        let created_at = now_ms() as i64;
        let new_trees = self.new_tree_ids();
        let conn = self.db.conn_mut();
        // 2. BEGIN IMMEDIATE: the one write transaction.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // 3. Pack rows, then object rows (first location wins).
        {
            let mut pack_row = tx.prepare_cached(
                "INSERT OR IGNORE INTO packs(pack_id, is_tree, size, created_at, indexed)
                 VALUES (?1, ?2, ?3, ?4, 1)",
            )?;
            let mut object_row = tx.prepare_cached(
                "INSERT OR IGNORE INTO objects(id, pack_id, kind, pack_offset, stored_len)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for pack in &self.sealed {
                pack_row.execute(params![
                    pack.id.0.as_slice(),
                    pack.is_tree_pack,
                    pack.size as i64,
                    created_at
                ])?;
                for entry in &pack.entries {
                    object_row.execute(params![
                        entry.id.as_bytes().as_slice(),
                        pack.id.0.as_slice(),
                        entry.kind as u8,
                        entry.offset as i64,
                        entry.stored_len
                    ])?;
                }
            }
        }

        // 4. Closure check, then 5. the snapshot rows.
        for snapshot in request.imported.iter().chain(&request.snapshot) {
            for (id, what) in [(snapshot.id, "snapshot"), (snapshot.root, "root")] {
                let present: bool = tx.query_row(
                    "SELECT count(*) > 0 FROM objects WHERE id = ?1",
                    [id.as_bytes().as_slice()],
                    |row| row.get(0),
                )?;
                if !present {
                    tracing::debug!(%id, what, "commit refused: object missing");
                    return Err(StoreError::MissingRoot(id));
                }
            }
            if cfg!(debug_assertions) {
                check_new_trees_closed(&tx, &self.dirs, &crypto, &new_trees, snapshot.root)?;
            }
            tx.execute(
                "INSERT OR IGNORE INTO snapshots(id, root, first_parent, log_parent, created_at_ms,
                   machine_name, message, method)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    snapshot.id.as_bytes().as_slice(),
                    snapshot.root.as_bytes().as_slice(),
                    snapshot.first_parent.map(|id| id.0.to_vec()),
                    snapshot.log_parent.map(|id| id.0.to_vec()),
                    snapshot.created_at_ms as i64,
                    snapshot.machine_name,
                    snapshot.message,
                    snapshot.method as u8
                ],
            )?;
        }

        // Relocated objects keep their id and kind; only their location
        // moves to the new packs sealed above.
        if !self.relocations.is_empty() {
            for (id, old_pack) in &self.relocations {
                // Find this object's new entry by id (its new pack is the
                // one sealed in this transaction holding it).
                let found = self.sealed.iter().find_map(|pack| {
                    pack.entries
                        .iter()
                        .find(|entry| entry.id == *id)
                        .map(|entry| (pack.id, *entry))
                });
                let Some((new_pack, entry)) = found else {
                    continue;
                };
                tx.execute(
                    "UPDATE objects SET pack_id = ?1, pack_offset = ?2, stored_len = ?3
                     WHERE id = ?4 AND pack_id = ?5",
                    params![
                        new_pack.0.as_slice(),
                        entry.offset as i64,
                        entry.stored_len,
                        id.as_bytes().as_slice(),
                        old_pack.0.as_slice(),
                    ],
                )?;
            }
        }

        // 6. Ref compare-and-swap; a conflict rolls everything back.
        let mut new_ref_version = None;
        let updates = request.ref_update.iter().map(|update| (update, true));
        let extra = request
            .extra_ref_updates
            .iter()
            .map(|update| (update, false));
        for (update, main) in updates.chain(extra) {
            match ref_cas(&tx, &crypto, update)? {
                Ok(version) => {
                    if main {
                        new_ref_version = Some(version);
                    }
                }
                Err(current) => {
                    // Everything rolls back; the sealed packs are kept for a
                    // retry, or deleted when the transaction ends.
                    tx.rollback()?;
                    return Ok(CommitOutcome::RefConflict { current });
                }
            }
        }

        for change in &request.meta {
            match change {
                MetaChange::ActiveSideRef {
                    of,
                    side: Some(side),
                } => {
                    tx.execute(
                        "INSERT OR REPLACE INTO meta(key, value) VALUES (?1, ?2)",
                        params![MetaChange::key(of), side.as_str().as_bytes()],
                    )?;
                }
                MetaChange::ActiveSideRef { of, side: None } => {
                    tx.execute("DELETE FROM meta WHERE key = ?1", [MetaChange::key(of)])?;
                }
            }
        }

        // 7. Stat cache rows and the checkout row.
        {
            let mut stat_row = tx.prepare_cached(
                "INSERT OR REPLACE INTO stat_cache(checkout, path, size, mtime_ns, ctime_ns, ino,
                   dev, perm, chunks, cached_at_ns)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            for row in &request.stat_cache {
                stat_row.execute(params![
                    row.checkout,
                    row.path,
                    row.size as i64,
                    row.mtime_ns,
                    row.ctime_ns,
                    row.ino as i64,
                    row.dev as i64,
                    row.perm,
                    join_ids(&row.chunks),
                    row.cached_at_ns
                ])?;
            }
        }
        if let Some(checkout) = &request.checkout {
            tx.execute(
                "INSERT OR REPLACE INTO checkouts(path, ref_name, created_at) VALUES (?1, ?2, ?3)",
                params![
                    checkout.path,
                    checkout.ref_name.as_str(),
                    checkout.created_at as i64
                ],
            )?;
        }

        // 8. COMMIT: synchronous = FULL fsyncs the WAL before returning.
        failpoint("commit.after_inserts_before_commit");
        tx.commit()?;
        failpoint("commit.after_commit_before_reply");
        self.sealed.clear();
        self.relocations.clear();
        Ok(CommitOutcome::Committed { new_ref_version })
    }

    /// Trees and snapshots appended in this transaction.
    fn new_tree_ids(&self) -> HashSet<ObjectId> {
        self.sealed
            .iter()
            .filter(|pack| pack.is_tree_pack)
            .flat_map(|pack| pack.entries.iter().map(|entry| entry.id))
            .collect()
    }
}

/// `Ok(new_version)`, or `Err(current state)` when the ref moved.
fn ref_cas(
    tx: &rusqlite::Transaction<'_>,
    crypto: &RepoCrypto,
    update: &RefUpdate,
) -> Result<Result<u64, Option<RefState>>> {
    let hidden = hidden_ref_name(&crypto.keys, &update.name);
    let current = tx
        .query_row(
            "SELECT version, fence, owner, sealed FROM refs WHERE hidden = ?1",
            [hidden.as_slice()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                ))
            },
        )
        .optional()?
        .map(|(version, fence, owner, sealed)| {
            open_ref_record(
                crypto,
                &hidden,
                Some(&update.name),
                version as u64,
                fence as u64,
                owner.as_deref(),
                &sealed,
            )
        })
        .transpose()?;

    let ownership = update.ownership.clone();
    let lease_expires = |ownership: &Ownership| {
        ownership
            .owner
            .is_some()
            .then(|| now_ms().saturating_add(ownership.lease_ms) as i64)
    };
    match (update.expect_version, current) {
        (None, None) => {
            let ownership = ownership.unwrap_or(Ownership {
                fence: 0,
                owner: None,
                owner_name: None,
                lease_ms: DEFAULT_LEASE_MS,
            });
            let state = RefState {
                name: update.name.clone(),
                snapshot: update.new_snapshot,
                version: 1,
                fence: ownership.fence,
                owner: ownership.owner.clone(),
                owner_name: ownership.owner_name.clone(),
                lease_ms: ownership.lease_ms,
            };
            tx.execute(
                "INSERT INTO refs(hidden, version, owner, fence, lease_expires_ms, sealed)
                 VALUES (?1, 1, ?2, ?3, ?4, ?5)",
                params![
                    hidden.as_slice(),
                    ownership.owner,
                    ownership.fence as i64,
                    lease_expires(&ownership),
                    seal_ref_record(crypto, &state)?
                ],
            )?;
            Ok(Ok(1))
        }
        (Some(expected), Some(current)) if current.version == expected => {
            let mut state = RefState {
                snapshot: update.new_snapshot,
                version: expected + 1,
                ..current
            };
            let changed = match &ownership {
                None => tx.execute(
                    "UPDATE refs SET version = version + 1, sealed = ?3
                     WHERE hidden = ?1 AND version = ?2",
                    params![
                        hidden.as_slice(),
                        expected as i64,
                        seal_ref_record(crypto, &state)?
                    ],
                )?,
                Some(ownership) => {
                    state.fence = ownership.fence;
                    state.owner = ownership.owner.clone();
                    state.owner_name = ownership.owner_name.clone();
                    state.lease_ms = ownership.lease_ms;
                    tx.execute(
                        "UPDATE refs SET version = version + 1, owner = ?3, fence = ?4,
                           lease_expires_ms = ?5, sealed = ?6
                         WHERE hidden = ?1 AND version = ?2",
                        params![
                            hidden.as_slice(),
                            expected as i64,
                            ownership.owner,
                            ownership.fence as i64,
                            lease_expires(ownership),
                            seal_ref_record(crypto, &state)?
                        ],
                    )?
                }
            };
            if changed == 1 {
                Ok(Ok(state.version))
            } else {
                Ok(Err(Some(state)))
            }
        }
        (_, current) => Ok(Err(current)),
    }
}

/// Debug builds: walk every tree written in this transaction and check
/// each id it points at is recorded. Trees from earlier commits already
/// satisfy the closure rule, so the walk stops at them.
fn check_new_trees_closed(
    tx: &rusqlite::Transaction<'_>,
    dirs: &StoreDirs,
    crypto: &Arc<RepoCrypto>,
    new_trees: &HashSet<ObjectId>,
    root: ObjectId,
) -> Result<()> {
    use tidepack_core::{Decode, Entry, Tree};

    let locate = |id: ObjectId| -> Result<Option<(PackId, PackEntry)>> {
        let row = tx
            .query_row(
                "SELECT pack_id, kind, pack_offset, stored_len FROM objects WHERE id = ?1",
                [id.as_bytes().as_slice()],
                |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, u8>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, u32>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((pack, kind, offset, stored_len)) = row else {
            return Ok(None);
        };
        let pack =
            PackId(pack.try_into().map_err(|_| {
                StoreError::corrupt(None, Some(id), "objects row has a bad pack id")
            })?);
        let entry = PackEntry {
            id,
            kind: ObjectKind::try_from(kind)?,
            offset: offset as u64,
            stored_len,
        };
        Ok(Some((pack, entry)))
    };

    let mut stack = vec![root];
    while let Some(tree_id) = stack.pop() {
        if !new_trees.contains(&tree_id) {
            continue;
        }
        let (pack, entry) = locate(tree_id)?.ok_or(StoreError::NotFound(tree_id))?;
        let reader = PackReader::open(&dirs.pack_path(&pack), crypto.clone())?;
        let tree = Tree::decode(&reader.read(&entry)?)?;
        for entry in tree.entries() {
            let children: &[ObjectId] = match entry {
                Entry::File { chunks, .. } => chunks,
                Entry::Symlink { .. } => &[],
                Entry::Dir { tree, .. } => {
                    stack.push(*tree);
                    std::slice::from_ref(tree)
                }
            };
            for child in children {
                if locate(*child)?.is_none() {
                    return Err(StoreError::NotFound(*child));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
