//! The rules a remote enforces on its own, without a key.

use std::fs;
use std::sync::Arc;

use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::{
    CasOutcome, CasRequest, HiddenRef, KeyFile, PackId, RefState, seal_ref_record,
};
use tidepack_transport::proto::ErrorCode;
use tidepack_transport::{Remote, SyncError, push};

use crate::support::{Recorder, World, main_ref, snap, target, write};

/// A real pack from a store, to upload as is or damaged.
fn some_pack(world: &World) -> Vec<u8> {
    write(&world.ws, "a.txt", b"hello");
    snap(&world.a, &world.ws);
    let packs = world.a.store().dirs().packs();
    let path = fs::read_dir(&packs)
        .unwrap()
        .flat_map(|dir| fs::read_dir(dir.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .next()
        .unwrap();
    fs::read(path).unwrap()
}

async fn empty_remote(world: &World) -> Arc<dyn Remote> {
    let remote = world.remote();
    let store = world.a.store();
    assert!(!remote.hello(world.repo_id()).await.unwrap().exists);
    let sealed_config = store.db().meta().sealed_config.clone();
    remote
        .init_repo(
            world.repo_id(),
            sealed_config,
            KeyFile::read_all(store.dirs()).unwrap(),
        )
        .await
        .unwrap();
    remote
}

fn id_of(bytes: &[u8]) -> PackId {
    PackId(*blake3::hash(bytes).as_bytes())
}

#[tokio::test]
async fn put_pack_checks() {
    let world = super::world();
    let good = some_pack(&world);
    let remote = empty_remote(&world).await;

    // put_pack_idempotent
    let id = id_of(&good);
    remote.put_pack(id, good.clone()).await.unwrap();
    remote.put_pack(id, good.clone()).await.unwrap();
    let page = remote.list_packs(None).await.unwrap();
    assert_eq!(page.packs.len(), 1);
    assert_eq!(
        (page.packs[0].id, page.packs[0].size),
        (id, good.len() as u64)
    );
    assert_eq!(remote.has_packs(&[id]).await.unwrap(), vec![true]);

    // put_pack_rejects_bad_hash and put_pack_rejects_bad_structure: each
    // is refused as a corrupt upload and leaves nothing behind.
    let mut wrong_id = id;
    wrong_id.0[0] ^= 1;
    let flip = |at: usize| {
        let mut bytes = good.clone();
        bytes[at] ^= 1;
        bytes
    };
    let mut unencrypted = good.clone();
    unencrypted[5] &= !1;
    let cases: Vec<(&str, PackId, Vec<u8>)> = vec![
        ("bad hash", wrong_id, good.clone()),
        ("bad magic", id_of(&flip(0)), flip(0)),
        ("encrypted flag 0", id_of(&unencrypted), unencrypted),
        (
            "bad trailer",
            id_of(&flip(good.len() - 1)),
            flip(good.len() - 1),
        ),
        (
            "bad footer offset",
            id_of(&flip(good.len() - 16)),
            flip(good.len() - 16),
        ),
    ];
    for (name, id, bytes) in cases {
        let error = remote.put_pack(id, bytes).await.unwrap_err();
        assert!(
            matches!(
                error,
                SyncError::Remote {
                    code: ErrorCode::CorruptUpload,
                    ..
                }
            ),
            "{name}: {error:?}"
        );
        assert_eq!(
            remote.has_packs(&[id]).await.unwrap(),
            vec![false],
            "{name}"
        );
        let tmp = fs::read_dir(world.remote_dirs().tmp()).unwrap().count();
        assert_eq!(tmp, 0, "{name}: upload left in tmp/");
    }
    assert_eq!(remote.list_packs(None).await.unwrap().packs.len(), 1);
}

fn sealed(world: &World, version: u64, fence: u64) -> Vec<u8> {
    seal_ref_record(
        world.a.store().crypto(),
        &RefState {
            name: main_ref(),
            snapshot: tidepack_core::ObjectId::from_bytes([version as u8; 32]),
            version,
            fence,
            owner: None,
            owner_name: None,
            lease_ms: DEFAULT_LEASE_MS,
        },
    )
    .unwrap()
}

#[tokio::test]
async fn cas_ref_rules() {
    let world = super::world();
    let remote = empty_remote(&world).await;
    let hidden = HiddenRef(tidepack_store::hidden_ref_name(
        &world.a.store().crypto().keys,
        &main_ref(),
    ));
    let cas = |expect_version, new_sealed, expect_new_fence| CasRequest {
        hidden,
        expect_version,
        machine: "cd".repeat(16),
        fence: 0,
        new_sealed,
        expect_new_fence,
    };

    // cas_ref_creates
    let first = sealed(&world, 1, 0);
    assert_eq!(
        remote.cas_ref(cas(None, first.clone(), 0)).await.unwrap(),
        CasOutcome::Ok {
            version: 1,
            fence: 0
        }
    );
    let stored = remote.read_ref(&hidden).await.unwrap().unwrap();
    assert_eq!(
        (stored.version, stored.fence, &stored.sealed),
        (1, 0, &first)
    );

    // Creating again, or expecting the wrong version: conflict, with the
    // current state, and nothing changes.
    for (name, expect) in [("exists", None), ("stale", Some(5))] {
        match remote
            .cas_ref(cas(expect, sealed(&world, 2, 0), 0))
            .await
            .unwrap()
        {
            CasOutcome::Conflict { current } => {
                assert_eq!(current.as_ref(), Some(&stored), "{name}");
            }
            other => panic!("{name}: {other:?}"),
        }
    }

    // cas_ref_rejects_fence_mismatch: the client sealed a fence the remote
    // would not store, so the record would disagree with its row.
    assert!(matches!(
        remote
            .cas_ref(cas(Some(1), sealed(&world, 2, 7), 7))
            .await
            .unwrap(),
        CasOutcome::Conflict { .. }
    ));
    assert_eq!(remote.read_ref(&hidden).await.unwrap().unwrap(), stored);

    assert_eq!(
        remote
            .cas_ref(cas(Some(1), sealed(&world, 2, 0), 0))
            .await
            .unwrap(),
        CasOutcome::Ok {
            version: 2,
            fence: 0
        }
    );
    assert_eq!(remote.list_refs().await.unwrap().len(), 1);
}

/// WHEN the remote ref moved since it was read, the push refuses to
/// update it, and the other machine's state stays.
#[tokio::test]
async fn cas_ref_conflict() {
    let world = super::world();
    let main = main_ref();
    write(&world.ws, "a.txt", b"one");
    snap(&world.a, &world.ws);
    tidepack_transport::push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &main),
        Default::default(),
    )
    .await
    .unwrap();

    write(&world.ws, "a.txt", b"two");
    snap(&world.a, &world.ws);
    let recorder = Recorder::new(world.remote());
    let hidden = HiddenRef(tidepack_store::hidden_ref_name(
        &world.a.store().crypto().keys,
        &main,
    ));
    let other = sealed(&world, 2, 0);
    recorder.race_next_cas(CasRequest {
        hidden,
        expect_version: Some(1),
        machine: "ee".repeat(16),
        fence: 0,
        new_sealed: other.clone(),
        expect_new_fence: 0,
    });
    let error = push(
        world.a.store(),
        recorder.clone(),
        &target(&world.a, &main),
        Default::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, SyncError::Conflict { .. }), "{error:?}");
    let remote_ref = world.remote_side().read_ref(&hidden).unwrap().unwrap();
    assert_eq!((remote_ref.version, remote_ref.sealed), (2, other));
}
