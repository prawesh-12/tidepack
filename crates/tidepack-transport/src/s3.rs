//! `S3Remote`: a bucket as untrusted storage, with no server process.
//! Packs and their `.idx` files are create-only, refs move by conditional
//! writes, and a pack counts as present only when its `.idx` exists. The
//! bucket layout is pinned in `docs/formats/s3-layout.md`.
//!
//! There is no server here to enforce the ref rules, so they run in this
//! process, which holds the repository keys on behalf of the client: the
//! sealed records it opens are the client's own, and the bucket still only
//! ever sees sealed bytes.

use std::collections::HashMap;
use std::io::Cursor;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::StreamExt;
use object_store::aws::{AmazonS3Builder, S3ConditionalPut};
use object_store::path::Path as ObjPath;
use object_store::{
    DynObjectStore, GetOptions, ObjectMeta, ObjectStore, ObjectStoreExt, PutMode, PutPayload,
    UpdateVersion,
};
use tidepack_store::storage::{LIST_PAGE, MAX_IDS, MAX_PACK_LEN, MAX_RANGE_BYTES, MAX_RANGES};
use tidepack_store::{
    CasOutcome, CasRequest, HiddenRef, KeyFile, Lease, OwnerChange, PackId, PackInfo, RefState,
    RemoteRef, RepoCrypto, RepoId, check_pack_structure, open_ref_record_body,
};

use crate::error::{Result, SyncError};
use crate::proto::ErrorCode;
use crate::remote::{PROTOCOL, PackPage, Remote, RemoteInfo};
use crate::url::RemoteUrl;

/// The config object's magic: `TPCF || version || repo id || sealed config`.
const CONFIG_MAGIC: &[u8; 4] = b"TPCF";
const CONFIG_VERSION: u8 = 1;
/// Range reads merge runs whose gap is under this many bytes.
pub(crate) const MERGE_GAP: u64 = 1024 * 1024;
/// A merged run is never longer than this.
const MAX_RUN: u64 = MAX_RANGE_BYTES;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn corrupt(message: impl Into<String>) -> SyncError {
    remote(ErrorCode::Internal, message)
}

fn remote(code: ErrorCode, message: impl Into<String>) -> SyncError {
    SyncError::Remote {
        code,
        message: message.into(),
    }
}

fn not_found(what: &str) -> SyncError {
    remote(ErrorCode::NotFound, format!("{what} is not in the bucket"))
}

/// Wrap an object-store failure without ever carrying request details
/// (which can include signed headers) further than a category.
fn store_failed(error: &object_store::Error) -> SyncError {
    match error {
        object_store::Error::NotFound { .. } => remote(ErrorCode::NotFound, "not in the bucket"),
        object_store::Error::AlreadyExists { .. } | object_store::Error::Precondition { .. } => {
            remote(ErrorCode::Internal, "the object changed meanwhile")
        }
        object_store::Error::PermissionDenied { .. } => {
            remote(ErrorCode::Internal, "the bucket refused access")
        }
        _ => remote(ErrorCode::Internal, "the bucket request failed"),
    }
}

/// Whether a plain-HTTP endpoint may be used: only with the environment
/// opt-in and a loopback host (a local test server).
pub(crate) fn endpoint_allowed(endpoint: Option<&str>, allow_http: bool) -> Result<bool> {
    let Some(endpoint) = endpoint else {
        return Ok(false);
    };
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return Ok(false);
    };
    let host = rest.split('/').next().unwrap_or_default();
    let host = host.rsplit('@').next().unwrap_or(host);
    let host = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(v6),
        None => host.split(':').next().unwrap_or(host),
    };
    let loopback = host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if allow_http && loopback {
        return Ok(true);
    }
    Err(SyncError::BadUrl(
        "refusing a plain-HTTP object storage endpoint: credentials and sealed \
         records would travel unencrypted. Use https://, or for a local test \
         server set TIDEPACK_ALLOW_HTTP=1 with a loopback endpoint"
            .to_owned(),
    ))
}

/// The endpoint the environment names, if any.
fn endpoint_from_env() -> Option<String> {
    for name in ["AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL", "AWS_ENDPOINT"] {
        if let Ok(value) = std::env::var(name)
            && !value.trim().is_empty()
        {
            return Some(value);
        }
    }
    None
}

/// Join a prefix and the rest of a key.
fn join_key(prefix: &str, rest: &str) -> String {
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        rest.to_owned()
    } else {
        format!("{prefix}/{rest}")
    }
}

fn config_key(prefix: &str) -> String {
    join_key(prefix, "config")
}

fn pack_key(prefix: &str, id: &PackId) -> String {
    let text = id.to_string();
    join_key(prefix, &format!("packs/{}/{}.pack", &text[..2], text))
}

fn idx_key(prefix: &str, id: &PackId) -> String {
    join_key(prefix, &format!("index/{}.idx", id))
}

fn ref_key(prefix: &str, hidden: &HiddenRef) -> String {
    join_key(prefix, &format!("refs/{}.ref", hidden))
}

fn lease_key(prefix: &str, id: &str) -> String {
    join_key(prefix, &format!("leases/{}.json", id))
}

/// A gc tombstone for one pack: written by the sweep's first pass,
/// removed with the pack by a later one. A push that finds a tombstone
/// for a pack treats the pack as absent (see `has_packs`), so the
/// listing-to-delete window cannot be turned into a dangling
/// reference: any push that might have counted the pack present
/// re-checks tombstones before committing.
fn tombstone_key(prefix: &str, pack: &PackId) -> String {
    join_key(prefix, &format!("gc/tombstones/{pack}.json"))
}

fn parse_config(bytes: &[u8]) -> Result<(RepoId, Vec<u8>)> {
    let bad = || SyncError::corrupt("the bucket's config object is bad");
    if bytes.len() < 4 + 1 + 16 || &bytes[..4] != CONFIG_MAGIC || bytes[4] != CONFIG_VERSION {
        return Err(bad());
    }
    let mut repo = [0u8; 16];
    repo.copy_from_slice(&bytes[5..21]);
    Ok((RepoId::from_bytes(repo), bytes[21..].to_vec()))
}

fn last_modified_ms(meta: &ObjectMeta) -> u64 {
    u64::try_from(meta.last_modified.timestamp_millis()).unwrap_or(0)
}

