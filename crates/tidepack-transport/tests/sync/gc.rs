//! Client-driven gc on remotes, over every transport: the client
//! marks from its key, the remote enforces grace and leases itself.

use std::time::Duration;

use tidepack_core::Entry;
use tidepack_store::gc::RetentionPolicy;
use tidepack_transport::{gc_remote, pull, push};

use crate::support::{Transport, World, main_ref, snap, target, write};

fn keep_last_one() -> RetentionPolicy {
    RetentionPolicy {
        keep_last: 1,
        keep_hourly: 0,
        keep_daily: 0,
    }
}

/// A repository one pack larger than a wire page must receive the same
/// deletion result as a small one. Each pack is real and independently sealed.
#[tokio::test]
#[ignore = "creates and reclaims 10,001 real packs twice"]
async fn cleanup_spans_wire_pages() {
    use tidepack_chunk::Compression;
    use tidepack_core::ObjectKind;
    use tidepack_store::{KeyFile, PackWriter, StorageSide, crypto::seal_object};
    use tidepack_transport::delete_remote_repo;

    const PACKS: usize = 10_001;
    for teardown in [false, true] {
        let world = World::over(Transport::Wire);
        let store = world.a.store();
        let mut side = StorageSide::init(
            world.remote_dirs(),
            store.repo_id(),
            &store.db().meta().sealed_config,
            &KeyFile::read_all(store.dirs()).unwrap(),
        )
        .unwrap();
        let crypto = store.crypto();
        let plain = b"small unreferenced chunk";
        let id = crypto.keys.id_key().for_chunk(plain);
        let sealed = seal_object(
            &crypto.keys,
            store.repo_id(),
            &id,
            ObjectKind::Chunk,
            Compression::None,
            plain.len() as u32,
            plain,
        )
        .unwrap();
        let mut expected = std::collections::HashSet::new();
        let mut bytes = 0;
        for _ in 0..PACKS {
            let mut writer = PackWriter::create(store.dirs(), false, crypto.clone()).unwrap();
            writer.append(id, ObjectKind::Chunk, &sealed).unwrap();
            let upload = writer.finish_for_upload().unwrap();
            let pack = upload.pack();
            side.put_pack(pack.id, &mut std::fs::File::open(upload.path()).unwrap())
                .unwrap();
            expected.insert(pack.id);
            bytes += pack.size;
        }
        drop(side);
        let main = main_ref();
        let target = target(&world.a, &main);
        let remote = world.remote();
        let policy = keep_last_one();
        let pending = if teardown {
            delete_remote_repo(store, remote.as_ref(), store.repo_id(), u64::MAX)
                .await
                .unwrap()
        } else {
            gc_remote(store, remote.as_ref(), &target, &policy, u64::MAX, false)
                .await
                .unwrap()
        };
        assert_eq!((pending.marked.len(), pending.kept.len()), (PACKS, PACKS));
        assert!(!pending.repo_deleted && pending.deleted.is_empty());
        world.age_remote_gc().await;
        let done = if teardown {
            delete_remote_repo(store, remote.as_ref(), store.repo_id(), 3_600_000)
                .await
                .unwrap()
        } else {
            gc_remote(store, remote.as_ref(), &target, &policy, 3_600_000, false)
                .await
                .unwrap()
        };
        assert_eq!(done.repo_deleted, teardown);
        assert_eq!(done.bytes_freed, bytes);
        assert_eq!(
            done.deleted
                .into_iter()
                .collect::<std::collections::HashSet<_>>(),
            expected
        );
        assert_eq!(
            remote.hello(store.repo_id()).await.unwrap().exists,
            !teardown
        );
        if !teardown {
            assert!(remote.list_packs(None).await.unwrap().packs.is_empty());
        }
    }
}

async fn push_three(world: &World) -> Vec<tidepack_core::ObjectId> {
    let mut ids = Vec::new();
    for n in 0..3 {
        write(&world.ws, "a.txt", format!("version {n}\n").as_bytes());
        ids.push(snap(&world.a, &world.ws));
        push(
            world.a.store(),
            world.remote(),
            &target(&world.a, &main_ref()),
            Default::default(),
        )
        .await
        .unwrap();
    }
    ids
}

