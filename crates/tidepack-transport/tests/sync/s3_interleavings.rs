//! S3 contract schedules over an isolated InMemory store, including delayed
//! uploads and renewal, unordered listing and bounded response streams.

use super::{sealed_config, some_pack, world};
use futures::{
    StreamExt,
    stream::{self, BoxStream},
};
use object_store::path::Path;
use object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMode, PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tidepack_store::{KeyFile, storage::pack_set_digest};
use tidepack_transport::{Remote, S3Remote};
use tokio::sync::Notify;

#[derive(Debug, PartialEq, Eq)]
enum Scenario {
    Upload,
    Renewal,
    Inventory,
    ExtraChunk,
    Clock,
}

#[derive(Debug)]
struct FixtureStore {
    inner: Arc<object_store::DynObjectStore>,
    started: Notify,
    resume: Notify,
    fail_fence: AtomicBool,
    scenario: Scenario,
    offsets: Mutex<Vec<Path>>,
    control_gets: AtomicU64,
    advance_on: Mutex<Option<&'static str>>,
    clock_ms: AtomicU64,
}

impl FixtureStore {
    fn new(inner: Arc<object_store::DynObjectStore>, scenario: Scenario) -> Self {
        Self {
            inner,
            started: Notify::new(),
            resume: Notify::new(),
            fail_fence: AtomicBool::new(true),
            scenario,
            offsets: Mutex::new(Vec::new()),
            control_gets: AtomicU64::new(0),
            advance_on: Mutex::new(None),
            clock_ms: AtomicU64::new(0),
        }
    }
}

impl std::fmt::Display for FixtureStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("paused S3 upload")
    }
}

#[async_trait::async_trait]
impl ObjectStore for FixtureStore {
    async fn put_opts(
        &self,
        path: &Path,
        payload: PutPayload,
        options: PutOptions,
    ) -> Result<PutResult> {
        if self.scenario == Scenario::Upload
            && path.as_ref().ends_with(".pack")
            && !matches!(options.mode, PutMode::Create)
            && self.fail_fence.swap(false, Ordering::SeqCst)
        {
            return Err(object_store::Error::Generic {
                store: "fixture",
                source: std::io::Error::other("interrupted retirement").into(),
            });
        }
        if (self.scenario == Scenario::Upload
            && path.as_ref().ends_with(".pack")
            && matches!(options.mode, PutMode::Create))
            || (self.scenario == Scenario::Renewal
                && path.as_ref().starts_with("leases/")
                && matches!(options.mode, PutMode::Update(_)))
        {
            self.started.notify_one();
            tokio::time::timeout(Duration::from_secs(5), self.resume.notified())
                .await
                .map_err(|error| object_store::Error::Generic {
                    store: "fixture request was not released",
                    source: Box::new(error),
                })?;
        }
        let mut delayed = false;
        if self.scenario == Scenario::Clock && path.as_ref() == "config" {
            let mut armed = self.advance_on.lock().unwrap();
            if let Some(kind) = *armed {
                let bytes: Vec<_> = payload.iter().flat_map(|b| b.iter().copied()).collect();
                let record: serde_json::Value =
                    serde_json::from_slice(bytes.strip_prefix(b"TPCF\x02").unwrap()).unwrap();
                let repo = &record["repo"];
                delayed = repo["pending"]["kind"].as_str() == Some(kind)
                    || repo["packs"].as_object().is_some_and(|rows| {
                        rows.values()
                            .any(|row| row[kind].as_u64() == Some(u64::MAX))
                    });
                if delayed {
                    *armed = None;
                }
            }
        }
        let written = self.inner.put_opts(path, payload, options).await?;
        if delayed {
            self.clock_ms.fetch_add(2 * 3600 * 1000, Ordering::SeqCst);
        }
        Ok(written)
    }
    async fn get_opts(&self, path: &Path, options: GetOptions) -> Result<GetResult> {
        if path.as_ref() == "config" && !options.head {
            self.control_gets.fetch_add(1, Ordering::SeqCst);
        }
        let mut result = self.inner.get_opts(path, options).await?;
        if self.scenario == Scenario::Clock && path.as_ref() == "config" {
            result.meta.last_modified +=
                Duration::from_millis(self.clock_ms.load(Ordering::SeqCst));
        }
        if self.scenario != Scenario::ExtraChunk || path.as_ref() != "config" {
            return Ok(result);
        }
        let meta = result.meta.clone();
        let range = result.range.clone();
        let attributes = result.attributes.clone();
        let extensions = result.extensions.clone();
        let chunks = result
            .into_stream()
            .chain(stream::once(async { Ok(vec![0].into()) }));
        Ok(GetResult {
            meta,
            range,
            attributes,
            extensions,
            payload: object_store::GetResultPayload::Stream(chunks.boxed()),
        })
    }
    async fn put_multipart_opts(
        &self,
        path: &Path,
        options: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(path, options).await
    }
    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        let rows = self.inner.list(prefix);
        if self.scenario != Scenario::Inventory {
            return rows;
        }
        stream::once(async move {
            let mut rows = rows.collect::<Vec<_>>().await;
            rows.reverse();
            stream::iter(rows)
        })
        .flatten()
        .boxed()
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, Result<ObjectMeta>> {
        self.offsets.lock().unwrap().push(offset.clone());
        self.inner.list_with_offset(prefix, offset)
    }
    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }
    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }
    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

