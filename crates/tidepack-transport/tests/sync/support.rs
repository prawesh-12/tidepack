//! Shared setup: two machines with stores of one repository, a remote in a
//! folder, and a remote wrapper that records everything the remote is
//! sent and can fail or race on cue.

use std::fs;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rand_chacha::ChaCha8Rng;
use rand_chacha::rand_core::{Rng, SeedableRng};
use tidepack_chunk::ChunkParams;
use tidepack_core::{ObjectId, RefName};
use tidepack_engine::{
    Checkout, Engine, Machine, NoProgress, SnapMethod, SnapOptions, SnapOutcome,
};
use tidepack_scan::ScanRules;
use tidepack_store::{
    CasOutcome, CasRequest, HiddenRef, InitParams, KeyFile, Lease, PackId, RemoteRef, RepoId,
    StorageSide, Store, StoreDirs,
};
use tidepack_testkit::TestEnv;
use tidepack_transport::proto::{Request, pack_row};
use tidepack_transport::{
    LocalRemote, PackPage, Remote, RemoteInfo, Result, ServeOptions, StreamRemote, SyncError,
    SyncTarget, serve,
};
use tokio::net::unix::pipe::{Receiver, Sender};

pub const REMOTE: &str = "origin";

pub fn main_ref() -> RefName {
    RefName::parse("main").unwrap()
}

/// How the tests reach the remote folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// `LocalRemote`, in this process.
    InProcess,
    /// `serve` on a thread, spoken to through a pipe pair by
    /// `StreamRemote`: every frame crosses a real byte stream.
    Wire,
    /// `S3Remote` over an in-memory object store, with conditional
    /// writes. No server process: the client-side remote runs in this
    /// process with the repository keys, as it does for a real bucket.
    S3,
}

/// A repository on machine A, a remote folder, and room for more machines.
pub struct World {
    pub env: TestEnv,
    identity: age::pq::Identity,
    pub a: Engine,
    pub ws: PathBuf,
    pub transport: Transport,
    /// The one in-memory bucket every S3 session in this world shares.
    s3_store: Arc<object_store::DynObjectStore>,
}

impl World {
    pub fn new() -> Self {
        Self::over(Transport::InProcess)
    }

    pub fn over(transport: Transport) -> Self {
        let env = TestEnv::new();
        let identity = age::pq::Identity::generate();
        let store = Store::init(
            &env.paths(),
            InitParams {
                workspace_name: "shop-api".to_owned(),
                chunk: ChunkParams::default(),
                recipients: vec![Box::new(identity.to_public())],
            },
        )
        .unwrap();
        let a = Engine::new(
            Arc::new(store),
            Machine {
                id: "aaaa0000aaaa0000aaaa0000aaaa0000".to_owned(),
                name: "laptop".to_owned(),
            },
        );
        let ws = env.workspace("a");
        Self {
            env,
            identity,
            a,
            ws,
            transport,
            s3_store: Arc::new(object_store::memory::InMemory::new()),
        }
    }

    /// A fresh S3 session over this world's bucket (S3 transport only).
    pub fn s3(&self) -> Arc<tidepack_transport::S3Remote> {
        Arc::new(tidepack_transport::S3Remote::from_store(
            self.s3_store.clone(),
            "",
            Some(self.a.store().crypto().clone()),
        ))
    }

    /// Advance just the stored marks and tombstones on this disposable remote
    /// so the real storage clock observes an elapsed grace period.
    pub async fn age_remote_gc(&self) {
        use object_store::{ObjectStoreExt, path::Path};
        if self.transport == Transport::S3 {
            let key = Path::from("config");
            let bytes = self
                .s3_store
                .get(&key)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            let mut control: serde_json::Value =
                serde_json::from_slice(bytes.strip_prefix(b"TPCF\x02").unwrap()).unwrap();
            for pack in control["repo"]["packs"]
                .as_object_mut()
                .unwrap()
                .values_mut()
            {
                for field in ["mark", "tombstone"] {
                    if pack[field].is_number() {
                        pack[field] = 0.into();
                    }
                }
            }
            let mut encoded = b"TPCF\x02".to_vec();
            serde_json::to_writer(&mut encoded, &control).unwrap();
            self.s3_store.put(&key, encoded.into()).await.unwrap();
        } else {
            rusqlite::Connection::open(self.remote_dirs().meta_db())
                .unwrap()
                .execute(
                    "UPDATE meta SET value=CAST('0' AS BLOB) WHERE key GLOB 'gc_mark:*'",
                    [],
                )
                .unwrap();
        }
    }