/// A delayed v1 ref publication must not revive a swept snapshot, even
/// when a different upload lease is still valid on the same connection.
#[tokio::test]
async fn expired_writer_cannot_publish_after_sweep() {
    use tidepack_core::RefName;
    use tidepack_store::{CasRequest, HiddenRef, OwnerChange, hidden_ref_name, seal_ref_record};
    use tidepack_transport::{SyncError, change_owner, proto::ErrorCode};

    for transport in [Transport::Wire, Transport::S3] {
        let world = World::over(transport);
        let ids = push_three(&world).await;
        let store = world.a.store();
        let old_pack = store
            .remote_lookup_many(crate::support::REMOTE, &ids[..1])
            .unwrap()[0]
            .as_ref()
            .unwrap()
            .pack_id;
        let writer = world.remote();
        writer.hello(world.repo_id()).await.unwrap();
        let expired = writer
            .acquire_upload_lease(Duration::from_millis(1))
            .await
            .unwrap();
        let fork = RefName::parse("fork/earlier").unwrap();
        let hidden = HiddenRef(hidden_ref_name(&store.crypto().keys, &fork));
        let mut state = store
            .db()
            .read_ref(&main_ref(), store.crypto())
            .unwrap()
            .unwrap();
        state.name = fork;
        state.version = 1;
        state.snapshot = ids[0];
        let delayed = CasRequest {
            hidden,
            expect_version: None,
            machine: world.a.machine().id.clone(),
            fence: 0,
            expect_new_fence: 0,
            owner_change: None,
            force: false,
            new_sealed: seal_ref_record(store.crypto(), &state).unwrap(),
        };

        tokio::time::sleep(Duration::from_millis(5)).await;
        let main = main_ref();
        let target = target(&world.a, &main);
        let retention = keep_last_one();
        let collector = world.remote();
        gc_remote(store, collector.as_ref(), &target, &retention, 0, false)
            .await
            .unwrap();
        world.age_remote_gc().await;
        if transport == Transport::S3 {
            gc_remote(store, collector.as_ref(), &target, &retention, 0, false)
                .await
                .unwrap();
            world.age_remote_gc().await;
        }
        let swept = gc_remote(store, collector.as_ref(), &target, &retention, 0, false)
            .await
            .unwrap();
        assert!(swept.deleted.contains(&old_pack), "{swept:?}");
        assert!(matches!(
            writer.hello(world.repo_id()).await,
            Err(SyncError::Remote {
                code: ErrorCode::Busy,
                ..
            })
        ));
        let other = writer
            .acquire_upload_lease(Duration::from_secs(60))
            .await
            .unwrap();
        let result = writer.cas_ref(delayed).await;
        assert!(
            matches!(result, Err(SyncError::Remote { code: ErrorCode::NotFound, ref message }) if message.contains(&expired.id))
                || matches!(result, Err(SyncError::LeaseLost)),
            "{result:?}"
        );
        assert!(writer.read_ref(&hidden).await.unwrap().is_none());
        writer.release_lease(other).await.unwrap();

        // A v1 claim copies main's still-live head without taking an upload lease.
        let taken = change_owner(
            store,
            world.remote().as_ref(),
            &target,
            OwnerChange::Claim { lease_ms: 60_000 },
            false,
            None,
        )
        .await
        .unwrap();
        assert_eq!(taken.state.snapshot, ids[2]);
        assert_eq!(
            taken.state.owner.as_deref(),
            Some(world.a.machine().id.as_str())
        );
    }
}

/// WHEN a key holder drives gc on a remote THE SYSTEM SHALL delete the
/// packs retention made dead, and every kept snapshot shall still pull
/// and read back complete.
#[tokio::test]
async fn remote_gc_client_driven() {
    for transport in [Transport::InProcess, Transport::Wire, Transport::S3] {
        let world = World::over(transport);
        let ids = push_three(&world).await;
        let remote = world.remote();
        // A later run can sweep a registration that has aged.
        let _first = gc_remote(
            world.a.store(),
            remote.as_ref(),
            &target(&world.a, &main_ref()),
            &keep_last_one(),
            0,
            false,
        )
        .await
        .unwrap();
        world.age_remote_gc().await;
        // SSH/file sweeps delete on the second run; S3 tombstones
        // first and deletes on the third. Keep running until packs go.
        let mut report = gc_remote(
            world.a.store(),
            remote.as_ref(),
            &target(&world.a, &main_ref()),
            &keep_last_one(),
            0,
            false,
        )
        .await
        .unwrap();
        for _ in 0..3 {
            if !report.deleted.is_empty() {
                break;
            }
            world.age_remote_gc().await;
            report = gc_remote(
                world.a.store(),
                remote.as_ref(),
                &target(&world.a, &main_ref()),
                &keep_last_one(),
                0,
                false,
            )
            .await
            .unwrap();
        }
        assert!(!report.deleted.is_empty(), "{transport:?}: {report:?}");
        assert!(report.bytes_freed > 0, "{transport:?}");

        // The kept head still pulls into a fresh machine and reads back.
        let check = world.machine("check");
        pull(
            check.store(),
            world.remote().as_ref(),
            &target(&check, &main_ref()),
        )
        .await
        .unwrap();
        let snapshot = check.store().get_snapshot(&ids[2]).unwrap();
        let tree = check.store().get_tree(&snapshot.root).unwrap();
        let file = tree
            .entries()
            .iter()
            .find(|entry| matches!(entry, Entry::File { name, .. } if name == b"a.txt"))
            .unwrap();
        let Entry::File { chunks, .. } = file else {
            panic!("a.txt is a file")
        };
        let content: Vec<u8> = chunks
            .iter()
            .flat_map(|chunk| check.store().get(chunk).unwrap())
            .collect();
        assert_eq!(content, b"version 2\n", "{transport:?}");
    }
}