#[tokio::test]
async fn interrupted_teardown_fences_staged_upload_across_recreation() {
    let world = world();
    let (pack, bytes) = some_pack(&super::world());
    let normal = world.s3();
    let store = Arc::new(FixtureStore::new(
        normal.object_store().clone(),
        Scenario::Upload,
    ));
    let client = || Arc::new(S3Remote::from_store(store.clone(), "", None));
    let stale_initializer = client();
    let uploader = client();
    let dropper = client();
    let id = world.repo_id();
    let keys = KeyFile::read_all(world.a.store().dirs()).unwrap();
    assert!(!stale_initializer.hello(id).await.unwrap().exists);
    uploader.hello(id).await.unwrap();
    uploader
        .init_repo(id, sealed_config(&world), keys.clone())
        .await
        .unwrap();
    dropper.hello(id).await.unwrap();
    let main = crate::support::main_ref();
    crate::support::write(&world.ws, "live.txt", b"live before teardown");
    crate::support::snap(&world.a, &world.ws);
    tidepack_transport::push(
        world.a.store(),
        normal.clone(),
        &crate::support::target(&world.a, &main),
        Default::default(),
    )
    .await
    .unwrap();
    let ids: Vec<_> = normal
        .list_packs(None)
        .await
        .unwrap()
        .packs
        .into_iter()
        .map(|p| p.id)
        .collect();
    normal.gc_mark(&ids).await.unwrap();
    world.age_remote_gc().await;
    assert_eq!(normal.list_refs().await.unwrap().len(), 1);
    let refs = dropper.cleanup_refs().await.unwrap();
    let packs = pack_set_digest(&ids);
    let foreign = Path::from("another-repo/notes.txt");
    store
        .put(&foreign, b"keep".as_slice().into())
        .await
        .unwrap();
    let upload = tokio::spawn(async move { uploader.put_pack(pack, bytes).await });
    store.started.notified().await;
    assert!(dropper.gc_delete_repo(&packs, 0, &refs).await.is_err());
    assert!(normal.list_refs().await.unwrap().is_empty());
    assert!(normal.list_packs(None).await.unwrap().packs.is_empty());
    let retry = client();
    assert!(retry.hello(id).await.unwrap().exists);
    assert!(
        retry
            .acquire_upload_lease(std::time::Duration::from_secs(60))
            .await
            .is_err()
    );
    retry.gc_delete_repo(&packs, 0, &refs).await.unwrap();
    assert!(!normal.hello(id).await.unwrap().exists);
    assert!(
        stale_initializer
            .init_repo(id, sealed_config(&world), keys.clone())
            .await
            .is_err()
    );
    normal
        .init_repo(id, sealed_config(&world), keys)
        .await
        .unwrap();
    store.resume.notify_one();
    assert!(upload.await.unwrap().is_err());
    assert!(normal.list_packs(None).await.unwrap().packs.is_empty());
    assert!(dropper.gc_delete_repo(&packs, 0, &refs).await.is_err());
    assert_eq!(
        &store.get(&foreign).await.unwrap().bytes().await.unwrap()[..],
        b"keep"
    );
    let payloads = store.list(Some(&Path::from("tidepack-v2")));
    let objects = futures::TryStreamExt::try_collect::<Vec<_>>(payloads)
        .await
        .unwrap();
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].size, 0);
}

async fn legacy_store(
    world: &crate::support::World,
    scenario: Scenario,
) -> (Arc<FixtureStore>, Arc<S3Remote>) {
    let raw = world.s3().object_store().clone();
    let mut config = b"TPCF\x01".to_vec();
    config.extend_from_slice(world.repo_id().as_bytes());
    config.extend_from_slice(&sealed_config(world));
    raw.put(&Path::from("config"), config.into()).await.unwrap();
    let fixture = Arc::new(FixtureStore::new(raw, scenario));
    let remote = Arc::new(S3Remote::from_store(fixture.clone(), "", None));
    (fixture, remote)
}

