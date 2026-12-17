//! `S3Remote`: a bucket as untrusted storage, with no server process.
//! Layout 2 publishes immutable payloads through a conditional control
//! record. Layout 1 retains its original per-ref and index objects.
//! The bucket layout is pinned in `docs/formats/s3-layout.md`.
//!
//! There is no server here to enforce the ref rules, so they run in this
//! process, which holds the repository keys on behalf of the client: the
//! sealed records it opens are the client's own, and the bucket still only
//! ever sees sealed bytes.

mod control;

use control::{Change, Control, Token};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Cursor;
use std::net::IpAddr;
use std::ops::Range;
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::StreamExt;
use object_store::ClientConfigKey;
use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey, S3ConditionalPut};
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
const LEGACY_CONFIG_LIMIT: usize = 21 + tidepack_store::storage::MAX_SMALL_BLOB;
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
        object_store::Error::PermissionDenied { .. } => SyncError::BucketAccess {
            reason: "the bucket refused access to this machine's AWS credentials",
        },
        object_store::Error::Unauthenticated { .. } => SyncError::BucketAccess {
            reason: "the bucket did not accept this machine's AWS credentials",
        },
        // Missing credentials surface as a generic error from the
        // credential chain; its text is only classified, never shown.
        _ if {
            let text = error.to_string().to_ascii_lowercase();
            text.contains("credential") || text.contains("imds") || text.contains("token")
        } =>
        {
            SyncError::BucketAccess {
                reason: "no AWS credentials found on this machine",
            }
        }
        _ => remote(
            ErrorCode::Internal,
            "the bucket request failed; check the network and the bucket name",
        ),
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

/// A tombstone left by layout 1. A new pusher must continue treating
/// the pack as unavailable on that layout.
fn tombstone_key(prefix: &str, pack: &PackId) -> String {
    join_key(prefix, &format!("gc/tombstones/{pack}.json"))
}

fn parse_config(bytes: &[u8]) -> Result<(RepoId, Vec<u8>)> {
    let bad = || SyncError::corrupt("the bucket's config object is bad");
    if !(21..=LEGACY_CONFIG_LIMIT).contains(&bytes.len())
        || &bytes[..4] != CONFIG_MAGIC
        || bytes[4] != CONFIG_VERSION
    {
        return Err(bad());
    }
    let mut repo = [0u8; 16];
    repo.copy_from_slice(&bytes[5..21]);
    Ok((RepoId::from_bytes(repo), bytes[21..].to_vec()))
}

// Check the actual GET stream before extending our buffer. A preceding HEAD
// may describe a different object by the time the body arrives.
async fn read_bounded(
    store: &dyn ObjectStore,
    path: &ObjPath,
    range: Option<Range<u64>>,
    max_size: u64,
) -> Result<Option<(Vec<u8>, ObjectMeta)>> {
    let options = GetOptions::new().with_range(range.clone());
    let result = match store.get_opts(path, options).await {
        Ok(result) => result,
        Err(object_store::Error::NotFound { .. }) => return Ok(None),
        Err(error) => return Err(store_failed(&error)),
    };
    let expected = range.unwrap_or(0..result.meta.size);
    if result.meta.size > max_size
        || result.range != expected
        || expected.end > result.meta.size
        || expected.start > expected.end
    {
        return Err(corrupt(
            "S3 response exceeds its limit or has the wrong range",
        ));
    }
    let length = usize::try_from(expected.end - expected.start)
        .map_err(|_| corrupt("S3 response length is too large"))?;
    let meta = result.meta.clone();
    let mut stream = result.into_stream();
    let mut body = Vec::with_capacity(length);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| store_failed(&e))?;
        if chunk.len() > length - body.len() {
            return Err(corrupt("S3 response body exceeds the requested length"));
        }
        body.extend_from_slice(&chunk);
    }
    if body.len() != length {
        return Err(corrupt("S3 response body was truncated"));
    }
    Ok(Some((body, meta)))
}

async fn pack_range(store: &dyn ObjectStore, path: &ObjPath, range: Range<u64>) -> Result<Vec<u8>> {
    read_bounded(store, path, Some(range), MAX_PACK_LEN)
        .await?
        .map(|(bytes, _)| bytes)
        .ok_or_else(|| not_found("a pack"))
}