/// One S3-compatible bucket and prefix, as a remote.
pub struct S3Remote {
    store: Arc<dyn ObjectStore>,
    prefix: String,
    crypto: Option<Arc<RepoCrypto>>,
    session: Mutex<Option<RepoId>>,
    pack_cache: Mutex<HashMap<PackId, PackInfo>>,
}

impl std::fmt::Debug for S3Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Remote")
            .field("prefix", &self.prefix)
            .finish_non_exhaustive()
    }
}

impl S3Remote {
    /// A remote over an existing object store (tests, and embedding).
    pub fn from_store(
        store: Arc<dyn ObjectStore>,
        prefix: impl Into<String>,
        crypto: Option<Arc<RepoCrypto>>,
    ) -> Self {
        Self {
            store,
            prefix: prefix.into().trim_end_matches('/').to_owned(),
            crypto,
            session: Mutex::new(None),
            pack_cache: Mutex::new(HashMap::new()),
        }
    }

    /// A remote over the bucket the URL names, configured from the usual
    /// `AWS_*` environment. Refuses plain-HTTP endpoints (see
    /// [`endpoint_allowed`]).
    pub fn from_url(url: &RemoteUrl, crypto: Option<Arc<RepoCrypto>>) -> Result<Self> {
        let RemoteUrl::S3 { bucket, prefix } = url else {
            return Err(SyncError::BadUrl(format!("{url} is not an s3:// URL")));
        };
        let endpoint = endpoint_from_env();
        let allow_http = std::env::var("TIDEPACK_ALLOW_HTTP").is_ok_and(|v| v == "1");
        let http_ok = endpoint_allowed(endpoint.as_deref(), allow_http)?;
        let mut builder = AmazonS3Builder::from_env()
            .with_bucket_name(bucket.clone())
            .with_conditional_put(S3ConditionalPut::ETagMatch);
        if http_ok {
            builder = builder.with_allow_http(true);
        }
        let store: Arc<dyn ObjectStore> = Arc::new(
            builder
                .build()
                .map_err(|_| SyncError::BadUrl("the bucket settings are not usable".to_owned()))?,
        );
        Ok(Self::from_store(store, prefix.clone(), crypto))
    }

    /// The object store under this remote.
    pub fn object_store(&self) -> &Arc<DynObjectStore> {
        &self.store
    }

    /// The bucket prefix keys live under (empty for the bucket root).
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The repository id recorded in this prefix's config object, when
    /// one is there. This is how a client that knows only the bucket URL
    /// (a `resume --from s3://…` on a fresh machine) learns which
    /// repository the bucket holds, before any hello.
    pub async fn repo_id_at_prefix(&self) -> Result<Option<RepoId>> {
        match self
            .get_object_capped(
                &config_key(&self.prefix),
                tidepack_store::storage::MAX_SMALL_BLOB as u64,
            )
            .await?
        {
            Some((bytes, _)) => Ok(Some(parse_config(&bytes)?.0)),
            None => Ok(None),
        }
    }

    fn said_hello(&self) -> Result<RepoId> {
        lock(&self.session).ok_or_else(|| SyncError::corrupt("say hello to the bucket first"))
    }

    fn keys(&self) -> Result<&Arc<RepoCrypto>> {
        self.crypto.as_ref().ok_or_else(|| {
            SyncError::corrupt(
                "this bucket connection has no repository keys; refs are read \
                 and moved by a client that holds them",
            )
        })
    }

    async fn get_object(&self, key: &str) -> Result<Option<(Vec<u8>, ObjectMeta)>> {
        let path = ObjPath::from(key);
        match self.store.get(&path).await {
            Ok(result) => {
                let meta = result.meta.clone();
                let bytes = result
                    .bytes()
                    .await
                    .map_err(|error| store_failed(&error))?
                    .to_vec();
                Ok(Some((bytes, meta)))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(store_failed(&error)),
        }
    }

    /// `get_object` with the size checked from HEAD before any bytes
    /// are loaded: a hostile or corrupted bucket must not be able to
    /// force an unbounded allocation. `max` is in bytes.
    async fn get_object_capped(
        &self,
        key: &str,
        max: u64,
    ) -> Result<Option<(Vec<u8>, ObjectMeta)>> {
        let Some(meta) = self.head_object(key).await? else {
            return Ok(None);
        };
        if meta.size > max {
            return Err(SyncError::corrupt(format!(
                "object {key} is {} bytes, over the {max} byte limit",
                meta.size
            )));
        }
        self.get_object(key).await
    }

    async fn head_object(&self, key: &str) -> Result<Option<ObjectMeta>> {
        let path = ObjPath::from(key);
        match self.store.head(&path).await {
            Ok(meta) => Ok(Some(meta)),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(error) => Err(store_failed(&error)),
        }
    }

    /// Create-only write. `Ok(true)` when this write landed it, `Ok(false)`
    /// when something was already there.
    async fn put_create(&self, key: &str, bytes: &[u8]) -> Result<bool> {
        let path = ObjPath::from(key);
        match self
            .store
            .put_opts(
                &path,
                PutPayload::from(bytes.to_vec()),
                PutMode::Create.into(),
            )
            .await
        {
            Ok(_) => Ok(true),
            Err(object_store::Error::AlreadyExists { .. }) => Ok(false),
            Err(error) => Err(store_failed(&error)),
        }
    }

    async fn put_overwrite(&self, key: &str, bytes: &[u8]) -> Result<ObjectMeta> {
        let path = ObjPath::from(key);
        let result = self
            .store
            .put(&path, PutPayload::from(bytes.to_vec()))
            .await
            .map_err(|error| store_failed(&error))?;
        let _ = result;
        self.head_object(key)
            .await?
            .ok_or_else(|| corrupt("a written object cannot be read back"))
    }

    async fn delete_object(&self, key: &str) -> Result<()> {
        let path = ObjPath::from(key);
        match self.store.delete(&path).await {
            Ok(()) => Ok(()),
            Err(object_store::Error::NotFound { .. }) => Ok(()),
            Err(error) => Err(store_failed(&error)),
        }
    }

    async fn list_prefix(&self, rest_prefix: &str) -> Result<Vec<ObjectMeta>> {
        let key = join_key(&self.prefix, rest_prefix);
        let path = ObjPath::from(key);
        let mut stream = self.store.list(Some(&path));
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.push(item.map_err(|error| store_failed(&error))?);
            if out.len() > 1_000_000 {
                return Err(SyncError::corrupt(
                    "the bucket listing is over a million objects",
                ));
            }
        }
        Ok(out)
    }

