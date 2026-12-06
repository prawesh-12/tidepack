//! S3-specific behaviour on top of the shared sync suite: the config
//! object, `.idx` closure, the data-before-trees barrier, exact range
//! replies, and what a bucket can read.

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::StreamExt;
use object_store::path::Path as ObjPath;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, UpdateVersion};
use tidepack_core::RefName;
use tidepack_store::{KeyFile, PackId};
use tidepack_transport::{PackPage, PushOptions, Remote, S3Remote, SyncTarget, push};

use crate::support::{Transport, World, object_ids, snap, target, write};

fn world() -> World {
    World::over(Transport::S3)
}

/// The sealed config, read in one statement so no lock guard is held
/// across an await.
fn sealed_config(world: &World) -> Vec<u8> {
    world.a.store().db().meta().sealed_config.clone()
}

/// A pack from machine A's store, as bytes.
fn some_pack(world: &World) -> (PackId, Vec<u8>) {
    write(&world.ws, "a.txt", b"hello");
    snap(&world.a, &world.ws);
    let packs = world.a.store().dirs().packs();
    let path = fs::read_dir(&packs)
        .unwrap()
        .flat_map(|dir| fs::read_dir(dir.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .next()
        .unwrap();
    let bytes = fs::read(&path).unwrap();
    (PackId(*blake3::hash(&bytes).as_bytes()), bytes)
}

#[tokio::test]
async fn init_then_hello() {
    let world = world();
    let remote = world.s3();
    let store = world.a.store();
    let info = remote.hello(world.repo_id()).await.unwrap();
    assert!(!info.exists);
    assert_eq!(info.protocol, tidepack_transport::PROTOCOL);
    remote
        .init_repo(
            world.repo_id(),
            sealed_config(&world),
            KeyFile::read_all(store.dirs()).unwrap(),
        )
        .await
        .unwrap();
    // A fresh session sees the repository.
    let again = world.s3();
    let info = again.hello(world.repo_id()).await.unwrap();
    assert!(info.exists);
    assert_eq!(again.sealed_config().await.unwrap(), sealed_config(&world));
    assert_eq!(
        again.key_files().await.unwrap(),
        KeyFile::read_all(store.dirs()).unwrap()
    );
}

/// A pack object with no `.idx` beside it does not count as present: a
/// pusher that stopped between the two writes sent nothing usable.
#[tokio::test]
async fn idx_written_after_pack() {
    let world = world();
    let (id, bytes) = some_pack(&world);
    let remote = world.s3();
    remote.hello(world.repo_id()).await.unwrap();
    let store = world.a.store();
    remote
        .init_repo(
            world.repo_id(),
            sealed_config(&world),
            KeyFile::read_all(store.dirs()).unwrap(),
        )
        .await
        .unwrap();
    let text = id.to_string();
    let pack_path = ObjPath::from(format!("packs/{}/{}.pack", &text[..2], text));
    remote
        .object_store()
        .put(&pack_path, object_store::PutPayload::from(bytes.clone()))
        .await
        .unwrap();
    assert_eq!(remote.has_packs(&[id]).await.unwrap(), vec![false]);
    assert!(remote.list_packs(None).await.unwrap().packs.is_empty());
    // The full put lands the pack and then its index.
    remote.put_pack(id, bytes).await.unwrap();
    assert_eq!(remote.has_packs(&[id]).await.unwrap(), vec![true]);
    let page: PackPage = remote.list_packs(None).await.unwrap();
    assert_eq!(page.packs.len(), 1);
    assert_eq!(page.packs[0].id, id);
}

/// Wraps an S3 remote and checks, at the moment the first tree pack is
/// put, that every data pack seen so far already has its `.idx`.
struct BarrierCheck {
    inner: Arc<S3Remote>,
    data_packs: Mutex<Vec<PackId>>,
    violations: Mutex<Vec<PackId>>,
}

#[async_trait::async_trait]
impl Remote for BarrierCheck {
    async fn hello(
        &self,
        repo_id: tidepack_store::RepoId,
    ) -> tidepack_transport::Result<tidepack_transport::RemoteInfo> {
        self.inner.hello(repo_id).await
    }
    async fn init_repo(
        &self,
        repo_id: tidepack_store::RepoId,
        sealed_config: Vec<u8>,
        key_files: Vec<KeyFile>,
    ) -> tidepack_transport::Result<()> {
        self.inner
            .init_repo(repo_id, sealed_config, key_files)
            .await
    }
    async fn sealed_config(&self) -> tidepack_transport::Result<Vec<u8>> {
        self.inner.sealed_config().await
    }
    async fn key_files(&self) -> tidepack_transport::Result<Vec<KeyFile>> {
        self.inner.key_files().await
    }
    async fn put_key_file(&self, key_file: KeyFile) -> tidepack_transport::Result<()> {
        self.inner.put_key_file(key_file).await
    }
    async fn list_packs(&self, after: Option<PackId>) -> tidepack_transport::Result<PackPage> {
        self.inner.list_packs(after).await
    }
    async fn has_packs(&self, ids: &[PackId]) -> tidepack_transport::Result<Vec<bool>> {
        self.inner.has_packs(ids).await
    }
    async fn put_pack(&self, pack_id: PackId, bytes: Vec<u8>) -> tidepack_transport::Result<()> {
        let is_tree = bytes.get(5).is_some_and(|flags| flags & 2 != 0);
        if is_tree {
            let seen = self.data_packs.lock().unwrap().clone();
            if !seen.is_empty() {
                let present = self.inner.has_packs(&seen).await.unwrap_or_default();
                for (id, ok) in seen.iter().zip(present) {
                    if !ok {
                        self.violations.lock().unwrap().push(*id);
                    }
                }
            }
        } else {
            self.data_packs.lock().unwrap().push(pack_id);
        }
        self.inner.put_pack(pack_id, bytes).await
    }
    async fn get_footers(
        &self,
        ids: &[PackId],
    ) -> tidepack_transport::Result<Vec<(PackId, Vec<u8>)>> {
        self.inner.get_footers(ids).await
    }
    async fn get_ranges(
        &self,
        pack: PackId,
        ranges: &[(u64, u32)],
    ) -> tidepack_transport::Result<Vec<Vec<u8>>> {
        self.inner.get_ranges(pack, ranges).await
    }
    async fn read_ref(
        &self,
        hidden: &tidepack_store::HiddenRef,
    ) -> tidepack_transport::Result<Option<tidepack_store::RemoteRef>> {
        self.inner.read_ref(hidden).await
    }
    async fn list_refs(&self) -> tidepack_transport::Result<Vec<tidepack_store::RemoteRef>> {
        self.inner.list_refs().await
    }
    async fn cas_ref(
        &self,
        request: tidepack_store::CasRequest,
    ) -> tidepack_transport::Result<tidepack_store::CasOutcome> {
        self.inner.cas_ref(request).await
    }
    async fn acquire_upload_lease(
        &self,
        ttl: Duration,
    ) -> tidepack_transport::Result<tidepack_store::Lease> {
        self.inner.acquire_upload_lease(ttl).await
    }
    async fn renew_lease(
        &self,
        lease: &tidepack_store::Lease,
        ttl: Duration,
    ) -> tidepack_transport::Result<tidepack_store::Lease> {
        self.inner.renew_lease(lease, ttl).await
    }
    async fn release_lease(&self, lease: tidepack_store::Lease) -> tidepack_transport::Result<()> {
        self.inner.release_lease(lease).await
    }
}

/// No tree pack goes up before every data pack's index is in the bucket.
#[tokio::test]
async fn tree_upload_waits_for_data_idx() {
    let world = world();
    write(&world.ws, "a.txt", b"hello");
    write(&world.ws, "dir/b.txt", b"world");
    snap(&world.a, &world.ws);
    let barrier = Arc::new(BarrierCheck {
        inner: world.s3(),
        data_packs: Mutex::new(Vec::new()),
        violations: Mutex::new(Vec::new()),
    });
    let remote: Arc<dyn Remote> = barrier.clone();
    push(
        world.a.store(),
        remote,
        &target(&world.a, &crate::support::main_ref()),
        PushOptions::default(),
    )
    .await
    .unwrap();
    assert!(
        !barrier.data_packs.lock().unwrap().is_empty(),
        "no data pack crossed"
    );
    assert!(
        barrier.violations.lock().unwrap().is_empty(),
        "a tree pack went up before a data pack's index: {:?}",
        barrier.violations.lock().unwrap()
    );
}

/// Range replies are exactly the ranges asked for, and a range past the
/// end of the pack is refused rather than answered short.
#[tokio::test]
async fn get_ranges_exact_lengths() {
    let world = world();
    let (id, bytes) = some_pack(&world);
    let remote = world.s3();
    remote.hello(world.repo_id()).await.unwrap();
    let store = world.a.store();
    remote
        .init_repo(
            world.repo_id(),
            sealed_config(&world),
            KeyFile::read_all(store.dirs()).unwrap(),
        )
        .await
        .unwrap();
    remote.put_pack(id, bytes.clone()).await.unwrap();
    let ranges = [(0u64, 8u32), (16, 32), (100, 7)];
    let replies = remote.get_ranges(id, &ranges).await.unwrap();
    assert_eq!(replies.len(), ranges.len());
    for ((offset, len), reply) in ranges.iter().zip(&replies) {
        assert_eq!(reply.len(), *len as usize);
        assert_eq!(
            reply.as_slice(),
            &bytes[*offset as usize..*offset as usize + *len as usize]
        );
    }
    let past = [(bytes.len() as u64 - 2, 100)];
    assert!(remote.get_ranges(id, &past).await.is_err());
}

/// The bucket's objects and keys together reveal nothing a key holder
/// would recognise.
#[tokio::test]
async fn bucket_is_unreadable_without_key() {
    let world = world();
    let secret_ref = RefName::parse("feature/quiet-zebra-refname").unwrap();
    let names = ["quiet-walrus-filename.txt", "quiet-heron-dirname"];
    let content = b"quiet-otter-file-content-0123456789";
    write(&world.ws, names[0], content);
    write(&world.ws, &format!("{}/inner.txt", names[1]), content);
    write(
        &world.ws,
        "big.bin",
        &crate::support::random_bytes(5, 200_000),
    );
    crate::support::snap_ref(&world.a, &world.ws, &secret_ref);
    let remote = world.s3();
    let target = SyncTarget {
        remote_name: "origin",
        ref_name: &secret_ref,
        machine_id: &world.a.machine().id,
        machine_name: &world.a.machine().name,
    };
    push(
        world.a.store(),
        remote.clone(),
        &target,
        PushOptions::default(),
    )
    .await
    .unwrap();

    let mut needles: Vec<Vec<u8>> = vec![
        secret_ref.as_str().as_bytes().to_vec(),
        names[0].as_bytes().to_vec(),
        names[1].as_bytes().to_vec(),
        content.to_vec(),
        b"shop-api".to_vec(),
        b"laptop".to_vec(),
        world.ws.as_os_str().as_encoded_bytes().to_vec(),
    ];
    let ids = object_ids(world.a.store());
    assert!(ids.len() > 4);
    for id in ids {
        needles.push(id.as_bytes().to_vec());
        needles.push(id.to_string().into_bytes());
    }
    let mut haystacks: Vec<(String, Vec<u8>)> = Vec::new();
    let mut stream = remote.object_store().list(None);
    while let Some(meta) = stream.next().await {
        let meta = meta.unwrap();
        let key = meta.location.to_string();
        let bytes = remote
            .object_store()
            .get(&meta.location)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap()
            .to_vec();
        haystacks.push((format!("{key} (key)"), key.clone().into_bytes()));
        haystacks.push((key, bytes));
    }
    assert!(
        haystacks.len() > 6,
        "the bucket stored packs, keys and refs"
    );
    for (where_, bytes) in &haystacks {
        for needle in &needles {
            assert!(
                !bytes.windows(needle.len()).any(|window| window == needle),
                "{where_} contains {:?}",
                String::from_utf8_lossy(needle)
            );
        }
    }
}

/// S3 gc respects both the grace period (by the bucket's clock) and
/// upload leases taken before the marks.
#[tokio::test]
async fn s3_gc_respects_leases_and_grace() {
    let world = world();
    let (id, bytes) = some_pack(&world);
    let remote = world.s3();
    remote.hello(world.repo_id()).await.unwrap();
    let store = world.a.store();
    remote
        .init_repo(
            world.repo_id(),
            sealed_config(&world),
            tidepack_store::KeyFile::read_all(store.dirs()).unwrap(),
        )
        .await
        .unwrap();
    remote.put_pack(id, bytes).await.unwrap();
    let lease = remote
        .acquire_upload_lease(std::time::Duration::from_secs(3600))
        .await
        .unwrap();
    let marks = remote.gc_mark(&[id]).await.unwrap();
    assert_eq!(marks.len(), 1);
    let (deleted, kept) = remote.gc_sweep(&[id], 24 * 3600 * 1000).await.unwrap();
    assert!(deleted.is_empty());
    assert_eq!(kept, vec![(id, "grace".to_owned())]);
    let (deleted, kept) = remote.gc_sweep(&[id], 0).await.unwrap();
    assert!(deleted.is_empty());
    assert_eq!(kept, vec![(id, "lease".to_owned())]);
    remote.release_lease(lease).await.unwrap();
    let (deleted, kept) = remote.gc_sweep(&[id], 0).await.unwrap();
    assert_eq!(deleted, vec![id]);
    assert!(kept.is_empty());
    assert_eq!(remote.has_packs(&[id]).await.unwrap(), vec![false]);
}

/// The server behind the object store must reject conditional writes
/// that do not hold; when it does not, the server is unsuitable, not the
/// code. (Run against the in-memory store here, and against MinIO in the
/// Docker tests.)
#[tokio::test]
async fn s3_server_supports_conditional_writes() {
    let world = world();
    let store = world.s3().object_store().clone();
    let path = ObjPath::from("conformance/probe");
    store
        .put_opts(
            &path,
            object_store::PutPayload::from_static(b"one"),
            PutMode::Create.into(),
        )
        .await
        .unwrap();
    match store
        .put_opts(
            &path,
            object_store::PutPayload::from_static(b"two"),
            PutMode::Create.into(),
        )
        .await
    {
        Err(object_store::Error::AlreadyExists { .. }) => {}
        other => panic!(
            "this server does not support conditional writes (create-only was accepted: {other:?}); \
             the server is unsuitable for Tidepack remotes"
        ),
    }
    match store
        .put_opts(
            &path,
            object_store::PutPayload::from_static(b"two"),
            PutMode::Update(UpdateVersion {
                e_tag: Some("\"not-the-etag\"".to_owned()),
                version: None,
            })
            .into(),
        )
        .await
    {
        Err(object_store::Error::Precondition { .. }) => {}
        other => panic!(
            "this server does not support conditional writes (a wrong-ETag update was accepted: \
             {other:?}); the server is unsuitable for Tidepack remotes"
        ),
    }
}