/// WHEN a client asks a remote to sweep before the grace period, or
/// while an older upload lease is active, THE SYSTEM SHALL keep the
/// packs. The remote decides by its own clock.
#[tokio::test]
async fn remote_gc_server_enforces_grace() {
    for transport in [Transport::InProcess, Transport::Wire, Transport::S3] {
        let world = World::over(transport);
        push_three(&world).await;
        let remote = world.remote();
        remote.hello(world.repo_id()).await.unwrap();
        let lease = remote
            .acquire_upload_lease(Duration::from_secs(3600))
            .await
            .unwrap();
        let page = remote.list_packs(None).await.unwrap();
        let packs: Vec<_> = page.packs.iter().map(|info| info.id).collect();
        assert!(!packs.is_empty(), "{transport:?}");
        let refs = tidepack_store::storage::ref_set_digest(&remote.list_refs().await.unwrap());
        remote.gc_mark(&packs).await.unwrap();
        // Inside the grace period: nothing goes, whatever the lease.
        let (deleted, kept) = remote
            .gc_sweep(&packs, 24 * 3600 * 1000, &refs)
            .await
            .unwrap();
        assert!(deleted.is_empty(), "{transport:?}: {deleted:?}");
        assert!(
            kept.iter().all(|(_, why)| why == "grace"),
            "{transport:?}: {kept:?}"
        );
        // The backend also clamps a direct zero request to its one-hour floor.
        let (deleted, kept) = remote.gc_sweep(&packs, 0, &refs).await.unwrap();
        assert!(deleted.is_empty());
        assert_eq!(kept.len(), packs.len());
        assert!(kept.iter().all(|(_, why)| why == "grace"));
        world.age_remote_gc().await;
        // After grace elapses, the active lease still protects the packs.
        let (deleted, kept) = remote.gc_sweep(&packs, 0, &refs).await.unwrap();
        assert!(deleted.is_empty(), "{transport:?}: {deleted:?}");
        assert!(
            kept.iter().all(|(_, why)| why == "lease"),
            "{transport:?}: {kept:?}"
        );
        // Lease released: the sweep proceeds. On S3 the first pass
        // only tombstones (likes are kept with that reason); the
        // second deletes.
        remote.release_lease(lease).await.unwrap();
        let (deleted, kept) = remote.gc_sweep(&packs, 0, &refs).await.unwrap();
        if transport == Transport::S3 {
            assert!(deleted.is_empty(), "{transport:?}: {deleted:?}");
            assert!(
                kept.iter().all(|(_, why)| why == "tombstoned"),
                "{transport:?}: {kept:?}"
            );
            world.age_remote_gc().await;
            let (deleted, _kept) = remote.gc_sweep(&packs, 0, &refs).await.unwrap();
            assert_eq!(deleted.len(), packs.len(), "{transport:?}");
        } else {
            assert_eq!(deleted.len(), packs.len(), "{transport:?}");
        }
    }
}