    /// What the server's clock says now, by writing and reading a probe
    /// lease object. Falls back to `fallback_ms` when the probe fails, which
    /// keeps a lease looking live longer (the safe direction).
    /// Start times of the upload leases active at `probe_now`
    /// (server clock): a lease object's last-modified time is its
    /// creation time.
    async fn active_lease_starts(&self, probe_now: u64) -> Result<Vec<u64>> {
        let mut starts = Vec::new();
        let mut expired: Vec<String> = Vec::new();
        for meta in self.list_prefix("leases/").await? {
            let name = meta.location.filename().unwrap_or_default();
            if !name.ends_with(".json") || name.starts_with(".probe-") {
                continue;
            }
            let created = last_modified_ms(&meta);
            let ttl_ms = match self
                .get_object_capped(
                    meta.location.as_ref(),
                    tidepack_store::storage::MAX_SMALL_BLOB as u64,
                )
                .await?
            {
                Some((bytes, _)) => serde_json::from_slice::<serde_json::Value>(&bytes)
                    .ok()
                    .and_then(|value| value.get("ttl_ms").and_then(|v| v.as_u64()))
                    .unwrap_or(0),
                None => 0,
            };
            if created.saturating_add(ttl_ms) > probe_now {
                starts.push(created);
            } else if let Some(id) = name.strip_suffix(".json") {
                // Expired leases of crashed pushes are otherwise never
                // cleaned up, and every sweep re-reads every lease
                // object. Delete best-effort; a failure only leaves
                // the object for the next sweep.
                expired.push(id.to_owned());
            }
        }
        for id in expired {
            let _ = self.delete_object(&lease_key(&self.prefix, &id)).await;
        }
        Ok(starts)
    }

    async fn server_now_ms(&self, fallback_ms: u64) -> u64 {
        let mut random = [0u8; 8];
        if getrandom::fill(&mut random).is_err() {
            return fallback_ms;
        }
        let id = format!(".probe-{}", hex::encode(random));
        let key = lease_key(&self.prefix, &id);
        let probed = async {
            let meta = self.put_overwrite(&key, b"{}").await?;
            let at = last_modified_ms(&meta);
            let _ = self.delete_object(&key).await;
            Result::<u64>::Ok(at)
        }
        .await;
        probed.unwrap_or(fallback_ms)
    }

    /// One ref object, opened: its remote row, the sealed state, and meta.
    async fn read_ref_object(
        &self,
        hidden: &HiddenRef,
    ) -> Result<Option<(RemoteRef, RefState, ObjectMeta)>> {
        let key = ref_key(&self.prefix, hidden);
        let Some((bytes, meta)) = self
            .get_object_capped(&key, tidepack_store::storage::MAX_SMALL_BLOB as u64)
            .await?
        else {
            return Ok(None);
        };
        if bytes.len() > tidepack_store::storage::MAX_SMALL_BLOB {
            return Err(SyncError::corrupt("a ref object in the bucket is too long"));
        }
        let state = open_ref_record_body(self.keys()?, &hidden.0, &bytes).map_err(|error| {
            SyncError::RemoteTampered {
                name: format!("{}…", &hidden.to_string()[..12]),
                reason: match error {
                    tidepack_store::StoreError::Corrupt { reason, .. } => reason,
                    other => other.to_string(),
                },
            }
        })?;
        let lease_expires_ms = state
            .owner
            .as_ref()
            .map(|_| last_modified_ms(&meta).saturating_add(state.lease_ms));
        let row = RemoteRef {
            hidden: *hidden,
            version: state.version,
            fence: state.fence,
            owner: state.owner.clone(),
            lease_expires_ms,
            sealed: bytes,
        };
        Ok(Some((row, state, meta)))
    }

    async fn pack_info(&self, id: &PackId) -> Result<Option<PackInfo>> {
        if let Some(info) = lock(&self.pack_cache).get(id) {
            return Ok(Some(*info));
        }
        let key = pack_key(&self.prefix, id);
        let Some(meta) = self.head_object(&key).await? else {
            return Ok(None);
        };
        let path = ObjPath::from(key);
        let header = self
            .store
            .get_range(&path, 0..8)
            .await
            .map_err(|error| store_failed(&error))?;
        if header.len() != 8 {
            return Err(SyncError::corrupt("a pack in the bucket is too short"));
        }
        let info = PackInfo {
            id: *id,
            size: meta.size,
            is_tree: header[5] & 2 != 0,
        };
        lock(&self.pack_cache).insert(*id, info);
        Ok(Some(info))
    }
}

#[async_trait::async_trait]
impl Remote for S3Remote {
    async fn hello(&self, repo_id: RepoId) -> Result<RemoteInfo> {
        *lock(&self.session) = Some(repo_id);
        let key = config_key(&self.prefix);
        let exists = match self.head_object(&key).await? {
            None => false,
            Some(_) => {
                let (bytes, _) = self
                    .get_object_capped(&key, tidepack_store::storage::MAX_SMALL_BLOB as u64)
                    .await?
                    .ok_or_else(|| corrupt("the config object vanished"))?;
                let (found, _) = parse_config(&bytes)?;
                if found != repo_id {
                    return Err(remote(
                        ErrorCode::RepoMismatch,
                        "the bucket holds a different repository under this prefix",
                    ));
                }
                true
            }
        };
        Ok(RemoteInfo {
            protocol: PROTOCOL,
            tool_version: tidepack_store::tool_version(),
            exists,
            machine_id: None,
        })
    }

