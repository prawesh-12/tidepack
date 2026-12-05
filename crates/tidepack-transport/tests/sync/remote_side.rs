//! The rules a remote enforces on its own, without a key, and the wire
//! shapes of the messages that carry them.

use std::fs;
use std::sync::Arc;

use proptest::prelude::*;
use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::{
    CasOutcome, CasRequest, HiddenRef, KeyFile, PackId, RefState, seal_ref_record,
};
use tidepack_transport::proto::{
    ErrorCode, OkReply, RemoteRefJson, Reply, Request, bitmap, bitmap_flags,
};
use tidepack_transport::{Remote, SyncError, push};

use crate::support::{Recorder, World, main_ref, snap, target, write};

proptest! {
    #[test]
    fn bitmap_roundtrip(flags in proptest::collection::vec(any::<bool>(), 0..200)) {
        let bytes = bitmap(&flags);
        prop_assert_eq!(bytes.len(), flags.len().div_ceil(8));
        prop_assert_eq!(bitmap_flags(&bytes, flags.len()).unwrap(), flags);
    }
}

#[test]
fn bitmap_rejects_bad_lengths_and_stray_bits() {
    assert_eq!(bitmap(&[true, false, true]), vec![0b101]);
    assert!(bitmap_flags(&[0b101, 0], 3).is_err(), "too long");
    assert!(bitmap_flags(&[], 3).is_err(), "too short");
    assert!(
        bitmap_flags(&[0b1000_0101], 3).is_err(),
        "bit past the count"
    );
}

/// One of each message, as the wire carries it.
#[test]
fn wire_message_shapes() {
    let hex = "ab".repeat(32);
    let remote_ref = RemoteRefJson {
        hidden: hex.clone(),
        version: 3,
        fence: 1,
        owner: Some("cd".repeat(16)),
        lease_expires_ms: Some(1_764_950_000_000),
        sealed: "c2VhbGVk".to_owned(),
    };
    let requests = vec![
        Request::Hello {
            protocol: 1,
            tool_version: "tidepack 0.1.0".to_owned(),
            repo_id: "01".repeat(16),
        },
        Request::InitRepo {
            repo_id: "01".repeat(16),
        },
        Request::SealedConfig {},
        Request::KeyFiles {},
        Request::PutKeyFile {},
        Request::ListPacks { after: None },
        Request::ListPacks {
            after: Some(hex.clone()),
        },
        Request::HasPacks { count: 2 },
        Request::PutPack {
            pack_id: hex.clone(),
        },
        Request::GetFooters { count: 2 },
        Request::GetRanges {
            pack_id: hex.clone(),
            ranges: vec![(8, 100), (108, 42)],
        },
        Request::ReadRef {
            hidden: hex.clone(),
        },
        Request::ListRefs {},
        Request::CasRef {
            hidden: hex.clone(),
            expect_version: Some(2),
            machine: "cd".repeat(16),
            fence: 1,
            expect_new_fence: 1,
        },
        Request::CasRef {
            hidden: hex.clone(),
            expect_version: None,
            machine: "cd".repeat(16),
            fence: 0,
            expect_new_fence: 0,
        },
        Request::LeaseAcquire { ttl_ms: 3_600_000 },
        Request::LeaseRenew {
            lease_id: "ef".repeat(16),
            ttl_ms: 3_600_000,
        },
        Request::LeaseRelease {
            lease_id: "ef".repeat(16),
        },
        Request::Bye {},
    ];
    let replies = vec![
        Reply::HelloOk {
            protocol: 1,
            exists: true,
            machine_id: Some("cd".repeat(16)),
        },
        Reply::HelloOk {
            protocol: 1,
            exists: false,
            machine_id: None,
        },
        Reply::Ok(OkReply::default()),
        Reply::Ok(OkReply {
            packs: Some(vec![
                (hex.clone(), 4096, false),
                ("cd".repeat(32), 512, true),
            ]),
            more: Some(false),
            ..OkReply::default()
        }),
        Reply::Ok(OkReply {
            found: Some(remote_ref.clone()),
            ..OkReply::default()
        }),
        Reply::Ok(OkReply {
            refs: Some(vec![remote_ref.clone()]),
            ..OkReply::default()
        }),
        Reply::CasOk {
            version: 4,
            fence: 1,
        },
        Reply::CasConflict {
            current: Some(remote_ref),
        },
        Reply::CasConflict { current: None },
        Reply::Lease {
            lease_id: "ef".repeat(16),
            expires_ms: 1_764_953_600_000,
        },
        Reply::Err {
            code: ErrorCode::CorruptUpload,
            message: "pack bytes do not hash to its id".to_owned(),
        },
    ];

    let mut lines = Vec::new();
    for request in &requests {
        let json = serde_json::to_string(request).unwrap();
        assert_eq!(&serde_json::from_str::<Request>(&json).unwrap(), request);
        lines.push(json);
    }
    for reply in &replies {
        let json = serde_json::to_string(reply).unwrap();
        assert_eq!(&serde_json::from_str::<Reply>(&json).unwrap(), reply);
        lines.push(json);
    }
    for code in [
        ErrorCode::RepoMismatch,
        ErrorCode::ProtocolMismatch,
        ErrorCode::Busy,
        ErrorCode::NotFound,
        ErrorCode::Limit,
        ErrorCode::Internal,
    ] {
        lines.push(serde_json::to_string(&code).unwrap());
    }
    insta::assert_snapshot!(lines.join("\n"));

    // Unknown fields are refused, not ignored.
    assert!(serde_json::from_str::<Request>(r#"{"t":"list_refs","x":1}"#).is_err());
}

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
    let world = World::new();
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
    let world = World::new();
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
    let world = World::new();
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