/// A completed push can make formerly dead content reachable even though its
/// upload lease is already gone by the time a delayed collector sweeps.
#[tokio::test]
async fn cleanup_rechecks_the_view_after_writer_publication() {
    use tidepack_store::storage::{pack_set_digest, ref_set_digest};
    use tidepack_transport::delete_remote_repo;

    for transport in [Transport::InProcess, Transport::Wire, Transport::S3] {
        let world = World::over(transport);
        push_three(&world).await;
        let cleanup = world.remote();
        let name = main_ref();
        let target = target(&world.a, &name);
        let marked = gc_remote(
            world.a.store(),
            cleanup.as_ref(),
            &target,
            &keep_last_one(),
            0,
            false,
        )
        .await
        .unwrap()
        .marked;
        assert!(!marked.is_empty());
        world.age_remote_gc().await;
        let dead: Vec<_> = marked.iter().map(|(id, _)| *id).collect();
        let old_view = ref_set_digest(&cleanup.list_refs().await.unwrap());
        let old_teardown = cleanup.cleanup_refs().await.unwrap();
        let inventory: Vec<_> = cleanup
            .list_packs(None)
            .await
            .unwrap()
            .packs
            .into_iter()
            .map(|p| p.id)
            .collect();

        if transport == Transport::S3 {
            let (deleted, kept) = cleanup.gc_sweep(&dead, 0, &old_view).await.unwrap();
            assert!(deleted.is_empty());
            assert_eq!(kept.len(), dead.len());
            assert!(kept.iter().all(|(_, why)| why == "tombstoned"));
            assert_eq!(
                cleanup.has_packs(&dead).await.unwrap(),
                vec![false; dead.len()]
            );
            world.age_remote_gc().await;
        }

        write(&world.ws, "a.txt", b"version 0\n");
        let head = snap(&world.a, &world.ws);
        push(world.a.store(), world.remote(), &target, Default::default())
            .await
            .unwrap();
        let (deleted, kept) = cleanup.gc_sweep(&dead, 0, &old_view).await.unwrap();
        assert!(deleted.is_empty(), "{transport:?}");
        assert!(kept.iter().all(|(_, reason)| reason == "refs changed"));
        assert_eq!(kept.len(), dead.len());
        assert!(
            cleanup
                .gc_delete_repo(&pack_set_digest(&inventory), 0, &old_teardown)
                .await
                .is_err()
        );
        cleanup.close().await.unwrap();
        drop(cleanup);

        let reader = world.machine("reader");
        let read_target = crate::support::target(&reader, &name);
        pull(reader.store(), world.remote().as_ref(), &read_target)
            .await
            .unwrap();
        assert_eq!(crate::support::head(&reader, &main_ref()), Some(head));
        let tree = reader
            .store()
            .get_tree(&reader.store().get_snapshot(&head).unwrap().root)
            .unwrap();
        let chunks = tree
            .entries()
            .iter()
            .find_map(|entry| match entry {
                Entry::File { name, chunks, .. } if name == b"a.txt" => Some(chunks),
                _ => None,
            })
            .unwrap();
        let bytes: Vec<_> = chunks
            .iter()
            .flat_map(|chunk| reader.store().get(chunk).unwrap())
            .collect();
        assert_eq!(bytes, b"version 0\n");

        let remote = world.remote();
        let report = delete_remote_repo(world.a.store(), remote.as_ref(), world.repo_id(), 60_000)
            .await
            .unwrap();
        assert!(!report.repo_deleted && report.deleted.is_empty() && !report.kept.is_empty());
        world.age_remote_gc().await;
        let report = delete_remote_repo(world.a.store(), remote.as_ref(), world.repo_id(), 0)
            .await
            .unwrap();
        assert!(report.repo_deleted);
        assert!(!world.remote().hello(world.repo_id()).await.unwrap().exists);
    }
}

#[tokio::test]
async fn inspect_remote_only_history_without_importing_it() {
    let world = World::over(Transport::Wire);
    let ids = push_three(&world).await;
    let remote = world.remote();
    let name = main_ref();
    remote.hello(world.repo_id()).await.unwrap();
    let initial_refs = tidepack_store::storage::ref_set_digest(&remote.list_refs().await.unwrap());
    let initial_packs = remote.list_packs(None).await.unwrap().packs;
    let expected = gc_remote(
        world.a.store(),
        remote.as_ref(),
        &target(&world.a, &name),
        &keep_last_one(),
        0,
        true,
    )
    .await
    .unwrap();
    assert!(expected.candidates > 0);
    let reader = world.machine("inspector");
    let store = reader.store();
    let actual = gc_remote(
        store,
        remote.as_ref(),
        &target(&reader, &name),
        &keep_last_one(),
        0,
        true,
    )
    .await
    .unwrap();
    assert_eq!(actual.candidates, expected.candidates);
    assert!(store.db().snapshot_row(&ids[2]).unwrap().is_none());
    assert!(crate::support::head(&reader, &name).is_none());
    assert!(store.db().pack_rows().unwrap().is_empty());
    assert!(
        store
            .remote_packs(crate::support::REMOTE)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .seen_remote_ref(crate::support::REMOTE, &name)
            .unwrap()
            .is_none()
    );
    assert_eq!(
        tidepack_store::storage::ref_set_digest(&remote.list_refs().await.unwrap()),
        initial_refs
    );
    assert_eq!(remote.list_packs(None).await.unwrap().packs, initial_packs);
    let packs: Vec<_> = initial_packs.iter().map(|p| p.id).collect();
    assert!(remote.gc_marks(&packs).await.unwrap().is_empty());
}