    pub fn identities(&self) -> Vec<Box<dyn age::Identity>> {
        vec![Box::new(self.identity.clone())]
    }

    pub fn repo_id(&self) -> RepoId {
        self.a.store().repo_id()
    }

    pub fn remote_home(&self) -> PathBuf {
        self.env.root.path().join("remote")
    }

    /// A new session with the remote folder, as a new connection would be.
    pub fn remote(&self) -> Arc<dyn Remote> {
        self.remote_at(&self.remote_home())
    }

    /// A new session with a remote rooted at `home`.
    pub fn remote_at(&self, home: &Path) -> Arc<dyn Remote> {
        match self.transport {
            Transport::InProcess => {
                Arc::new(LocalRemote::new(home, Some("remote-machine".to_owned())))
            }
            Transport::Wire => Arc::new(serve_on_thread(ServeOptions {
                root: home.to_path_buf(),
                read_only: false,
                machine_id: Some("remote-machine".to_owned()),
            })),
            Transport::S3 => self.s3(),
        }
    }

    pub fn remote_dirs(&self) -> StoreDirs {
        StoreDirs::at(self.remote_home().join(self.repo_id().to_string()))
    }

    pub fn remote_side(&self) -> StorageSide {
        StorageSide::open(self.remote_dirs(), self.repo_id())
            .unwrap()
            .unwrap()
    }

    /// The remote's folder opened as a store, with the key.
    pub fn open_remote(&self) -> Store {
        Store::open_dirs(self.remote_dirs(), self.repo_id(), &self.identities()).unwrap()
    }

    /// Another machine with an empty store of this repository, as `resume`
    /// makes one: the sealed config and the key files, nothing else.
    pub fn machine(&self, name: &str) -> Engine {
        let dirs = StoreDirs::at(
            self.env
                .root
                .path()
                .join(name)
                .join(self.repo_id().to_string()),
        );
        let store = self.a.store();
        StorageSide::init(
            dirs.clone(),
            self.repo_id(),
            &store.db().meta().sealed_config,
            &KeyFile::read_all(store.dirs()).unwrap(),
        )
        .unwrap();
        let store = Store::open_dirs(dirs, self.repo_id(), &self.identities()).unwrap();
        Engine::new(
            Arc::new(store),
            Machine {
                id: format!("{name:0>32}"),
                name: name.to_owned(),
            },
        )
    }
}

/// `serve` on its own thread, reading and writing a pipe pair, with a
/// `StreamRemote` on the other ends. The thread ends when the client
/// closes its side.
pub fn serve_on_thread(options: ServeOptions) -> StreamRemote {
    let (from_client, to_serve) = std::io::pipe().unwrap();
    let (from_serve, to_client) = std::io::pipe().unwrap();
    std::thread::spawn(move || {
        let mut input = from_client;
        let mut output = to_client;
        // A client that breaks the protocol ends the thread; the test
        // sees that through the client.
        let _ = serve(&mut input, &mut output, &options);
    });
    let reader = Receiver::from_owned_fd(OwnedFd::from(from_serve)).unwrap();
    let writer = Sender::from_owned_fd(OwnedFd::from(to_serve)).unwrap();
    StreamRemote::new(reader, writer, "test-remote")
}

pub fn target<'a>(engine: &'a Engine, name: &'a RefName) -> SyncTarget<'a> {
    SyncTarget {
        remote_name: REMOTE,
        ref_name: name,
        machine_id: &engine.machine().id,
        machine_name: &engine.machine().name,
    }
}

/// Snapshot `folder` onto `name`; returns the snapshot id.
pub fn snap_ref(engine: &Engine, folder: &Path, name: &RefName) -> ObjectId {
    let checkout = Checkout {
        path: folder.to_path_buf(),
        ref_name: name.clone(),
        rules: ScanRules::default(),
    };
    let options = SnapOptions {
        message: "test".to_owned(),
        method: SnapMethod::Hook,
        sessions: None,
        allow_empty: true,
    };
    match engine.snap(&checkout, options, &NoProgress).unwrap() {
        SnapOutcome::Created { id, .. } => id,
        other => panic!("expected a snapshot, got {other:?}"),
    }
}

pub fn snap(engine: &Engine, folder: &Path) -> ObjectId {
    snap_ref(engine, folder, &main_ref())
}

pub fn head(engine: &Engine, name: &RefName) -> Option<ObjectId> {
    engine
        .store()
        .db()
        .read_ref(name, engine.store().crypto())
        .unwrap()
        .map(|state| state.snapshot)
}

pub fn write(root: &Path, path: &str, content: &[u8]) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