    async fn init_repo(
        &self,
        repo_id: RepoId,
        sealed_config: Vec<u8>,
        key_files: Vec<KeyFile>,
    ) -> Result<()> {
        let said = self.said_hello()?;
        if said != repo_id {
            return Err(remote(
                ErrorCode::RepoMismatch,
                "hello named another repository",
            ));
        }
        if sealed_config.len() > tidepack_store::storage::MAX_SMALL_BLOB {
            return Err(remote(ErrorCode::Limit, "sealed config is over 64 KiB"));
        }
        if key_files.is_empty() || key_files.len() > 64 {
            return Err(remote(
                ErrorCode::Limit,
                "a repository needs 1 to 64 key files",
            ));
        }
        for key_file in &key_files {
            key_file
                .check()
                .map_err(|error| corrupt(error.to_string()))?;
        }
        let mut config = Vec::with_capacity(21 + sealed_config.len());
        config.extend_from_slice(CONFIG_MAGIC);
        config.push(CONFIG_VERSION);
        config.extend_from_slice(repo_id.as_bytes());
        config.extend_from_slice(&sealed_config);
        if !self.put_create(&config_key(&self.prefix), &config).await? {
            return Err(corrupt("the bucket already holds a repository here"));
        }
        for key_file in &key_files {
            let key = join_key(&self.prefix, &format!("keys/{}", key_file.name));
            self.put_create(&key, &key_file.bytes).await?;
        }
        Ok(())
    }

    async fn sealed_config(&self) -> Result<Vec<u8>> {
        self.said_hello()?;
        let key = config_key(&self.prefix);
        let (bytes, _) = self
            .get_object_capped(&key, tidepack_store::storage::MAX_SMALL_BLOB as u64)
            .await?
            .ok_or_else(|| not_found("the repository config"))?;
        Ok(parse_config(&bytes)?.1)
    }

    async fn key_files(&self) -> Result<Vec<KeyFile>> {
        self.said_hello()?;
        let mut files = Vec::new();
        for meta in self.list_prefix("keys/").await? {
            let name = meta.location.filename().unwrap_or_default().to_owned();
            if name.len() != 20 || !name.ends_with(".age") || name.starts_with('.') {
                continue;
            }
            let key = join_key(&self.prefix, &format!("keys/{name}"));
            let Some((bytes, _)) = self
                .get_object_capped(&key, tidepack_store::storage::MAX_SMALL_BLOB as u64)
                .await?
            else {
                continue;
            };
            files.push(KeyFile { name, bytes });
        }
        files.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(files)
    }

    async fn put_key_file(&self, key_file: KeyFile) -> Result<()> {
        self.said_hello()?;
        key_file
            .check()
            .map_err(|error| corrupt(error.to_string()))?;
        let key = join_key(&self.prefix, &format!("keys/{}", key_file.name));
        self.put_create(&key, &key_file.bytes).await?;
        Ok(())
    }

    async fn list_packs(&self, after: Option<PackId>) -> Result<PackPage> {
        self.said_hello()?;
        let mut ids: Vec<PackId> = Vec::new();
        for meta in self.list_prefix("index/").await? {
            let name = meta.location.filename().unwrap_or_default();
            let Some(hex) = name.strip_suffix(".idx") else {
                continue;
            };
            if let Ok(id) = PackId::from_str(hex) {
                ids.push(id);
            }
        }
        ids.sort();
        ids.dedup();
        let after_bytes = after.map(|id| id.0);
        let mut page_ids: Vec<PackId> = ids
            .into_iter()
            .filter(|id| after_bytes.is_none_or(|after| id.0 > after))
            .take(LIST_PAGE + 1)
            .collect();
        let more = page_ids.len() > LIST_PAGE;
        page_ids.truncate(LIST_PAGE);
        let mut packs = Vec::with_capacity(page_ids.len());
        for id in &page_ids {
            if let Some(info) = self.pack_info(id).await? {
                packs.push(info);
            }
        }
        Ok(PackPage { packs, more })
    }

