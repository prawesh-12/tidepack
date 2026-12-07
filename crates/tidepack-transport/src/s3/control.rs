//! The layout-2 control object. Its ETag is the serialization point for
//! publication, lease admission and retirement. Physical pack locations
//! are allocated once, even when the same pack ID is uploaded again.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use tidepack_store::storage::{pack_set_digest, ref_set_digest};

use super::*;

pub(super) const MAGIC: &[u8; 5] = b"TPCF\x02";
pub(super) const LIMIT: u64 = 64 * 1024 * 1024;
pub(super) type Token = [u8; 16];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    Write,
    Sweep,
    Recover,
}

pub(super) fn token() -> Result<Token> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| corrupt("randomness unavailable"))?;
    Ok(bytes)
}

#[derive(Serialize, Deserialize)]
pub(super) struct Control {
    pub(super) revision: Token,
    pub repo: Option<Repo>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Repo {
    pub id: String,
    pub incarnation: Token,
    pub sealed: Vec<u8>,
    pub keys: BTreeMap<String, Vec<u8>>,
    pub refs: BTreeMap<String, Ref>,
    pub packs: BTreeMap<String, Pack>,
    leases: BTreeMap<String, u64>,
    // Unpublished locations expire independently of the uploader's lifetime.
    staging: BTreeMap<String, u64>,
    garbage: BTreeSet<Token>,
    revoked: BTreeSet<Token>,
    deleting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<Timed>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Timed {
    Ref {
        hidden: String,
        sealed: Vec<u8>,
        before_ms: Option<u64>,
    },
    Lease {
        id: String,
        ttl_ms: u64,
        before_ms: Option<u64>,
    },
}

// Last-Modified is assigned by the service after it accepts the CAS. The
// record must remain readable if the publishing client never receives a reply.
const THIS_REVISION: u64 = u64::MAX;

#[derive(Serialize, Deserialize)]
pub(super) struct Ref {
    pub sealed: Vec<u8>,
    pub at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Pack {
    pub location: Token,
    pub size: u64,
    pub tree: bool,
    pub footer_offset: u64,
    pub footer_len: u64,
    mark: Option<u64>,
    pub tombstone: Option<u64>,
}

pub(super) struct PackCursor {
    generation: Token,
    after: PackId,
    etag: String,
    packs: Arc<BTreeMap<String, Pack>>,
}

impl Control {
    pub fn decode(bytes: &[u8], meta: &ObjectMeta) -> Result<Self> {
        let mut value: Self = serde_json::from_slice(
            bytes
                .strip_prefix(MAGIC)
                .ok_or_else(|| corrupt("wrong S3 layout"))?,
        )
        .map_err(|_| corrupt("invalid S3 control record"))?;
        if let Some(repo) = &mut value.repo {
            repo.resolve_time(last_modified_ms(meta));
        }
        Ok(value)
    }

    fn encode(&mut self, limit: u64) -> Result<Vec<u8>> {
        self.revision = token()?;
        let mut bytes = MAGIC.to_vec();
        serde_json::to_writer(&mut bytes, self)
            .map_err(|_| corrupt("cannot encode S3 control record"))?;
        if bytes.len() as u64 > limit {
            return Err(remote(
                ErrorCode::Limit,
                format!("S3 control record exceeds {} MiB", limit / (1024 * 1024)),
            ));
        }
        Ok(bytes)
    }
}

impl Repo {
    fn resolve_time(&mut self, at: u64) {
        for pack in self.packs.values_mut() {
            if pack.mark == Some(THIS_REVISION) {
                pack.mark = Some(at);
            }
            if pack.tombstone == Some(THIS_REVISION) {
                pack.tombstone = Some(at);
            }
        }
        for expiry in self.staging.values_mut() {
            if *expiry == THIS_REVISION {
                *expiry = at.saturating_add(tidepack_store::storage::MAX_LEASE_MS);
            }
        }
        match self.pending.take() {
            Some(Timed::Ref {
                hidden,
                sealed,
                before_ms,
            }) if before_ms.is_none_or(|deadline| at < deadline) => {
                self.refs.insert(hidden, Ref { at, sealed });
            }
            Some(Timed::Lease {
                id,
                ttl_ms,
                before_ms,
            }) if before_ms.is_none_or(|deadline| at < deadline) => {
                self.leases.insert(id, at.saturating_add(ttl_ms));
            }
            _ => {}
        }
    }

    pub fn pack(&self, id: &PackId) -> Result<&Pack> {
        self.packs
            .get(&id.to_string())
            .ok_or_else(|| not_found("a pack"))
    }

    fn refs_digest(&self) -> Result<[u8; 32]> {
        let mut hash = blake3::Hasher::new();
        for (key, row) in &self.refs {
            hash.update(&HiddenRef::from_str(key)?.0);
            hash.update(blake3::hash(&row.sealed).as_bytes());
        }
        Ok(*hash.finalize().as_bytes())
    }

    fn reap_staging(&mut self, now: u64) -> Result<()> {
        let dead: Vec<_> = self
            .staging
            .iter()
            .filter(|(_, until)| **until <= now || self.deleting)
            .map(|(id, _)| id.clone())
            .collect();
        for id in dead {
            self.staging.remove(&id);
            let mut bytes = [0; 16];
            hex::decode_to_slice(id, &mut bytes)
                .map_err(|_| corrupt("invalid staging location"))?;
            self.revoked.insert(bytes);
        }
        Ok(())
    }
}

impl S3Remote {
    pub(super) fn data_key(&self, generation: Token, location: Token) -> String {
        join_key(
            &self.prefix,
            &format!(
                "tidepack-v2/{}/data/{}.pack",
                hex::encode(generation),
                hex::encode(location)
            ),
        )
    }

    pub(super) async fn managed_page(
        &self,
        generation: Token,
        after: Option<PackId>,
    ) -> Result<PackPage> {
        use std::ops::Bound;
        let cached = lock(&self.pack_cursor)
            .take()
            .filter(|cursor| cursor.generation == generation && Some(cursor.after) == after);
        let mut snapshot = None;
        if let Some(cursor) = cached
            && self
                .head_object(&config_key(&self.prefix))
                .await?
                .is_some_and(|m| m.e_tag.as_ref() == Some(&cursor.etag))
        {
            snapshot = Some((cursor.packs, Some(cursor.etag)));
        }
        let (directory, etag) = match snapshot {
            Some(pair) => pair,
            None => {
                let (control, meta) = self.control(generation).await?;
                (
                    Arc::new(control.repo.ok_or(SyncError::NoRemoteRepo)?.packs),
                    meta.e_tag,
                )
            }
        };
        let lower = after.map_or(Bound::Unbounded, |id| Bound::Excluded(id.to_string()));
        let mut packs = Vec::new();
        for (name, p) in directory.range((lower, Bound::Unbounded)) {
            let id = PackId::from_str(name)?;
            if self.pack_present(generation, p).await? {
                packs.push(PackInfo {
                    id,
                    size: p.size,
                    is_tree: p.tree,
                });
                if packs.len() > LIST_PAGE {
                    break;
                }
            }
        }
        let more = packs.len() > LIST_PAGE;
        if more {
            packs.pop();
            if let (Some(last), Some(etag)) = (packs.last(), etag) {
                *lock(&self.pack_cursor) = Some(PackCursor {
                    generation,
                    after: last.id,
                    etag,
                    packs: directory,
                });
            }
        }
        Ok(PackPage { packs, more })
    }

    pub(super) async fn pack_present(&self, generation: Token, pack: &Pack) -> Result<bool> {
        match self
            .head_object(&self.data_key(generation, pack.location))
            .await?
        {
            None => Ok(false),
            Some(meta) if meta.size == pack.size => Ok(true),
            Some(_) => Err(corrupt("S3 pack size differs from the published directory")),
        }
    }

    async fn control_put(
        &self,
        control: &mut Control,
        previous: Option<&ObjectMeta>,
        limit: u64,
    ) -> Result<bool> {
        let mode = match previous {
            None => PutMode::Create,
            Some(meta) => PutMode::Update(update_version(meta)?),
        };
        let bytes = control.encode(limit)?;
        match self
            .store
            .put_opts(
                &ObjPath::from(config_key(&self.prefix)),
                bytes.into(),
                mode.into(),
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(
                object_store::Error::AlreadyExists { .. }
                | object_store::Error::Precondition { .. },
            ) => Ok(false),
            Err(e) => Err(store_failed(&e)),
        }
    }

    pub(super) async fn init_v2(
        &self,
        id: RepoId,
        sealed: Vec<u8>,
        keys: Vec<KeyFile>,
    ) -> Result<()> {
        let Layout::Missing(observed) = self.session()?.1 else {
            return Err(corrupt("the bucket already holds a repository here"));
        };
        let current = self.config_object().await?;
        match (&current, observed) {
            (None, None) => {}
            (Some((bytes, meta)), Some(revision)) if bytes.starts_with(MAGIC) => {
                let current = Control::decode(bytes, meta)?;
                if current.revision != revision || current.repo.is_some() {
                    return Err(corrupt("the S3 prefix changed since hello; reconnect"));
                }
            }
            _ => return Err(corrupt("the S3 prefix changed since hello; reconnect")),
        }
        let incarnation = token()?;
        let repo = Repo {
            incarnation,
            id: id.to_string(),
            sealed,
            keys: keys.into_iter().map(|k| (k.name, k.bytes)).collect(),
            refs: BTreeMap::new(),
            packs: BTreeMap::new(),
            leases: BTreeMap::new(),
            staging: BTreeMap::new(),
            garbage: BTreeSet::new(),
            revoked: BTreeSet::new(),
            deleting: false,
            pending: None,
        };
        let mut control = Control {
            revision: [0; 16],
            repo: Some(repo),
        };
        if !self
            .control_put(&mut control, current.as_ref().map(|(_, m)| m), LIMIT / 2)
            .await?
        {
            return Err(corrupt(
                "another initializer claimed the S3 prefix; reconnect",
            ));
        }
        *lock(&self.session) = Some((id, Layout::Managed(incarnation)));
        Ok(())
    }

    async fn control(&self, incarnation: Token) -> Result<(Control, ObjectMeta)> {
        let (bytes, meta) = self.config_object().await?.ok_or(SyncError::NoRemoteRepo)?;
        let control = Control::decode(&bytes, &meta)?;
        if control
            .repo
            .as_ref()
            .is_none_or(|r| r.incarnation != incarnation)
        {
            return Err(SyncError::NoRemoteRepo);
        }
        Ok((control, meta))
    }

    pub(super) async fn read_repo(&self, incarnation: Token) -> Result<Repo> {
        self.control(incarnation)
            .await?
            .0
            .repo
            .ok_or(SyncError::NoRemoteRepo)
    }

    // A closure can run again after a competing update. All external I/O must
    // therefore precede or follow it. Input timestamps are server observations.
    pub(super) async fn edit<T>(
        &self,
        id: Token,
        change: Change,
        mut f: impl FnMut(&mut Repo, u64) -> Result<T> + Send,
    ) -> Result<T> {
        for _ in 0..32 {
            let (mut control, meta) = self.control(id).await?;
            let repo = control.repo.as_mut().ok_or(SyncError::NoRemoteRepo)?;
            if repo.deleting && change != Change::Recover {
                return Err(corrupt("S3 teardown in progress; retry teardown"));
            }
            let out = f(repo, last_modified_ms(&meta))?;
            let limit = if change == Change::Write {
                LIMIT / 2
            } else {
                LIMIT
            };
            if self.control_put(&mut control, Some(&meta), limit).await? {
                return Ok(out);
            }
        }
        Err(corrupt("concurrent S3 updates; retry the operation"))
    }

    async fn now(&self, generation: Token) -> Result<u64> {
        // A successful conditional control write gets a server timestamp.
        // A later concurrent update observed by HEAD is also a valid sample.
        self.edit(generation, Change::Recover, |_, _| Ok(()))
            .await?;
        self.head_object(&config_key(&self.prefix))
            .await?
            .map(|meta| last_modified_ms(&meta))
            .filter(|now| *now != 0)
            .ok_or_else(|| corrupt("cannot read the S3 clock; retry the operation"))
    }

    pub(super) async fn put_managed_pack(
        &self,
        generation: Token,
        id: PackId,
        bytes: Vec<u8>,
        tree: bool,
        footer_offset: u64,
        footer_len: u64,
    ) -> Result<()> {
        let known = self.read_repo(generation).await?;
        if known.deleting {
            return Err(corrupt("S3 teardown in progress; retry teardown"));
        }
        let seen = known.packs.get(&id.to_string());
        if let Some(pack) = seen
            && pack.tombstone.is_none()
            && self.pack_present(generation, pack).await?
        {
            return Ok(());
        }
        let replace = seen.map(|p| p.location);
        let location = token()?;
        let key = self.data_key(generation, location);
        let staging_id = hex::encode(location);
        self.edit(generation, Change::Write, |repo, _| {
            repo.staging.insert(staging_id.clone(), THIS_REVISION);
            Ok(())
        })
        .await?;
        let size = bytes.len() as u64;
        // A revoker may have written an empty fence here while this client
        // was suspended. A conditional create cannot overwrite that fence.
        self.store
            .put_opts(&ObjPath::from(key), bytes.into(), PutMode::Create.into())
            .await
            .map_err(|e| store_failed(&e))?;
        self.edit(generation, Change::Write, |repo, _| {
            if repo.staging.remove(&staging_id).is_none() {
                return Err(corrupt("staged upload expired; retry the upload"));
            }
            if let Some(existing) = repo.packs.get(&id.to_string())
                && existing.tombstone.is_none()
                && Some(existing.location) != replace
            {
                repo.garbage.insert(location);
            } else {
                let old = repo.packs.insert(
                    id.to_string(),
                    Pack {
                        location,
                        size,
                        tree,
                        footer_offset,
                        footer_len,
                        mark: None,
                        tombstone: None,
                    },
                );
                if let Some(old) = old {
                    repo.garbage.insert(old.location);
                }
            }
            Ok(())
        })
        .await
    }

    pub(super) async fn managed_mark(
        &self,
        generation: Token,
        ids: &[PackId],
    ) -> Result<Vec<(PackId, u64)>> {
        self.edit(generation, Change::Recover, |repo, _| {
            for id in ids {
                if let Some(p) = repo.packs.get_mut(&id.to_string()) {
                    p.mark.get_or_insert(THIS_REVISION);
                }
            }
            Ok(())
        })
        .await?;
        self.managed_marks(generation, ids).await
    }

    pub(super) async fn managed_marks(
        &self,
        generation: Token,
        ids: &[PackId],
    ) -> Result<Vec<(PackId, u64)>> {
        let repo = self.read_repo(generation).await?;
        Ok(ids
            .iter()
            .filter_map(|id| repo.packs.get(&id.to_string())?.mark.map(|m| (*id, m)))
            .collect())
    }

    pub(super) async fn managed_refs_digest(&self, generation: Token) -> Result<[u8; 32]> {
        self.read_repo(generation).await?.refs_digest()
    }

    pub(super) async fn managed_sweep(
        &self,
        generation: Token,
        ids: &[PackId],
        grace: u64,
        expected: &[u8; 32],
    ) -> Result<tidepack_store::storage::GcSweepOutcome> {
        let grace = tidepack_store::storage::remote_grace_ms(grace);
        let now = self.now(generation).await?;
        let result = self
            .edit(generation, Change::Sweep, |repo, _| {
                let refs = self.open_managed_refs(repo)?;
                let mut deleted = Vec::new();
                let mut kept = Vec::new();
                repo.leases.retain(|_, end| *end > now);
                let busy = !repo.leases.is_empty();
                let moved = ref_set_digest(&refs) != *expected;
                repo.reap_staging(now)?;
                for id in ids {
                    let key = id.to_string();
                    let reason = match repo.packs.get_mut(&key) {
                        None => "not found",
                        Some(_) if moved => "refs changed",
                        Some(p) if p.mark.is_none() => "not marked",
                        Some(p) if now.saturating_sub(p.mark.unwrap_or(now)) < grace => "grace",
                        Some(_) if busy => "lease",
                        Some(p) if p.tombstone.is_none() => {
                            p.tombstone = Some(THIS_REVISION);
                            "tombstoned"
                        }
                        Some(p) if now.saturating_sub(p.tombstone.unwrap_or(now)) < grace => {
                            "tombstoned"
                        }
                        Some(p) => {
                            repo.garbage.insert(p.location);
                            repo.packs.remove(&key);
                            deleted.push(*id);
                            continue;
                        }
                    };
                    kept.push((*id, reason.to_owned()));
                }
                Ok((deleted, kept))
            })
            .await?;
        self.drain_garbage(generation).await?;
        Ok(result)
    }

    async fn drain_garbage(&self, generation: Token) -> Result<()> {
        let repo = self.read_repo(generation).await?;
        if repo.garbage.is_empty() && repo.revoked.is_empty() {
            return Ok(());
        }
        for location in &repo.garbage {
            self.delete_object(&self.data_key(generation, *location))
                .await?;
        }
        for location in &repo.revoked {
            self.store
                .put(
                    &ObjPath::from(self.data_key(generation, *location)),
                    Vec::<u8>::new().into(),
                )
                .await
                .map_err(|e| store_failed(&e))?;
        }
        self.edit(generation, Change::Recover, |r, _| {
            r.garbage.retain(|x| !repo.garbage.contains(x));
            r.revoked.retain(|x| !repo.revoked.contains(x));
            Ok(())
        })
        .await
    }

    pub(super) async fn managed_drop(
        &self,
        generation: Token,
        packs: &[u8; 32],
        grace: u64,
        refs: &[u8; 32],
    ) -> Result<tidepack_store::storage::GcSweepOutcome> {
        let grace = tidepack_store::storage::remote_grace_ms(grace);
        let now = self.now(generation).await?;
        let result = self
            .edit(generation, Change::Recover, |repo, _| {
                if repo.deleting {
                    return Ok((Vec::new(), Vec::new()));
                }
                let ids = repo
                    .packs
                    .keys()
                    .map(|s| PackId::from_str(s))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if repo.refs_digest()? != *refs || pack_set_digest(&ids) != *packs {
                    return Err(corrupt("S3 refs or packs changed; retry teardown"));
                }
                repo.leases.retain(|_, end| *end > now);
                let busy = !repo.leases.is_empty();
                let mut kept = Vec::new();
                for id in &ids {
                    let pack = repo.pack(id)?;
                    if let Some(reason) = match pack.mark {
                        None => Some("not marked"),
                        Some(at) if now.saturating_sub(at) < grace => Some("grace"),
                        _ if busy => Some("lease"),
                        _ => None,
                    } {
                        kept.push((*id, reason.to_owned()));
                    }
                }
                if !kept.is_empty() {
                    return Ok((Vec::new(), kept));
                }
                if busy {
                    return Err(corrupt("an upload lease is active; retry teardown"));
                }
                repo.deleting = true;
                repo.refs.clear();
                repo.reap_staging(now)?;
                repo.garbage.extend(
                    std::mem::take(&mut repo.packs)
                        .into_values()
                        .map(|p| p.location),
                );
                Ok((ids, Vec::new()))
            })
            .await?;
        if !result.1.is_empty() {
            return Ok(result);
        }
        self.drain_garbage(generation).await?;
        let (mut ctrl, meta) = self.control(generation).await?;
        ctrl.repo = None;
        if !self.control_put(&mut ctrl, Some(&meta), LIMIT).await? {
            return Err(corrupt("concurrent S3 teardown; reconnect and retry"));
        }
        Ok(result)
    }

    pub(super) async fn managed_lease(
        &self,
        generation: Token,
        lease: Option<&Lease>,
        ttl: u64,
    ) -> Result<Lease> {
        let id = match lease {
            Some(lease) => lease.id.clone(),
            None => hex::encode(token()?),
        };
        let now = self.now(generation).await?;
        self.edit(generation, Change::Write, |repo, observed| {
            let now = now.max(observed);
            repo.leases.retain(|_, end| *end > now);
            let before_ms = if lease.is_some() {
                Some(*repo.leases.get(&id).ok_or(SyncError::LeaseLost)?)
            } else {
                None
            };
            repo.pending = Some(Timed::Lease {
                id: id.clone(),
                ttl_ms: ttl,
                before_ms,
            });
            Ok(())
        })
        .await?;
        let (control, meta) = self.control(generation).await?;
        let repo = control.repo.ok_or(SyncError::NoRemoteRepo)?;
        let expires_ms = repo
            .leases
            .get(&id)
            .copied()
            .filter(|end| *end > last_modified_ms(&meta))
            .ok_or(SyncError::LeaseLost)?;
        Ok(Lease { id, expires_ms })
    }

    pub(super) async fn managed_release(&self, generation: Token, lease: &Lease) -> Result<()> {
        self.edit(generation, Change::Recover, |repo, _| {
            repo.leases.remove(&lease.id);
            Ok(())
        })
        .await
    }

    pub(super) fn open_managed_refs(&self, repo: &Repo) -> Result<Vec<RemoteRef>> {
        repo.refs
            .iter()
            .map(|(hidden, r)| {
                self.open_row(HiddenRef::from_str(hidden)?, r.sealed.clone(), r.at)
                    .map(|(row, _)| row)
            })
            .collect()
    }

    pub(super) async fn managed_cas(
        &self,
        generation: Token,
        req: &CasRequest,
    ) -> Result<CasOutcome> {
        let now = self.now(generation).await?;
        let required = lock(&self.acquired).clone();
        let outcome = self
            .edit(generation, Change::Write, |repo, observed| {
                let now = now.max(observed);
                let mut before_ms: Option<u64> = None;
                for id in &required {
                    let until = *repo
                        .leases
                        .get(id)
                        .filter(|until| **until > now)
                        .ok_or(SyncError::LeaseLost)?;
                    before_ms = Some(before_ms.map_or(until, |prior| prior.min(until)));
                }
                let key = req.hidden.to_string();
                let current = repo
                    .refs
                    .get(&key)
                    .map(|r| self.open_row(req.hidden, r.sealed.clone(), r.at))
                    .transpose()?;
                let outcome =
                    self.cas_decision(req, current.as_ref().map(|(row, state)| (row, state)), now)?;
                if matches!(outcome, CasOutcome::Ok { .. }) {
                    repo.pending = Some(Timed::Ref {
                        hidden: key,
                        sealed: req.new_sealed.clone(),
                        before_ms,
                    });
                }
                Ok(outcome)
            })
            .await?;
        if matches!(outcome, CasOutcome::Ok { .. }) {
            let (control, meta) = self.control(generation).await?;
            let repo = control.repo.ok_or(SyncError::NoRemoteRepo)?;
            let current = repo.refs.get(&req.hidden.to_string());
            if current.is_none_or(|r| r.sealed != req.new_sealed) {
                let at = last_modified_ms(&meta);
                let expired = required
                    .iter()
                    .any(|id| repo.leases.get(id).is_none_or(|end| *end <= at));
                let version = current
                    .map(|r| self.open_row(req.hidden, r.sealed.clone(), r.at))
                    .transpose()?
                    .map(|(row, _)| row.version);
                if expired && version == req.expect_version {
                    return Err(SyncError::LeaseLost);
                }
                return Err(corrupt(
                    "S3 ref changed before publication could be confirmed; inspect the remote ref",
                ));
            }
        }
        Ok(outcome)
    }
}

pub(super) fn update_version(meta: &ObjectMeta) -> Result<UpdateVersion> {
    if meta.e_tag.is_none() && meta.version.is_none() {
        return Err(corrupt("S3 does not support conditional updates"));
    }
    Ok(UpdateVersion {
        e_tag: meta.e_tag.clone(),
        version: meta.version.clone(),
    })
}