pub fn random_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut bytes = vec![0u8; len];
    rng.fill_bytes(&mut bytes);
    bytes
}

/// Every object id in a store's index.
pub fn object_ids(store: &Store) -> Vec<ObjectId> {
    let conn = rusqlite::Connection::open(store.dirs().meta_db()).unwrap();
    let mut stmt = conn.prepare("SELECT id FROM objects").unwrap();
    stmt.query_map([], |row| row.get::<_, Vec<u8>>(0))
        .unwrap()
        .map(|id| ObjectId::from_bytes(id.unwrap().try_into().unwrap()))
        .collect()
}

/// The object ids inside a pack file's bytes, by its footer.
pub fn pack_objects(store: &Store, bytes: &[u8]) -> Vec<ObjectId> {
    let size = bytes.len() as u64;
    let shape =
        tidepack_store::check_pack_structure(&mut std::io::Cursor::new(bytes), size).unwrap();
    let start = shape.footer_offset as usize;
    let mut blob = shape.header.to_vec();
    blob.extend_from_slice(&bytes[start..start + shape.footer_len as usize]);
    let id = PackId(*blake3::hash(bytes).as_bytes());
    tidepack_store::open_remote_footer(store.crypto(), &id, size, &blob)
        .unwrap()
        .1
        .into_iter()
        .map(|entry| entry.id)
        .collect()
}