    async fn has_packs(&self, ids: &[PackId]) -> Result<Vec<bool>> {
        self.said_hello()?;
        if ids.len() > MAX_IDS {
            return Err(remote(ErrorCode::Limit, "too many pack ids in one request"));
        }
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            // A tombstoned pack counts as absent even though its index
            // still exists: gc has decided to delete it, and a push
            // must upload its objects again rather than reference it.
            let present = self
                .head_object(&idx_key(&self.prefix, id))
                .await?
                .is_some()
                && self
                    .head_object(&tombstone_key(&self.prefix, id))
                    .await?
                    .is_none();
            out.push(present);
        }
        Ok(out)
    }

    async fn put_pack(&self, pack_id: PackId, bytes: Vec<u8>) -> Result<()> {
        self.said_hello()?;
        if bytes.len() as u64 > MAX_PACK_LEN {
            return Err(remote(ErrorCode::Limit, "pack is over 64 MiB"));
        }
        if blake3::hash(&bytes).as_bytes() != &pack_id.0 {
            return Err(remote(
                ErrorCode::CorruptUpload,
                "pack bytes do not hash to its id",
            ));
        }
        let shape = check_pack_structure(&mut Cursor::new(&bytes), bytes.len() as u64)
            .map_err(|error| remote(ErrorCode::CorruptUpload, error.to_string()))?;
        let pkey = pack_key(&self.prefix, &pack_id);
        if !self.put_create(&pkey, &bytes).await? {
            let meta = self
                .head_object(&pkey)
                .await?
                .ok_or_else(|| corrupt("a pack vanished in the bucket"))?;
            if meta.size != bytes.len() as u64 {
                return Err(remote(
                    ErrorCode::CorruptUpload,
                    "a different pack has this id in the bucket",
                ));
            }
        }
        // The index object lands after the pack, and this call returns only
        // once it has: a pack counts as present only when its index exists,
        // so everything sent before the tree packs is visible to readers
        // before the first tree pack goes up.
        let start = shape.footer_offset as usize;
        let end = start + shape.footer_len as usize;
        let mut idx = Vec::with_capacity(8 + shape.footer_len as usize);
        idx.extend_from_slice(&shape.header);
        idx.extend_from_slice(&bytes[start..end]);
        let ikey = idx_key(&self.prefix, &pack_id);
        if !self.put_create(&ikey, &idx).await? {
            let meta = self
                .head_object(&ikey)
                .await?
                .ok_or_else(|| corrupt("an index object vanished in the bucket"))?;
            if meta.size != idx.len() as u64 {
                return Err(remote(
                    ErrorCode::CorruptUpload,
                    "a different index has this pack id in the bucket",
                ));
            }
        }
        lock(&self.pack_cache).insert(
            pack_id,
            PackInfo {
                id: pack_id,
                size: bytes.len() as u64,
                is_tree: shape.is_tree_pack,
            },
        );
        Ok(())
    }

    async fn get_footers(&self, ids: &[PackId]) -> Result<Vec<(PackId, Vec<u8>)>> {
        self.said_hello()?;
        if ids.len() > MAX_IDS {
            return Err(remote(ErrorCode::Limit, "too many pack ids in one request"));
        }
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let key = idx_key(&self.prefix, id);
            let (bytes, _) = self
                .get_object_capped(&key, 16 * 1024 * 1024 + 8)
                .await?
                .ok_or_else(|| not_found("a pack index"))?;
            out.push((*id, bytes));
        }
        Ok(out)
    }

    async fn get_ranges(&self, pack: PackId, ranges: &[(u64, u32)]) -> Result<Vec<Vec<u8>>> {
        self.said_hello()?;
        if ranges.len() > MAX_RANGES {
            return Err(remote(ErrorCode::Limit, "too many ranges in one request"));
        }
        let total: u64 = ranges.iter().map(|(_, len)| u64::from(*len)).sum();
        if total > MAX_RANGE_BYTES {
            return Err(remote(ErrorCode::Limit, "ranges ask for over 64 MiB"));
        }
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let key = pack_key(&self.prefix, &pack);
        let meta = self
            .head_object(&key)
            .await?
            .ok_or_else(|| not_found("a pack"))?;
        for (offset, len) in ranges {
            if offset
                .checked_add(u64::from(*len))
                .is_none_or(|end| end > meta.size)
            {
                return Err(remote(ErrorCode::Limit, "range past the end of a pack"));
            }
        }
        let path = ObjPath::from(key.as_str());
        let mut replies: Vec<Vec<u8>> = vec![Vec::new(); ranges.len()];
        match plan_ranges(meta.size, ranges) {
            RangePlan::Whole => {
                if meta.size > tidepack_store::storage::MAX_PACK_LEN {
                    return Err(SyncError::corrupt(
                        "a pack reply is over the pack size limit",
                    ));
                }
                let (bytes, _) = self
                    .get_object(&key)
                    .await?
                    .ok_or_else(|| not_found("a pack"))?;
                if bytes.len() as u64 != meta.size {
                    return Err(SyncError::corrupt("a pack reply has the wrong length"));
                }
                for (at, (offset, len)) in ranges.iter().enumerate() {
                    let start = *offset as usize;
                    replies[at] = bytes[start..start + *len as usize].to_vec();
                }
            }
            RangePlan::Runs(runs) => {
                // At most eight range reads in flight; each task carries
                // its run index back with its bytes.
                let mut fetched: Vec<(usize, Vec<u8>)> = Vec::with_capacity(runs.len());
                for (chunk_at, chunk) in runs.chunks(8).enumerate() {
                    let mut tasks = tokio::task::JoinSet::new();
                    for (run_at, run) in chunk.iter().enumerate() {
                        let store = self.store.clone();
                        let path = path.clone();
                        let index = chunk_at * 8 + run_at;
                        let (start, end) = (run.start, run.end);
                        tasks.spawn(async move {
                            let bytes = match store
                                .get_opts(&path, GetOptions::default().with_range(Some(start..end)))
                                .await
                            {
                                Ok(result) => result
                                    .bytes()
                                    .await
                                    .map(|bytes| bytes.to_vec())
                                    .map_err(|error| store_failed(&error)),
                                Err(error) => Err(store_failed(&error)),
                            };
                            (index, bytes)
                        });
                    }
                    while let Some(joined) = tasks.join_next().await {
                        let (index, result) =
                            joined.map_err(|error| SyncError::Task(error.to_string()))?;
                        fetched.push((index, result?));
                    }
                }
                for (run_at, run) in runs.iter().enumerate() {
                    let Some((_, bytes)) = fetched.iter().find(|(at, _)| *at == run_at) else {
                        return Err(SyncError::corrupt("a range reply is missing"));
                    };
                    if bytes.len() as u64 != run.end - run.start {
                        return Err(SyncError::corrupt("range reply has the wrong length"));
                    }
                    for member in &run.members {
                        let (offset, len) = ranges[*member];
                        let from = (offset - run.start) as usize;
                        replies[*member] = bytes[from..from + len as usize].to_vec();
                    }
                }
            }
        }
        for (reply, (_, len)) in replies.iter().zip(ranges) {
            if reply.len() != *len as usize {
                return Err(SyncError::corrupt("range reply has the wrong length"));
            }
        }
        Ok(replies)
    }

    async fn read_ref(&self, hidden: &HiddenRef) -> Result<Option<RemoteRef>> {
        self.said_hello()?;
        Ok(self.read_ref_object(hidden).await?.map(|(row, _, _)| row))
    }

    async fn list_refs(&self) -> Result<Vec<RemoteRef>> {
        self.said_hello()?;
        let mut rows = Vec::new();
        for meta in self.list_prefix("refs/").await? {
            let name = meta.location.filename().unwrap_or_default();
            let Some(hex) = name.strip_suffix(".ref") else {
                continue;
            };
            let Ok(hidden) = HiddenRef::from_str(hex) else {
                continue;
            };
            // The listing's metadata is stale for our purposes; read the
            // object itself so its sealed bytes and last-modified agree.
            if let Some((row, _, _)) = self.read_ref_object(&hidden).await? {
                rows.push(row);
            }
        }
        rows.sort_by_key(|row| row.hidden);
        Ok(rows)
    }

    async fn cas_ref(&self, request: CasRequest) -> Result<CasOutcome> {
        self.said_hello()?;
        if request.new_sealed.len() > tidepack_store::storage::MAX_SMALL_BLOB {
            return Err(remote(ErrorCode::Limit, "sealed ref record is over 64 KiB"));
        }
        if request.machine.is_empty() || request.machine.len() > 64 {
            return Err(remote(ErrorCode::Limit, "a machine id is 1 to 64 bytes"));
        }
        if let Some(OwnerChange::Claim { lease_ms } | OwnerChange::Renew { lease_ms }) =
            request.owner_change
            && (lease_ms == 0 || lease_ms > tidepack_store::storage::MAX_OWNER_LEASE_MS)
        {
            return Err(remote(
                ErrorCode::Limit,
                "an ownership lease lasts 1 ms to 90 days",
            ));
        }
        let key = ref_key(&self.prefix, &request.hidden);
        let current = self.read_ref_object(&request.hidden).await?;
        let conflict = |current: &Option<(RemoteRef, RefState, ObjectMeta)>| {
            Ok(CasOutcome::Conflict {
                current: current.as_ref().map(|(row, _, _)| row.clone()),
            })
        };
        // The rules, in the same order the storage side applies them. The
        // conditional write below is what makes checking them here safe:
        // the write lands only if nobody changed the ref since the read.
        let cur_version = current.as_ref().map(|(_, state, _)| state.version);
        if cur_version != request.expect_version {
            return conflict(&current);
        }
        if let Some((row, state, _)) = &current
            && request.fence < state.fence
        {
            return Ok(CasOutcome::Fenced {
                current: row.clone(),
            });
        }
        let version = cur_version.map_or(1, |v| v + 1);
        let cur_fence = current.as_ref().map_or(0, |(_, s, _)| s.fence);
        let cur_owner = current.as_ref().and_then(|(_, s, _)| s.owner.clone());
        let (fence, owner) = match request.owner_change {
            None => (cur_fence, cur_owner.clone()),
            Some(OwnerChange::Release) => (cur_fence + 1, None),
            Some(OwnerChange::Claim { .. }) => (cur_fence + 1, Some(request.machine.clone())),
            Some(OwnerChange::Renew { .. }) => {
                if cur_owner.as_deref() != Some(request.machine.as_str()) {
                    return conflict(&current);
                }
                (cur_fence, cur_owner.clone())
            }
        };
        if matches!(request.owner_change, Some(OwnerChange::Claim { .. }))
            && let Some((_, state, meta)) = &current
            && let Some(owner_id) = &state.owner
            && owner_id != &request.machine
            && !request.force
        {
            let expires = last_modified_ms(meta).saturating_add(state.lease_ms);
            let now = self.server_now_ms(last_modified_ms(meta)).await;
            if expires > now {
                return conflict(&current);
            }
        }
        if fence != request.expect_new_fence {
            return conflict(&current);
        }
        // The sealed record must carry the numbers this write would store.
        let sealed_state =
            open_ref_record_body(self.keys()?, &request.hidden.0, &request.new_sealed)
                .map_err(|_| corrupt("the sealed ref record does not open"))?;
        if sealed_state.version != version
            || sealed_state.fence != fence
            || sealed_state.owner != owner
        {
            return conflict(&current);
        }
        let path = ObjPath::from(key.as_str());
        let payload = PutPayload::from(request.new_sealed.clone());
        let written = match &current {
            None => {
                self.store
                    .put_opts(&path, payload, PutMode::Create.into())
                    .await
            }
            Some((_, _, meta)) => {
                self.store
                    .put_opts(
                        &path,
                        payload,
                        PutMode::Update(UpdateVersion {
                            e_tag: meta.e_tag.clone(),
                            version: meta.version.clone(),
                        })
                        .into(),
                    )
                    .await
            }
        };
        match written {
            Ok(_) => Ok(CasOutcome::Ok { version, fence }),
            Err(object_store::Error::AlreadyExists { .. })
            | Err(object_store::Error::Precondition { .. }) => {
                // Someone else wrote in between; report their ref.
                let now = self.read_ref_object(&request.hidden).await?;
                conflict(&now)
            }
            Err(error) => Err(store_failed(&error)),
        }
    }

    async fn acquire_upload_lease(&self, ttl: Duration) -> Result<Lease> {
        self.said_hello()?;
        let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        lease_ttl_check(ttl_ms)?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|error| corrupt(format!("no randomness: {error}")))?;
        let id = hex::encode(random);
        let holder = hex::encode(random);
        let body = format!("{{\"holder\":\"{holder}\",\"ttl_ms\":{ttl_ms}}}");
        let key = lease_key(&self.prefix, &id);
        let meta = self.put_overwrite(&key, body.as_bytes()).await?;
        Ok(Lease {
            id,
            expires_ms: last_modified_ms(&meta).saturating_add(ttl_ms),
        })
    }

    async fn renew_lease(&self, lease: &Lease, ttl: Duration) -> Result<Lease> {
        self.said_hello()?;
        let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        lease_ttl_check(ttl_ms)?;
        let key = lease_key(&self.prefix, &lease.id);
        let holder = match self
            .get_object_capped(&key, tidepack_store::storage::MAX_SMALL_BLOB as u64)
            .await?
        {
            Some((bytes, _)) => serde_json::from_slice::<serde_json::Value>(&bytes)
                .ok()
                .and_then(|value| {
                    value
                        .get("holder")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| lease.id.clone()),
            None => {
                return Err(remote(
                    ErrorCode::NotFound,
                    format!("upload lease {} is gone", lease.id),
                ));
            }
        };
        let body = format!("{{\"holder\":\"{holder}\",\"ttl_ms\":{ttl_ms}}}");
        let meta = self.put_overwrite(&key, body.as_bytes()).await?;
        Ok(Lease {
            id: lease.id.clone(),
            expires_ms: last_modified_ms(&meta).saturating_add(ttl_ms),
        })
    }

    async fn release_lease(&self, lease: Lease) -> Result<()> {
        self.said_hello()?;
        self.delete_object(&lease_key(&self.prefix, &lease.id))
            .await
    }

    async fn gc_marks(&self, pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        self.said_hello()?;
        let mut marks: HashMap<PackId, u64> = HashMap::new();
        for meta in self.list_prefix("gc/marks/").await? {
            let Some((bytes, _)) = self
                .get_object_capped(meta.location.as_ref(), 16 * 1024 * 1024)
                .await?
            else {
                continue;
            };
            if let Ok(list) = serde_json::from_slice::<Vec<String>>(&bytes) {
                let at = last_modified_ms(&meta);
                for text in list {
                    if let Ok(pack) = PackId::from_str(&text) {
                        let entry = marks.entry(pack).or_insert(at);
                        *entry = (*entry).min(at);
                    }
                }
            }
        }
        Ok(pack_ids
            .iter()
            .filter_map(|pack| marks.get(pack).map(|at| (*pack, *at)))
            .collect())
    }

    async fn gc_mark(&self, pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        self.said_hello()?;
        if pack_ids.len() > MAX_IDS {
            return Err(remote(ErrorCode::Limit, "too many pack ids in one request"));
        }
        // Only packs present (index exists) are marked, in one marks
        // object whose last-modified time is their mark time.
        let mut present: Vec<PackId> = Vec::new();
        for pack in pack_ids {
            if self
                .head_object(&idx_key(&self.prefix, pack))
                .await?
                .is_some()
            {
                present.push(*pack);
            }
        }
        if present.is_empty() {
            return Ok(Vec::new());
        }
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|error| corrupt(format!("no randomness: {error}")))?;
        let run_id = hex::encode(random);
        let body: Vec<String> = present.iter().map(|pack| pack.to_string()).collect();
        let text = serde_json::to_string(&body).unwrap_or_default();
        let key = join_key(&self.prefix, &format!("gc/marks/{run_id}.json"));
        let meta = self.put_overwrite(&key, text.as_bytes()).await?;
        let marked = last_modified_ms(&meta);
        Ok(present.into_iter().map(|pack| (pack, marked)).collect())
    }

    async fn gc_sweep(
        &self,
        pack_ids: &[PackId],
        grace_ms: u64,
    ) -> Result<(Vec<PackId>, Vec<(PackId, String)>)> {
        self.said_hello()?;
        if pack_ids.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        // Earliest mark per pack across every marks object.
        let mut marks: HashMap<PackId, u64> = HashMap::new();
        for meta in self.list_prefix("gc/marks/").await? {
            let Some((bytes, _)) = self
                .get_object_capped(meta.location.as_ref(), 16 * 1024 * 1024)
                .await?
            else {
                continue;
            };
            if let Ok(list) = serde_json::from_slice::<Vec<String>>(&bytes) {
                let at = last_modified_ms(&meta);
                for text in list {
                    if let Ok(pack) = PackId::from_str(&text) {
                        let entry = marks.entry(pack).or_insert(at);
                        *entry = (*entry).min(at);
                    }
                }
            }
        }
        // Active leases by the server's clock: their objects'
        // last-modified time is their creation time. A failed probe
        // falls back to 0, which keeps every lease and every grace
        // period closed (the safe direction).
        let probe_now = self.server_now_ms(0).await;
        let mut lease_starts = self.active_lease_starts(probe_now).await?;
        let mut deleted: Vec<PackId> = Vec::new();
        let mut kept: Vec<(PackId, String)> = Vec::new();
        for pack in pack_ids {
            if self
                .head_object(&idx_key(&self.prefix, pack))
                .await?
                .is_none()
            {
                kept.push((*pack, "not found".to_owned()));
                continue;
            }
            let Some(marked) = marks.get(pack).copied() else {
                kept.push((*pack, "not marked".to_owned()));
                continue;
            };
            if probe_now.saturating_sub(marked) < grace_ms {
                kept.push((*pack, "grace".to_owned()));
                continue;
            }
            if !lease_starts.is_empty() {
                kept.push((*pack, "lease".to_owned()));
                continue;
            }
            // S3 has no lock to make this atomic: re-list leases
            // immediately before tombstoning, so a push that acquired a
            // lease after the sweep began (and may have skipped
            // uploading this pack as present) still blocks the sweep.
            // The tombstone phase below covers pushes that started
            // after this listing; the grace period covers a lease that
            // is still not visible.
            lease_starts = self.active_lease_starts(probe_now).await?;
            if !lease_starts.is_empty() {
                kept.push((*pack, "lease".to_owned()));
                continue;
            }
            // Two-phase delete (S3 has no lock to atomically exclude a
            // push): the first sweep only writes a tombstone. From
            // that moment `has_packs` reports the pack absent, so a
            // push that counted it present uploads its objects again
            // instead of committing a reference to a dying pack. A
            // later sweep deletes only once the tombstone has stood
            // for the grace period, with leases rechecked above.
            let tomb_key = tombstone_key(&self.prefix, pack);
            match self
                .get_object_capped(&tomb_key, tidepack_store::storage::MAX_SMALL_BLOB as u64)
                .await?
            {
                None => {
                    let body = format!("{{\"at_ms\":{probe_now}}}");
                    self.put_create(&tomb_key, body.as_bytes()).await?;
                    kept.push((*pack, "tombstoned".to_owned()));
                    continue;
                }
                Some((bytes, _)) => {
                    let at_ms = serde_json::from_slice::<serde_json::Value>(&bytes)
                        .ok()
                        .and_then(|value| value.get("at_ms").and_then(|v| v.as_u64()))
                        .unwrap_or(0);
                    if probe_now.saturating_sub(at_ms) < grace_ms {
                        kept.push((*pack, "tombstoned".to_owned()));
                        continue;
                    }
                }
            }
            // Index first: a pack without its index already counts as
            // absent, so a crash here leaves only an orphan to clean.
            self.delete_object(&idx_key(&self.prefix, pack)).await?;
            self.delete_object(&pack_key(&self.prefix, pack)).await?;
            self.delete_object(&tomb_key).await?;
            lock(&self.pack_cache).remove(pack);
            deleted.push(*pack);
        }
        Ok((deleted, kept))
    }

    async fn gc_delete_repo(&self) -> Result<()> {
        self.said_hello()?;
        let metas = if self.prefix.is_empty() {
            let mut stream = self.store.list(None);
            let mut out = Vec::new();
            while let Some(item) = stream.next().await {
                out.push(item.map_err(|error| store_failed(&error))?);
            }
            out
        } else {
            self.list_prefix("").await?
        };
        for meta in metas {
            self.delete_object(meta.location.as_ref()).await?;
        }
        lock(&self.pack_cache).clear();
        *lock(&self.session) = None;
        Ok(())
    }
}