#[tokio::test]
async fn late_legacy_renewal_stays_expired_after_retry() {
    let world = world();
    let (fixture, remote) = legacy_store(&world, Scenario::Renewal).await;
    remote.hello(world.repo_id()).await.unwrap();
    let lease = remote
        .acquire_upload_lease(Duration::from_secs(1))
        .await
        .unwrap();
    let renewal = tokio::spawn({
        let remote = remote.clone();
        let lease = lease.clone();
        async move { remote.renew_lease(&lease, Duration::from_secs(60)).await }
    });
    tokio::time::timeout(Duration::from_secs(4), fixture.started.notified())
        .await
        .unwrap();
    // The in-memory server and the fixture use the same clock. Release the
    // real conditional write only after the returned server deadline.
    let deadline = std::time::UNIX_EPOCH + Duration::from_millis(lease.expires_ms);
    tokio::time::sleep(
        deadline
            .duration_since(std::time::SystemTime::now())
            .unwrap_or_default()
            + Duration::from_millis(5),
    )
    .await;
    fixture.resume.notify_one();
    assert!(matches!(
        renewal.await.unwrap(),
        Err(tidepack_transport::SyncError::LeaseLost)
    ));
    assert!(matches!(
        remote.renew_lease(&lease, Duration::from_secs(60)).await,
        Err(tidepack_transport::SyncError::LeaseLost)
    ));
    remote.release_lease(lease).await.unwrap();
}

#[tokio::test]
async fn unordered_legacy_indexes_page_in_pack_order() {
    use tidepack_store::{PackId, storage::LIST_PAGE};
    let world = world();
    let (fixture, remote) = legacy_store(&world, Scenario::Inventory).await;
    remote.hello(world.repo_id()).await.unwrap();
    let mut expected = Vec::new();
    // The listing reads catalog IDs, sizes and the eight-byte pack header.
    // Keep only that catalog fixture here; sync round trips own pack contents.
    for n in 0..LIST_PAGE + 3 {
        let mut id = [0; 32];
        id[24..].copy_from_slice(&(n as u64).to_be_bytes());
        let id = PackId(id);
        let name = id.to_string();
        fixture
            .inner
            .put(&Path::from(format!("index/{name}.idx")), vec![0; 8].into())
            .await
            .unwrap();
        fixture
            .inner
            .put(
                &Path::from(format!("packs/{}/{name}.pack", &name[..2])),
                b"TPPK\x01\x01\x00\x00".as_slice().into(),
            )
            .await
            .unwrap();
        expected.push(id);
    }
    let page = remote.list_packs(None).await.unwrap();
    assert!(page.more);
    assert_eq!(
        page.packs.iter().map(|p| p.id).collect::<Vec<_>>(),
        expected[..LIST_PAGE]
    );
    let last = page.packs.last().unwrap().id;
    let tail = remote.list_packs(Some(last)).await.unwrap();
    assert!(!tail.more);
    assert_eq!(
        tail.packs.iter().map(|p| p.id).collect::<Vec<_>>(),
        expected[LIST_PAGE..]
    );
    assert_eq!(
        *fixture.offsets.lock().unwrap(),
        [Path::from(format!("index/{last}.idx"))]
    );
}

#[tokio::test]
async fn config_get_refuses_an_extra_stream_chunk() {
    let world = world();
    let (_, remote) = legacy_store(&world, Scenario::ExtraChunk).await;
    let error = remote.hello(world.repo_id()).await.unwrap_err();
    assert!(
        error.to_string().contains("exceeds the requested length"),
        "{error}"
    );
}