/// Wraps a remote: records each request as the wire would carry it (JSON
/// header, then body bytes), fails `put_pack` calls after the first
/// `fail_after`, and can move a ref just before the client's own
/// compare-and-swap.
pub struct Recorder {
    inner: Arc<dyn Remote>,
    pub log: Mutex<Vec<(String, Vec<u8>)>>,
    puts: AtomicUsize,
    fail_after: Option<usize>,
    /// Bytes of each `put_pack` that succeeded.
    pub landed: Mutex<Vec<Vec<u8>>>,
    race: Mutex<Option<CasRequest>>,
    /// Delay after a successful renewal, or refuse every renewal when absent.
    renewal_reply_delay: Option<Duration>,
    /// Artificial delay inside `put_pack` (heartbeat-loss tests).
    put_delay: Duration,
    /// A pack that vanishes from listings and `has_packs` after the
    /// first successful `put_pack`: simulates a gc deleting a pack
    /// the push has already counted on (verify-before-commit tests).
    vanish_target: Mutex<Option<PackId>>,
    vanish_armed: AtomicBool,
    /// Drop the next successful CAS reply instead of returning it.
    lose_cas_reply: AtomicBool,
    /// Run once after the next successful CAS on the inner remote.
    cas_ok_hook: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Recorder {
    pub fn new(inner: Arc<dyn Remote>) -> Arc<Self> {
        Self::failing(inner, None)
    }

    pub fn failing(inner: Arc<dyn Remote>, fail_after: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            log: Mutex::default(),
            puts: AtomicUsize::new(0),
            fail_after,
            landed: Mutex::default(),
            race: Mutex::default(),
            renewal_reply_delay: Some(Duration::ZERO),
            put_delay: Duration::ZERO,
            vanish_target: Mutex::default(),
            vanish_armed: AtomicBool::new(false),
            lose_cas_reply: AtomicBool::new(false),
            cas_ok_hook: Mutex::default(),
        })
    }

    pub fn stalled_lease(
        inner: Arc<dyn Remote>,
        put_delay: Duration,
        renewal_reply_delay: Option<Duration>,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            log: Mutex::default(),
            puts: AtomicUsize::new(0),
            fail_after: None,
            landed: Mutex::default(),
            race: Mutex::default(),
            renewal_reply_delay,
            put_delay,
            vanish_target: Mutex::default(),
            vanish_armed: AtomicBool::new(false),
            lose_cas_reply: AtomicBool::new(false),
            cas_ok_hook: Mutex::default(),
        })
    }

    /// After the first successful `put_pack`, `target` disappears from
    /// listings and `has_packs` results.
    pub fn vanishing(inner: Arc<dyn Remote>, target: PackId) -> Arc<Self> {
        let recorder = Self::failing(inner, None);
        *recorder.vanish_target.lock().unwrap() = Some(target);
        recorder
    }

    /// Apply `request` to the remote right before the next client CAS.
    pub fn race_next_cas(&self, request: CasRequest) {
        *self.race.lock().unwrap() = Some(request);
    }

    /// Apply the next client CAS on the inner remote, then lose its
    /// reply: the client sees a timeout for a change that landed.
    pub fn lose_next_cas_reply(&self) {
        self.lose_cas_reply.store(true, Ordering::SeqCst);
    }

    /// Run `hook` right after the next successful inner CAS.
    pub fn on_next_cas_ok(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        *self.cas_ok_hook.lock().unwrap() = Some(hook);
    }

    pub fn methods(&self) -> Vec<String> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .map(|(json, _)| {
                let value: serde_json::Value = serde_json::from_str(json).unwrap();
                value["t"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    /// Every byte the remote was sent, headers and bodies.
    pub fn all_bytes(&self) -> Vec<u8> {
        self.log
            .lock()
            .unwrap()
            .iter()
            .flat_map(|(json, body)| {
                json.as_bytes()
                    .iter()
                    .chain(body)
                    .copied()
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn record(&self, request: Request, body: Vec<u8>) {
        let json = serde_json::to_string(&request).unwrap();
        self.log.lock().unwrap().push((json, body));
    }
}

fn ids_body(ids: &[PackId]) -> Vec<u8> {
    ids.iter().flat_map(|id| id.0).collect()
}

fn len_prefixed<'a>(items: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(&(item.len() as u32).to_le_bytes());
        body.extend_from_slice(item);
    }
    body
}

#[async_trait::async_trait]
impl Remote for Recorder {
    async fn hello(&self, repo_id: RepoId) -> Result<RemoteInfo> {
        self.record(
            Request::Hello {
                protocol: tidepack_transport::PROTOCOL,
                tool_version: "test".to_owned(),
                repo_id: repo_id.to_string(),
            },
            Vec::new(),
        );
        self.inner.hello(repo_id).await
    }

    async fn init_repo(
        &self,
        repo_id: RepoId,
        sealed_config: Vec<u8>,
        key_files: Vec<KeyFile>,
    ) -> Result<()> {
        let body = len_prefixed(
            std::iter::once(sealed_config.as_slice())
                .chain(key_files.iter().map(|file| file.bytes.as_slice())),
        );
        self.record(
            Request::InitRepo {
                repo_id: repo_id.to_string(),
            },
            body,
        );
        self.inner
            .init_repo(repo_id, sealed_config, key_files)
            .await
    }

    async fn sealed_config(&self) -> Result<Vec<u8>> {
        self.record(Request::SealedConfig {}, Vec::new());
        self.inner.sealed_config().await
    }

    async fn key_files(&self) -> Result<Vec<KeyFile>> {
        self.record(Request::KeyFiles {}, Vec::new());
        self.inner.key_files().await
    }

    async fn put_key_file(&self, key_file: KeyFile) -> Result<()> {
        self.record(Request::PutKeyFile {}, key_file.bytes.clone());
        self.inner.put_key_file(key_file).await
    }

    async fn list_packs(&self, after: Option<PackId>) -> Result<PackPage> {
        self.record(
            Request::ListPacks {
                after: after.map(|id| id.to_string()),
            },
            Vec::new(),
        );
        let mut page = self.inner.list_packs(after).await?;
        if self.vanish_armed.load(Ordering::SeqCst) {
            let target = *self.vanish_target.lock().unwrap();
            if let Some(target) = target {
                page.packs.retain(|info| info.id != target);
            }
        }
        // The reply rows must survive the wire shape: each row the
        // client would decode must say the same pack, size and kind.
        for info in &page.packs {
            let (id, size, is_tree) = pack_row(info);
            assert_eq!(id, info.id.to_string());
            assert_eq!(size, info.size);
            assert_eq!(is_tree, info.is_tree);
        }
        Ok(page)
    }

    async fn has_packs(&self, ids: &[PackId]) -> Result<Vec<bool>> {
        self.record(
            Request::HasPacks {
                count: ids.len() as u32,
            },
            ids_body(ids),
        );
        let mut flags = self.inner.has_packs(ids).await?;
        if self.vanish_armed.load(Ordering::SeqCst) {
            let target = *self.vanish_target.lock().unwrap();
            for (flag, id) in flags.iter_mut().zip(ids) {
                if Some(*id) == target {
                    *flag = false;
                }
            }
        }
        Ok(flags)
    }

    async fn put_pack(&self, pack_id: PackId, bytes: Vec<u8>) -> Result<()> {
        let call = self.puts.fetch_add(1, Ordering::SeqCst);
        self.record(
            Request::PutPack {
                pack_id: pack_id.to_string(),
            },
            bytes.clone(),
        );
        if self.fail_after.is_some_and(|limit| call >= limit) {
            return Err(SyncError::Remote {
                code: tidepack_transport::proto::ErrorCode::Internal,
                message: "connection lost (injected)".to_owned(),
            });
        }
        if !self.put_delay.is_zero() {
            tokio::time::sleep(self.put_delay).await;
        }
        self.inner.put_pack(pack_id, bytes.clone()).await?;
        self.landed.lock().unwrap().push(bytes);
        if self.vanish_target.lock().unwrap().is_some() {
            self.vanish_armed.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    async fn get_footers(&self, ids: &[PackId]) -> Result<Vec<(PackId, Vec<u8>)>> {
        self.record(
            Request::GetFooters {
                count: ids.len() as u32,
            },
            ids_body(ids),
        );
        self.inner.get_footers(ids).await
    }

    async fn get_ranges(&self, pack: PackId, ranges: &[(u64, u32)]) -> Result<Vec<Vec<u8>>> {
        self.record(
            Request::GetRanges {
                pack_id: pack.to_string(),
                ranges: ranges.to_vec(),
            },
            Vec::new(),
        );
        self.inner.get_ranges(pack, ranges).await
    }

    async fn read_ref(&self, hidden: &HiddenRef) -> Result<Option<RemoteRef>> {
        self.record(
            Request::ReadRef {
                hidden: hidden.to_string(),
            },
            Vec::new(),
        );
        self.inner.read_ref(hidden).await
    }

    async fn list_refs(&self) -> Result<Vec<RemoteRef>> {
        self.record(Request::ListRefs {}, Vec::new());
        self.inner.list_refs().await
    }

    async fn cas_ref(&self, request: CasRequest) -> Result<CasOutcome> {
        let race = self.race.lock().unwrap().take();
        if let Some(race) = race {
            assert!(matches!(
                self.inner.cas_ref(race).await?,
                CasOutcome::Ok { .. }
            ));
        }
        self.record(
            Request::CasRef {
                hidden: request.hidden.to_string(),
                expect_version: request.expect_version,
                machine: request.machine.clone(),
                fence: request.fence,
                expect_new_fence: request.expect_new_fence,
                owner_change: request.owner_change.map(Into::into),
                force: request.force,
            },
            request.new_sealed.clone(),
        );
        let outcome = self.inner.cas_ref(request).await;
        if outcome.is_ok()
            && let Some(hook) = self.cas_ok_hook.lock().unwrap().take()
        {
            hook();
        }
        if outcome.is_ok() && self.lose_cas_reply.swap(false, Ordering::SeqCst) {
            return Err(SyncError::Timeout {
                host: "recorder".to_owned(),
            });
        }
        outcome
    }

    async fn acquire_upload_lease(&self, ttl: Duration) -> Result<Lease> {
        self.record(
            Request::LeaseAcquire {
                ttl_ms: ttl.as_millis() as u64,
            },
            Vec::new(),
        );
        self.inner.acquire_upload_lease(ttl).await
    }

    async fn renew_lease(&self, lease: &Lease, ttl: Duration) -> Result<Lease> {
        self.record(
            Request::LeaseRenew {
                lease_id: lease.id.clone(),
                ttl_ms: ttl.as_millis() as u64,
            },
            Vec::new(),
        );
        let Some(delay) = self.renewal_reply_delay else {
            return Err(SyncError::Remote {
                code: tidepack_transport::proto::ErrorCode::Internal,
                message: "renewal refused (injected)".to_owned(),
            });
        };
        let renewed = self.inner.renew_lease(lease, ttl).await?;
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        Ok(renewed)
    }

    async fn release_lease(&self, lease: Lease) -> Result<()> {
        self.record(
            Request::LeaseRelease {
                lease_id: lease.id.clone(),
            },
            Vec::new(),
        );
        self.inner.release_lease(lease).await
    }

    async fn gc_mark(&self, pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        self.inner.gc_mark(pack_ids).await
    }

    async fn gc_marks(&self, pack_ids: &[PackId]) -> Result<Vec<(PackId, u64)>> {
        self.inner.gc_marks(pack_ids).await
    }

    async fn cleanup_ready(&self) -> Result<()> {
        self.inner.cleanup_ready().await
    }

    async fn gc_sweep(
        &self,
        pack_ids: &[PackId],
        grace_ms: u64,
        expected_refs: &[u8; 32],
    ) -> Result<(Vec<PackId>, Vec<(PackId, String)>)> {
        self.inner.gc_sweep(pack_ids, grace_ms, expected_refs).await
    }

    async fn gc_delete_repo(
        &self,
        packs: &[u8; 32],
        grace_ms: u64,
        refs: &[u8; 32],
    ) -> Result<tidepack_store::storage::GcSweepOutcome> {
        self.inner.gc_delete_repo(packs, grace_ms, refs).await
    }
}