fn lease_ttl_check(ttl_ms: u64) -> Result<()> {
    if ttl_ms == 0 || ttl_ms > tidepack_store::storage::MAX_LEASE_MS {
        return Err(remote(
            ErrorCode::Limit,
            "an upload lease lasts 1 ms to 24 hours",
        ));
    }
    Ok(())
}

/// How one `get_ranges` request is served.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RangePlan {
    /// Fetch the whole pack once and slice it.
    Whole,
    /// Fetch these runs, each serving its member ranges.
    Runs(Vec<MergeRun>),
}

/// One merged read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergeRun {
    pub start: u64,
    pub end: u64,
    /// Indexes into the requested ranges, in request order.
    pub members: Vec<usize>,
}

/// Merge sorted ranges whose gap is under [`MERGE_GAP`] bytes (and whose
/// merged length stays within [`MAX_RUN`]); fetch the pack whole when the
/// wanted bytes are at least half of it.
pub(crate) fn plan_ranges(pack_size: u64, ranges: &[(u64, u32)]) -> RangePlan {
    let wanted: u64 = ranges.iter().map(|(_, len)| u64::from(*len)).sum();
    if pack_size > 0 && wanted.saturating_mul(2) >= pack_size {
        return RangePlan::Whole;
    }
    let mut order: Vec<usize> = (0..ranges.len()).collect();
    order.sort_by_key(|at| ranges[*at].0);
    let mut runs: Vec<MergeRun> = Vec::new();
    for at in order {
        let (start, len) = ranges[at];
        let end = start.saturating_add(u64::from(len));
        match runs.last_mut() {
            Some(run)
                if start.saturating_sub(run.end) < MERGE_GAP
                    && end.max(run.end) - run.start <= MAX_RUN =>
            {
                run.end = run.end.max(end);
                run.members.push(at);
            }
            _ => runs.push(MergeRun {
                start,
                end,
                members: vec![at],
            }),
        }
    }
    for run in &mut runs {
        run.members.sort_unstable();
    }
    RangePlan::Runs(runs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_memory() -> Arc<DynObjectStore> {
        Arc::new(object_store::memory::InMemory::new())
    }

    #[test]
    fn s3_url_parsing() {
        let url = RemoteUrl::parse("s3://my-bucket/a/b/").unwrap();
        let remote = S3Remote::from_store(in_memory(), "a/b", None);
        assert_eq!(remote.prefix(), "a/b");
        assert_eq!(config_key("a/b"), "a/b/config");
        assert_eq!(config_key(""), "config");
        let id: PackId = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            .parse()
            .unwrap();
        assert_eq!(
            pack_key("p", &id),
            "p/packs/01/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.pack"
        );
        assert_eq!(
            idx_key("", &id),
            "index/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef.idx"
        );
        assert!(matches!(url, RemoteUrl::S3 { .. }));
    }

    #[test]
    fn http_endpoint_refused() {
        // No opt-in: refused, loopback or not.
        assert!(endpoint_allowed(Some("http://127.0.0.1:9000"), false).is_err());
        assert!(endpoint_allowed(Some("http://minio.example:9000"), false).is_err());
        // Opt-in: non-loopback still refused.
        assert!(endpoint_allowed(Some("http://minio.example:9000"), true).is_err());
        assert!(endpoint_allowed(Some("http://203.0.113.9:9000"), true).is_err());
        // Opt-in with a loopback host: allowed.
        assert!(endpoint_allowed(Some("http://127.0.0.1:9000"), true).unwrap());
        assert!(endpoint_allowed(Some("http://[::1]:9000"), true).unwrap());
        assert!(endpoint_allowed(Some("http://localhost:9000"), true).unwrap());
        // HTTPS and no endpoint at all: no allowance needed.
        assert!(!endpoint_allowed(Some("https://s3.example:9000"), false).unwrap());
        assert!(!endpoint_allowed(None, false).unwrap());
    }

    #[test]
    fn range_merge_table() {
        // Wanted at least half the pack: whole pack.
        assert_eq!(plan_ranges(1000, &[(0, 600), (900, 100)]), RangePlan::Whole);
        // Small ranges far apart: one run each.
        assert_eq!(
            plan_ranges(10_000_000, &[(0, 10), (2_000_000, 10)]),
            RangePlan::Runs(vec![
                MergeRun {
                    start: 0,
                    end: 10,
                    members: vec![0]
                },
                MergeRun {
                    start: 2_000_000,
                    end: 2_000_010,
                    members: vec![1]
                },
            ])
        );
        // A gap under 1 MiB merges; members keep request order.
        assert_eq!(
            plan_ranges(100_000_000, &[(500_000, 10), (0, 10)]),
            RangePlan::Runs(vec![MergeRun {
                start: 0,
                end: 500_010,
                members: vec![0, 1],
            }])
        );
        // A gap of exactly 1 MiB does not merge ("under 1 MiB").
        let plan = plan_ranges(100_000_000, &[(0, 10), (10 + MERGE_GAP, 10)]);
        assert!(
            matches!(plan, RangePlan::Runs(ref runs) if runs.len() == 2),
            "{plan:?}"
        );
        // Overlapping ranges merge.
        assert_eq!(
            plan_ranges(100_000_000, &[(0, 100), (50, 10)]),
            RangePlan::Runs(vec![MergeRun {
                start: 0,
                end: 100,
                members: vec![0, 1]
            }])
        );
    }

    #[tokio::test]
    async fn s3_lease_acquire_renew_release() {
        let remote = S3Remote::from_store(in_memory(), "p", None);
        remote.hello(RepoId::from_bytes([7; 16])).await.unwrap();
        let lease = remote
            .acquire_upload_lease(Duration::from_secs(600))
            .await
            .unwrap();
        assert!(lease.expires_ms > 0);
        let renewed = remote
            .renew_lease(&lease, Duration::from_secs(900))
            .await
            .unwrap();
        assert_eq!(renewed.id, lease.id);
        assert!(renewed.expires_ms >= lease.expires_ms);
        remote.release_lease(renewed).await.unwrap();
        // Renewing a released lease fails.
        let gone = Lease {
            id: lease.id.clone(),
            expires_ms: 0,
        };
        assert!(
            remote
                .acquire_upload_lease(Duration::from_secs(1))
                .await
                .is_ok()
        );
        assert!(
            remote
                .renew_lease(&gone, Duration::from_secs(1))
                .await
                .is_err()
        );
    }
}