#[tokio::test]
async fn control_put_time_governs_publication_and_grace() {
    use tidepack_transport::{SyncError, push};
    let world = world();
    let fixture = Arc::new(FixtureStore::new(
        world.s3().object_store().clone(),
        Scenario::Clock,
    ));
    let remote = Arc::new(S3Remote::from_store(
        fixture.clone(),
        "",
        Some(world.a.store().crypto().clone()),
    ));
    crate::support::write(&world.ws, "benign.txt", b"fixture");
    crate::support::snap(&world.a, &world.ws);
    let main = crate::support::main_ref();
    *fixture.advance_on.lock().unwrap() = Some("ref");
    let pushed = push(
        world.a.store(),
        remote.clone(),
        &crate::support::target(&world.a, &main),
        tidepack_transport::PushOptions {
            lease_ttl: Duration::from_secs(60),
            ..Default::default()
        },
    )
    .await;
    assert!(matches!(pushed, Err(SyncError::LeaseLost)), "{pushed:?}");
    assert!(remote.list_refs().await.unwrap().is_empty());

    let ttl = Duration::from_secs(60);
    let lease = remote.acquire_upload_lease(ttl).await.unwrap();
    *fixture.advance_on.lock().unwrap() = Some("lease");
    assert!(matches!(
        remote.renew_lease(&lease, ttl).await,
        Err(SyncError::LeaseLost)
    ));
    assert!(matches!(
        remote.renew_lease(&lease, ttl).await,
        Err(SyncError::LeaseLost)
    ));
    remote.release_lease(lease).await.unwrap();

    let pack = remote.list_packs(None).await.unwrap().packs[0].id;
    let refs = tidepack_store::storage::ref_set_digest(&[]);
    *fixture.advance_on.lock().unwrap() = Some("mark");
    remote.gc_mark(&[pack]).await.unwrap();
    assert_eq!(
        remote.gc_sweep(&[pack], 0, &refs).await.unwrap().1,
        [(pack, "grace".to_string())]
    );
    world.age_remote_gc().await;
    *fixture.advance_on.lock().unwrap() = Some("tombstone");
    let first = remote.gc_sweep(&[pack], 0, &refs).await.unwrap();
    assert_eq!(first.1, [(pack, "tombstoned".to_string())]);
    let same_time = remote.gc_sweep(&[pack], 0, &refs).await.unwrap();
    assert_eq!(same_time, first);
    assert!(fixture.advance_on.lock().unwrap().is_none());
}

#[tokio::test]
async fn managed_inventory_reuses_only_the_same_control_revision() {
    use tidepack_store::storage::LIST_PAGE;
    let world = world();
    let stored = world.s3();
    stored.hello(world.repo_id()).await.unwrap();
    stored
        .init_repo(
            world.repo_id(),
            sealed_config(&world),
            KeyFile::read_all(world.a.store().dirs()).unwrap(),
        )
        .await
        .unwrap();
    // Seed the public directory and physical headers directly. This exercises
    // full-sized pages without rewriting the directory after every header.
    let raw = stored.object_store();
    let path = Path::from("config");
    let bytes = raw.get(&path).await.unwrap().bytes().await.unwrap();
    let mut control: serde_json::Value = serde_json::from_slice(&bytes[5..]).unwrap();
    let generation: [u8; 16] =
        serde_json::from_value(control["repo"]["incarnation"].clone()).unwrap();
    let base = format!("tidepack-v2/{}/data", hex::encode(generation));
    let last = LIST_PAGE + 1;
    for n in 0..=last {
        let location = (n as u128).to_be_bytes();
        raw.put(
            &Path::from(format!("{base}/{}.pack", hex::encode(location))),
            b"TPPK\x01\x01\x00\x00".as_slice().into(),
        )
        .await
        .unwrap();
        control["repo"]["packs"][format!("{n:064x}")] = serde_json::json!({
            "location": location, "size": 8, "tree": false,
            "footer_offset": 8, "footer_len": 0, "mark": null, "tombstone": null
        });
    }
    let encode = |control: &serde_json::Value| {
        let mut bytes = b"TPCF\x02".to_vec();
        serde_json::to_writer(&mut bytes, control).unwrap();
        PutPayload::from(bytes)
    };
    raw.put(&path, encode(&control)).await.unwrap();
    let fixture = Arc::new(FixtureStore::new(raw.clone(), Scenario::Inventory));
    let remote = S3Remote::from_store(fixture.clone(), "", None);
    remote.hello(world.repo_id()).await.unwrap();
    let page = remote.list_packs(None).await.unwrap();
    assert!(page.more);
    let after = page.packs.last().unwrap().id;
    let count = fixture.control_gets.load(Ordering::SeqCst);
    assert_eq!(remote.list_packs(Some(after)).await.unwrap().packs.len(), 2);
    assert_eq!(fixture.control_gets.load(Ordering::SeqCst), count);
    let page = remote.list_packs(None).await.unwrap();
    assert!(page.more);
    let count = fixture.control_gets.load(Ordering::SeqCst);
    control["repo"]["packs"]
        .as_object_mut()
        .unwrap()
        .remove(&format!("{last:064x}"))
        .unwrap();
    raw.put(&path, encode(&control)).await.unwrap();
    let tail = remote.list_packs(Some(after)).await.unwrap();
    assert_eq!(tail.packs.len(), 1);
    assert_eq!(fixture.control_gets.load(Ordering::SeqCst), count + 1);
}