fn last_modified_ms(meta: &ObjectMeta) -> u64 {
    u64::try_from(meta.last_modified.timestamp_millis()).unwrap_or(0)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LegacyLease {
    holder: String,
    ttl_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_before_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
}

#[derive(Clone, Copy)]
enum Layout {
    Missing(Option<Token>),
    Legacy,
    Managed(Token),
}

/// How long one request carrying pack bytes may take. The client library
/// counts the whole body, and its 30 second default cuts off a 32 MiB pack
/// on any line slower than about 1 MiB/s. Four packs go up at once, so this
/// allows about 150 KiB/s in total.
const PACK_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// One S3-compatible bucket and prefix, as a remote.
pub struct S3Remote {
    store: Arc<dyn ObjectStore>,
    /// The same bucket with [`PACK_TIMEOUT`], for pack bodies.
    packs: Arc<dyn ObjectStore>,
    prefix: String,
    crypto: Option<Arc<RepoCrypto>>,
    session: Mutex<Option<(RepoId, Layout)>>,
    acquired: Mutex<BTreeSet<String>>,
    ordered_index: bool,
    pack_cursor: Mutex<Option<control::PackCursor>>,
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
            packs: store.clone(),
            store,
            prefix: prefix.into().trim_end_matches('/').to_owned(),
            crypto,
            session: Mutex::new(None),
            acquired: Mutex::new(BTreeSet::new()),
            ordered_index: false,
            pack_cursor: Mutex::new(None),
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
        if let Some(keys) = crate::aws_setup::cli_keys() {
            builder = builder
                .with_access_key_id(&keys.access_key_id)
                .with_secret_access_key(&keys.secret_access_key);
            if let Some(token) = &keys.session_token {
                builder = builder.with_token(token);
            }
        }
        match crate::aws_setup::bucket_region(bucket) {
            crate::aws_setup::Region::Found(region) => builder = builder.with_region(region),
            crate::aws_setup::Region::NoSuchBucket => {
                return Err(SyncError::BucketAccess {
                    reason: "S3 has no bucket with that name",
                });
            }
            crate::aws_setup::Region::Unknown => {}
        }
        if http_ok {
            builder = builder.with_allow_http(true);
        }
        let mut pack_builder = builder.clone();
        if std::env::var_os("AWS_TIMEOUT").is_none() {
            pack_builder = pack_builder.with_config(
                AmazonS3ConfigKey::Client(ClientConfigKey::Timeout),
                format!("{}s", PACK_TIMEOUT.as_secs()),
            );
        }
        let build = |builder: AmazonS3Builder| -> Result<Arc<dyn ObjectStore>> {
            Ok(Arc::new(builder.build().map_err(|_| {
                SyncError::BadUrl("the bucket settings are not usable".to_owned())
            })?))
        };
        let mut remote = Self::from_store(build(builder)?, prefix.clone(), crypto);
        remote.packs = build(pack_builder)?;
        // S3 general-purpose buckets return lexical key order and support
        // StartAfter. Directory buckets use an unordered listing.
        remote.ordered_index = !bucket.ends_with("--x-s3");
        Ok(remote)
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
        match self.config_object().await? {
            Some((bytes, meta)) if bytes.starts_with(control::MAGIC) => {
                Control::decode(&bytes, &meta)?
                    .repo
                    .map(|r| parse_repo_id(&r.id))
                    .transpose()
            }
            Some((bytes, _)) => Ok(Some(parse_config(&bytes)?.0)),
            None => Ok(None),
        }
    }

    /// Preflight a new rekey destination, including partial uploads without config.
    pub async fn require_empty_destination(&self) -> Result<()> {
        let prefix = ObjPath::from(self.prefix.as_str());
        let mut objects = self.store.list(Some(&prefix));
        if objects
            .next()
            .await
            .transpose()
            .map_err(|e| store_failed(&e))?
            .is_some()
        {
            return Err(corrupt("rekey destination is not empty"));
        }
        Ok(())
    }

    async fn config_object(&self) -> Result<Option<(Vec<u8>, ObjectMeta)>> {
        self.get_object_capped(&config_key(&self.prefix), control::LIMIT)
            .await
    }

    fn session(&self) -> Result<(RepoId, Layout)> {
        lock(&self.session).ok_or_else(|| SyncError::corrupt("say hello to the bucket first"))
    }

    fn said_hello(&self) -> Result<RepoId> {
        self.session().map(|(id, _)| id)
    }

    fn managed(&self) -> Result<Option<Token>> {
        match self.session()?.1 {
            Layout::Missing(_) => Err(SyncError::NoRemoteRepo),
            Layout::Legacy => Ok(None),
            Layout::Managed(id) => Ok(Some(id)),
        }
    }

    fn keys(&self) -> Result<&Arc<RepoCrypto>> {
        self.crypto.as_ref().ok_or_else(|| {
            SyncError::corrupt(
                "this bucket connection has no repository keys; refs are read \
                 and moved by a client that holds them",
            )
        })
    }

    async fn get_object_capped(
        &self,
        key: &str,
        max: u64,
    ) -> Result<Option<(Vec<u8>, ObjectMeta)>> {
        read_bounded(self.store.as_ref(), &ObjPath::from(key), None, max).await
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
    async fn put_create(&self, store: &dyn ObjectStore, key: &str, bytes: &[u8]) -> Result<bool> {
        let path = ObjPath::from(key);
        match store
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

    async fn write_legacy_lease(
        &self,
        id: String,
        body: LegacyLease,
        mode: PutMode,
    ) -> Result<Lease> {
        let path = ObjPath::from(lease_key(&self.prefix, &id));
        let payload = serde_json::to_vec(&body).map_err(|_| corrupt("cannot encode S3 lease"))?;
        let written = self
            .store
            .put_opts(&path, payload.into(), mode.into())
            .await
            .map_err(lease_failed)?;
        if written.e_tag.is_none() && written.version.is_none() {
            return Err(corrupt("S3 lease write has no version"));
        }
        let options = GetOptions::new()
            .with_head(true)
            .with_if_match(written.e_tag)
            .with_version(written.version);
        let at = last_modified_ms(
            &self
                .store
                .get_opts(&path, options)
                .await
                .map_err(lease_failed)?
                .meta,
        );
        if body.valid_before_ms.is_some_and(|deadline| at >= deadline) {
            return Err(SyncError::LeaseLost);
        }
        Ok(Lease {
            id,
            expires_ms: at.saturating_add(body.ttl_ms),
        })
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
        let (row, state) = self.open_row(*hidden, bytes, last_modified_ms(&meta))?;
        Ok(Some((row, state, meta)))
    }

    fn open_row(
        &self,
        hidden: HiddenRef,
        bytes: Vec<u8>,
        at: u64,
    ) -> Result<(RemoteRef, RefState)> {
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
            .map(|_| at.saturating_add(state.lease_ms));
        let row = RemoteRef {
            hidden,
            version: state.version,
            fence: state.fence,
            owner: state.owner.clone(),
            lease_expires_ms,
            sealed: bytes,
        };
        Ok((row, state))
    }

    fn cas_decision(
        &self,
        request: &CasRequest,
        current: Option<(&RemoteRef, &RefState)>,
        now: u64,
    ) -> Result<CasOutcome> {
        let conflict = || {
            Ok(CasOutcome::Conflict {
                current: current.map(|(r, _)| r.clone()),
            })
        };
        // The rules, in the same order the storage side applies them. The
        // conditional write below is what makes checking them here safe:
        // the write lands only if nobody changed the ref since the read.
        let cur_version = current.map(|(_, state)| state.version);
        if cur_version != request.expect_version {
            return conflict();
        }
        if let Some((row, state)) = current
            && request.fence < state.fence
        {
            return Ok(CasOutcome::Fenced {
                current: row.clone(),
            });
        }
        let version = cur_version.map_or(1, |v| v + 1);
        let cur_fence = current.map_or(0, |(_, s)| s.fence);
        let cur_owner = current.and_then(|(_, s)| s.owner.clone());
        let (fence, owner) = match request.owner_change {
            None => (cur_fence, cur_owner.clone()),
            Some(OwnerChange::Release) => (cur_fence + 1, None),
            Some(OwnerChange::Claim { .. }) => (cur_fence + 1, Some(request.machine.clone())),
            Some(OwnerChange::Renew { .. }) => {
                if cur_owner.as_deref() != Some(request.machine.as_str()) {
                    return conflict();
                }
                (cur_fence, cur_owner.clone())
            }
        };
        if matches!(request.owner_change, Some(OwnerChange::Claim { .. }))
            && let Some((row, state)) = current
            && let Some(owner_id) = &state.owner
            && owner_id != &request.machine
            && !request.force
        {
            let expires = row.lease_expires_ms.unwrap_or(u64::MAX);
            if expires > now {
                return conflict();
            }
        }
        if fence != request.expect_new_fence {
            return conflict();
        }
        // The sealed record must carry the numbers this write would store.
        let sealed_state =
            open_ref_record_body(self.keys()?, &request.hidden.0, &request.new_sealed)
                .map_err(|_| corrupt("the sealed ref record does not open"))?;
        if sealed_state.version != version
            || sealed_state.fence != fence
            || sealed_state.owner != owner
        {
            return conflict();
        }
        Ok(CasOutcome::Ok { version, fence })
    }

    async fn pack_info(&self, id: &PackId) -> Result<Option<PackInfo>> {
        let path = ObjPath::from(pack_key(&self.prefix, id));
        let Some((header, meta)) =
            read_bounded(self.store.as_ref(), &path, Some(0..8), MAX_PACK_LEN).await?
        else {
            return Ok(None);
        };
        if header.len() != 8 {
            return Err(SyncError::corrupt("a pack in the bucket is too short"));
        }
        let info = PackInfo {
            id: *id,
            size: meta.size,
            is_tree: header[5] & 2 != 0,
        };
        Ok(Some(info))
    }
}

#[async_trait::async_trait]
impl Remote for S3Remote {
    async fn hello(&self, repo_id: RepoId) -> Result<RemoteInfo> {
        if !lock(&self.acquired).is_empty() {
            return Err(remote(
                ErrorCode::Busy,
                "finish the upload lease before starting another S3 session",
            ));
        }
        let (found, layout) = match self.config_object().await? {
            None => (None, Layout::Missing(None)),
            Some((bytes, meta)) if bytes.starts_with(control::MAGIC) => {
                let control = Control::decode(&bytes, &meta)?;
                match control.repo {
                    Some(repo) => (
                        Some(parse_repo_id(&repo.id)?),
                        Layout::Managed(repo.incarnation),
                    ),
                    None => (None, Layout::Missing(Some(control.revision))),
                }
            }
            Some((bytes, _)) => (Some(parse_config(&bytes)?.0), Layout::Legacy),
        };
        if found.is_some_and(|id| id != repo_id) {
            return Err(remote(
                ErrorCode::RepoMismatch,
                "this bucket prefix already holds another workspace",
            ));
        }
        let exists = found.is_some();
        *lock(&self.pack_cursor) = None;
        *lock(&self.session) = Some((repo_id, layout));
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
        self.init_v2(repo_id, sealed_config, key_files).await
    }

    async fn sealed_config(&self) -> Result<Vec<u8>> {
        if let Some(gen_id) = self.managed()? {
            let sealed = self.read_repo(gen_id).await?.sealed;
            if sealed.len() > tidepack_store::storage::MAX_SMALL_BLOB {
                return Err(corrupt("sealed S3 config exceeds 64 KiB"));
            }
            return Ok(sealed);
        }

        let key = config_key(&self.prefix);
        let (bytes, _) = self
            .get_object_capped(&key, LEGACY_CONFIG_LIMIT as u64)
            .await?
            .ok_or_else(|| not_found("the repository config"))?;
        Ok(parse_config(&bytes)?.1)
    }

    async fn key_files(&self) -> Result<Vec<KeyFile>> {
        if let Some(gen_id) = self.managed()? {
            return self
                .read_repo(gen_id)
                .await?
                .keys
                .into_iter()
                .map(|(name, bytes)| {
                    let file = KeyFile { name, bytes };
                    file.check()?;
                    Ok(file)
                })
                .collect();
        }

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
        if let Some(gen_id) = self.managed()? {
            return self
                .edit(gen_id, Change::Write, |r, _| {
                    r.keys
                        .entry(key_file.name.clone())
                        .or_insert_with(|| key_file.bytes.clone());
                    Ok(())
                })
                .await;
        }
        let key = join_key(&self.prefix, &format!("keys/{}", key_file.name));
        self.put_create(self.store.as_ref(), &key, &key_file.bytes)
            .await?;
        Ok(())
    }

    async fn list_packs(&self, after: Option<PackId>) -> Result<PackPage> {
        if let Some(generation) = self.managed()? {
            return self.managed_page(generation, after).await;
        }
        let prefix = ObjPath::from(join_key(&self.prefix, "index"));
        let mut listing = match after {
            Some(id) => self
                .store
                .list_with_offset(Some(&prefix), &ObjPath::from(idx_key(&self.prefix, &id))),
            None => self.store.list(Some(&prefix)),
        };
        let mut page = BTreeMap::new();
        while let Some(item) = listing.next().await {
            let meta = item.map_err(|e| store_failed(&e))?;
            let Some(id) = meta
                .location
                .filename()
                .and_then(|n| n.strip_suffix(".idx"))
                .and_then(|s| s.parse::<PackId>().ok())
            else {
                continue;
            };
            if meta.location.as_ref() != idx_key(&self.prefix, &id)
                || after.is_some_and(|a| id <= a)
            {
                continue;
            }
            if page.len() > LIST_PAGE
                && page
                    .last_key_value()
                    .is_some_and(|(largest, _)| id >= *largest)
            {
                continue;
            }
            if let Some(info) = self.pack_info(&id).await? {
                page.insert(id, info);
                if page.len() > LIST_PAGE {
                    if self.ordered_index {
                        break;
                    }
                    if page.len() > LIST_PAGE + 1 {
                        page.pop_last();
                    }
                }
            }
        }
        let more = page.len() > LIST_PAGE;
        if more {
            page.pop_last();
        }
        Ok(PackPage {
            packs: page.into_values().collect(),
            more,
        })
    }

    async fn has_packs(&self, ids: &[PackId]) -> Result<Vec<bool>> {
        self.said_hello()?;
        if ids.len() > MAX_IDS {
            return Err(remote(ErrorCode::Limit, "too many pack ids in one request"));
        }
        if let Some(gen_id) = self.managed()? {
            let repo = self.read_repo(gen_id).await?;
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                let present = match repo.packs.get(&id.to_string()) {
                    Some(pack) if pack.tombstone.is_none() => {
                        self.pack_present(gen_id, pack).await?
                    }
                    _ => false,
                };
                out.push(present);
            }
            return Ok(out);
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
        if let Some(gen_id) = self.managed()? {
            return self
                .put_managed_pack(
                    gen_id,
                    pack_id,
                    bytes,
                    shape.is_tree_pack,
                    shape.footer_offset,
                    shape.footer_len.into(),
                )
                .await;
        }
        let pkey = pack_key(&self.prefix, &pack_id);
        if !self.put_create(self.packs.as_ref(), &pkey, &bytes).await? {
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
        if !self.put_create(self.packs.as_ref(), &ikey, &idx).await? {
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
        Ok(())
    }

    async fn get_footers(&self, ids: &[PackId]) -> Result<Vec<(PackId, Vec<u8>)>> {
        self.said_hello()?;
        if ids.len() > MAX_IDS {
            return Err(remote(ErrorCode::Limit, "too many pack ids in one request"));
        }
        let mut remaining = crate::frame::MAX_BODY;
        let over_limit = || {
            remote(
                ErrorCode::Limit,
                "those footers are over 64 MiB; ask for fewer",
            )
        };
        if let Some(gen_id) = self.managed()? {
            let repo = self.read_repo(gen_id).await?;
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                let pack = repo.pack(id)?;
                if pack.footer_len > 16 * 1024 * 1024
                    || pack
                        .footer_offset
                        .checked_add(pack.footer_len)
                        .is_none_or(|end| end > pack.size)
                {
                    return Err(corrupt("invalid footer extent in S3 directory"));
                }
                remaining = remaining
                    .checked_sub(36 + 8 + pack.footer_len)
                    .ok_or_else(over_limit)?;
                let path = ObjPath::from(self.data_key(gen_id, pack.location));
                let mut bytes = pack_range(self.store.as_ref(), &path, 0..8).await?;
                bytes.extend(
                    pack_range(
                        self.store.as_ref(),
                        &path,
                        pack.footer_offset..pack.footer_offset + pack.footer_len,
                    )
                    .await?,
                );
                out.push((*id, bytes));
            }
            return Ok(out);
        }
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            remaining = remaining.checked_sub(36).ok_or_else(over_limit)?;
            let key = idx_key(&self.prefix, id);
            let (bytes, _) = self
                .get_object_capped(&key, remaining.min(16 * 1024 * 1024 + 8))
                .await?
                .ok_or_else(|| not_found("a pack index"))?;
            remaining -= bytes.len() as u64;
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
        let key = match self.managed()? {
            Some(id) => self.data_key(id, self.read_repo(id).await?.pack(&pack)?.location),
            None => pack_key(&self.prefix, &pack),
        };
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
                let (bytes, _) = read_bounded(self.packs.as_ref(), &path, None, MAX_PACK_LEN)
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
                        let store = self.packs.clone();
                        let path = path.clone();
                        let index = chunk_at * 8 + run_at;
                        let (start, end) = (run.start, run.end);
                        tasks.spawn(async move {
                            let bytes = pack_range(store.as_ref(), &path, start..end).await;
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
        if let Some(gen_id) = self.managed()? {
            return self
                .read_repo(gen_id)
                .await?
                .refs
                .remove(&hidden.to_string())
                .map(|r| self.open_row(*hidden, r.sealed, r.at).map(|(row, _)| row))
                .transpose();
        }

        Ok(self.read_ref_object(hidden).await?.map(|(row, _, _)| row))
    }

    async fn list_refs(&self) -> Result<Vec<RemoteRef>> {
        if let Some(gen_id) = self.managed()? {
            return self.open_managed_refs(&self.read_repo(gen_id).await?);
        }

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
        if let Some(gen_id) = self.managed()? {
            return self.managed_cas(gen_id, &request).await;
        }
        let key = ref_key(&self.prefix, &request.hidden);
        let current = self.read_ref_object(&request.hidden).await?;
        let now = if matches!(request.owner_change, Some(OwnerChange::Claim { .. })) {
            self.server_now_ms(0).await
        } else {
            0
        };
        let decision =
            self.cas_decision(&request, current.as_ref().map(|(r, s, _)| (r, s)), now)?;
        if !matches!(decision, CasOutcome::Ok { .. }) {
            return Ok(decision);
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
            Ok(_) => Ok(decision),
            Err(object_store::Error::AlreadyExists { .. })
            | Err(object_store::Error::Precondition { .. }) => {
                // Someone else wrote in between; report their ref.
                let now = self.read_ref_object(&request.hidden).await?;
                Ok(CasOutcome::Conflict {
                    current: now.map(|(r, _, _)| r),
                })
            }
            Err(error) => Err(store_failed(&error)),
        }
    }

    async fn acquire_upload_lease(&self, ttl: Duration) -> Result<Lease> {
        self.said_hello()?;
        let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        lease_ttl_check(ttl_ms)?;
        if let Some(gen_id) = self.managed()? {
            let lease = self.managed_lease(gen_id, None, ttl_ms).await?;
            lock(&self.acquired).insert(lease.id.clone());
            return Ok(lease);
        }
        let id = hex::encode(control::token()?);
        let body = LegacyLease {
            holder: id.clone(),
            ttl_ms,
            valid_before_ms: None,
            revision: None,
        };
        self.write_legacy_lease(id, body, PutMode::Create).await
    }

    async fn renew_lease(&self, lease: &Lease, ttl: Duration) -> Result<Lease> {
        self.said_hello()?;
        let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
        lease_ttl_check(ttl_ms)?;
        if let Some(gen_id) = self.managed()? {
            return self.managed_lease(gen_id, Some(lease), ttl_ms).await;
        }
        let key = lease_key(&self.prefix, &lease.id);
        let (bytes, meta) = self
            .get_object_capped(&key, tidepack_store::storage::MAX_SMALL_BLOB as u64)
            .await?
            .ok_or(SyncError::LeaseLost)?;
        let record: LegacyLease =
            serde_json::from_slice(&bytes).map_err(|_| corrupt("invalid S3 lease record"))?;
        lease_ttl_check(record.ttl_ms)?;
        let at = last_modified_ms(&meta);
        let deadline = at.saturating_add(record.ttl_ms);
        let now = self.server_now_ms(0).await;
        if now == 0
            || now >= deadline
            || record
                .valid_before_ms
                .is_some_and(|previous| at >= previous)
        {
            return Err(SyncError::LeaseLost);
        }
        let updated = LegacyLease {
            holder: record.holder,
            ttl_ms,
            valid_before_ms: Some(deadline),
            revision: Some(hex::encode(control::token()?)),
        };
        self.write_legacy_lease(
            lease.id.clone(),
            updated,
            PutMode::Update(control::update_version(&meta)?),
        )
        .await
    }

    async fn release_lease(&self, lease: Lease) -> Result<()> {
        if let Some(gen_id) = self.managed()? {
            let result = self.managed_release(gen_id, &lease).await;
            lock(&self.acquired).remove(&lease.id);
            return result;
        }

        self.delete_object(&lease_key(&self.prefix, &lease.id))
            .await
    }

    async fn cleanup_ready(&self) -> Result<()> {
        self.managed()?.ok_or_else(legacy_cleanup)?;
        Ok(())
    }

    async fn teardown_inventory(&self) -> Result<BTreeMap<PackId, PackInfo>> {
        let generation = self.managed()?.ok_or_else(legacy_cleanup)?;
        let mut inventory = BTreeMap::new();
        for (name, pack) in self.read_repo(generation).await?.packs {
            let id = PackId::from_str(&name)?;
            let size = self
                .head_object(&self.data_key(generation, pack.location))
                .await?
                .map_or(0, |m| m.size);
            inventory.insert(
                id,
                PackInfo {
                    id,
                    size,
                    is_tree: pack.tree,
                },
            );
        }
        Ok(inventory)
    }

    async fn cleanup_refs(&self) -> Result<[u8; 32]> {
        self.managed_refs_digest(self.managed()?.ok_or_else(legacy_cleanup)?)
            .await
    }

    async fn gc_marks(&self, pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        if let Some(generation) = self.managed()? {
            return self.managed_marks(generation, pack_ids).await;
        }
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

    async fn gc_mark(&self, ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        if ids.len() > MAX_IDS {
            return Err(remote(ErrorCode::Limit, "too many pack ids in one request"));
        }
        self.managed_mark(self.managed()?.ok_or_else(legacy_cleanup)?, ids)
            .await
    }

    async fn gc_sweep(
        &self,
        ids: &[PackId],
        grace_ms: u64,
        expected_refs: &[u8; 32],
    ) -> Result<tidepack_store::storage::GcSweepOutcome> {
        self.managed_sweep(
            self.managed()?.ok_or_else(legacy_cleanup)?,
            ids,
            grace_ms,
            expected_refs,
        )
        .await
    }

    async fn gc_delete_repo(
        &self,
        expected_packs: &[u8; 32],
        grace_ms: u64,
        expected_refs: &[u8; 32],
    ) -> Result<tidepack_store::storage::GcSweepOutcome> {
        self.managed_drop(
            self.managed()?.ok_or_else(legacy_cleanup)?,
            expected_packs,
            grace_ms,
            expected_refs,
        )
        .await
    }
}

fn parse_repo_id(value: &str) -> Result<RepoId> {
    RepoId::from_str(value).map_err(|_| corrupt("invalid S3 repository id"))
}

fn lease_failed(e: object_store::Error) -> SyncError {
    match e {
        object_store::Error::AlreadyExists { .. }
        | object_store::Error::NotFound { .. }
        | object_store::Error::Precondition { .. } => SyncError::LeaseLost,
        _ => store_failed(&e),
    }
}

fn legacy_cleanup() -> SyncError {
    corrupt(
        "S3 layout 1 cannot fence legacy writers during cleanup; push to a fresh prefix with layout 2",
    )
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
        remote
            .init_repo(
                RepoId::from_bytes([7; 16]),
                vec![1],
                vec![KeyFile::from_bytes(vec![4; 12])],
            )
            .await
            .unwrap();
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
