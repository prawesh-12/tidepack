//! The rules a remote enforces on its own, without a key.

use std::fs;
use std::sync::Arc;

use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::{
    CasOutcome, CasRequest, HiddenRef, KeyFile, OwnerChange, PackId, RefState, seal_ref_record,
};
use tidepack_transport::proto::ErrorCode;
use tidepack_transport::{Remote, SyncError, push};

use crate::support::{Recorder, Transport, World, main_ref, snap, target, write};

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
        if world.transport != Transport::S3 {
            let tmp = fs::read_dir(world.remote_dirs().tmp()).unwrap().count();
            assert_eq!(tmp, 0, "{name}: upload left in tmp/");
        }
    }
    assert_eq!(remote.list_packs(None).await.unwrap().packs.len(), 1);
}

fn sealed(world: &World, version: u64, fence: u64, owner: Option<&str>, lease_ms: u64) -> Vec<u8> {
    seal_ref_record(
        world.a.store().crypto(),
        &RefState {
            name: main_ref(),
            snapshot: tidepack_core::ObjectId::from_bytes([version as u8; 32]),
            version,
            fence,
            owner: owner.map(str::to_owned),
            owner_name: None,
            lease_ms,
        },
    )
    .unwrap()
}

/// What one compare-and-swap should do.
#[derive(Debug)]
enum Expect {
    /// Accepted, with the row's new version, fence and owner.
    Ok(u64, u64, Option<&'static str>),
    Conflict,
    Fenced,
    /// Refused as over a limit.
    Limit,
}

type CasRow = (
    &'static str,
    &'static str,
    Option<u64>,
    u64,
    u64,
    Option<OwnerChange>,
    bool,
    Expect,
);

/// The remote compare-and-swap, rule by rule, as one sequence of
/// requests from two machines. A refused request leaves the row as it was.
#[tokio::test]
async fn cas_table() {
    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const MINUTE: u64 = 60_000;
    let world = super::world();
    let remote = empty_remote(&world).await;
    let hidden = HiddenRef(tidepack_store::hidden_ref_name(
        &world.a.store().crypto().keys,
        &main_ref(),
    ));
    let claim = |lease_ms| Some(OwnerChange::Claim { lease_ms });
    let renew = |lease_ms| Some(OwnerChange::Renew { lease_ms });
    // (row, machine, expect_version, fence sent, fence sealed, change, force, expected)
    #[rustfmt::skip]
    let rows: Vec<CasRow> = vec![
        ("creates",                  A, None,     0, 0, None,                       false, Expect::Ok(1, 0, None)),
        ("1 exists",                 A, None,     0, 0, None,                       false, Expect::Conflict),
        ("1 stale version",          A, Some(5),  0, 0, None,                       false, Expect::Conflict),
        ("sealed fence differs",     A, Some(1),  0, 7, None,                       false, Expect::Conflict),
        ("5 claim unowned",          A, Some(1),  0, 1, claim(MINUTE),              false, Expect::Ok(2, 1, Some(A))),
        ("5 renew by another",       B, Some(2),  1, 1, renew(MINUTE),              false, Expect::Conflict),
        ("3 claim from live owner",  B, Some(2),  1, 2, claim(MINUTE),              false, Expect::Conflict),
        ("2 fence below the ref's",  B, Some(2),  0, 1, None,                       false, Expect::Fenced),
        ("5 renew by the owner",     A, Some(2),  1, 1, renew(2 * MINUTE),          false, Expect::Ok(3, 1, Some(A))),
        ("owner pushes",             A, Some(3),  1, 1, None,                       false, Expect::Ok(4, 1, Some(A))),
        ("3 forced claim",           B, Some(4),  1, 2, claim(MINUTE),              true,  Expect::Ok(5, 2, Some(B))),
        ("2 old owner fenced",       A, Some(5),  1, 2, None,                       false, Expect::Fenced),
        ("5 release",                B, Some(5),  2, 3, Some(OwnerChange::Release), false, Expect::Ok(6, 3, None)),
        ("2 releaser fenced",        B, Some(6),  2, 3, None,                       false, Expect::Fenced),
        ("5 short claim",            A, Some(6),  3, 4, claim(1),                   false, Expect::Ok(7, 4, Some(A))),
        ("3 claim after expiry",     B, Some(7),  4, 5, claim(MINUTE),              false, Expect::Ok(8, 5, Some(B))),
        ("lease of 0",               B, Some(8),  5, 5, renew(0),                   false, Expect::Limit),
        ("lease over 90 days",       B, Some(8),  5, 5, renew(91 * 24 * 60 * MINUTE), false, Expect::Limit),
    ];
    let mut current_owner: Option<String> = None;
    let mut current_lease = DEFAULT_LEASE_MS;
    for (name, machine, expect_version, fence, sealed_fence, owner_change, force, expected) in rows
    {
        if name == "3 claim after expiry" {
            // The 1 ms lease above runs out.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let before = remote.read_ref(&hidden).await.unwrap();
        let started = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        // Seal the state a real client would: the owner this request
        // leaves in place (a bucket remote reads the owner back out of
        // the sealed record, where a folder remote keeps it in a row).
        let sealed_owner: Option<&str> = match owner_change {
            Some(OwnerChange::Claim { .. } | OwnerChange::Renew { .. }) => Some(machine),
            Some(OwnerChange::Release) => None,
            None => current_owner.as_deref(),
        };
        let sealed_lease = match owner_change {
            Some(OwnerChange::Claim { lease_ms } | OwnerChange::Renew { lease_ms }) => lease_ms,
            Some(OwnerChange::Release) => DEFAULT_LEASE_MS,
            None => current_lease,
        };
        let request = CasRequest {
            hidden,
            expect_version,
            machine: machine.to_owned(),
            fence,
            new_sealed: sealed(
                &world,
                expect_version.map_or(1, |v| v + 1),
                sealed_fence,
                sealed_owner,
                sealed_lease,
            ),
            expect_new_fence: sealed_fence,
            owner_change,
            force,
        };
        let outcome = remote.cas_ref(request).await;
        let after = remote.read_ref(&hidden).await.unwrap();
        match (expected, outcome) {
            (
                Expect::Ok(version, fence, owner),
                Ok(CasOutcome::Ok {
                    version: v,
                    fence: f,
                }),
            ) => {
                current_owner = owner.map(str::to_owned);
                current_lease = sealed_lease;
                assert_eq!((v, f), (version, fence), "{name}");
                let row = after.unwrap();
                assert_eq!((row.version, row.fence), (version, fence), "{name}");
                assert_eq!(row.owner.as_deref(), owner, "{name}");
                // A lease is set by the remote's clock, from the request.
                match owner_change {
                    Some(OwnerChange::Claim { lease_ms } | OwnerChange::Renew { lease_ms }) => {
                        let expires = row.lease_expires_ms.unwrap();
                        assert!(expires >= started + lease_ms, "{name}: {expires}");
                    }
                    Some(OwnerChange::Release) => assert_eq!(row.lease_expires_ms, None, "{name}"),
                    None => {
                        if world.transport == Transport::S3 {
                            // The expiry is recomputed from the new
                            // object's last-modified time; it can only move
                            // forward, and the lease inside the record is
                            // the one the request carried over.
                            assert!(
                                row.lease_expires_ms
                                    >= before.and_then(|before| before.lease_expires_ms),
                                "{name}"
                            );
                        } else {
                            assert_eq!(
                                row.lease_expires_ms,
                                before.and_then(|before| before.lease_expires_ms),
                                "{name}"
                            );
                        }
                    }
                }
            }
            (Expect::Conflict, Ok(CasOutcome::Conflict { current })) => {
                assert_eq!(current, before, "{name}");
                assert_eq!(after, before, "{name}");
            }
            (Expect::Fenced, Ok(CasOutcome::Fenced { current })) => {
                assert_eq!(Some(current), before, "{name}");
                assert_eq!(after, before, "{name}");
            }
            (
                Expect::Limit,
                Err(SyncError::Remote {
                    code: ErrorCode::Limit,
                    ..
                }),
            ) => assert_eq!(after, before, "{name}"),
            (expected, outcome) => panic!("{name}: expected {expected:?}, got {outcome:?}"),
        }
    }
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
    let other = sealed(&world, 2, 0, None, DEFAULT_LEASE_MS);
    recorder.race_next_cas(CasRequest {
        hidden,
        expect_version: Some(1),
        machine: "ee".repeat(16),
        fence: 0,
        new_sealed: other.clone(),
        expect_new_fence: 0,
        owner_change: None,
        force: false,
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
    let fresh = world.remote();
    fresh.hello(world.repo_id()).await.unwrap();
    let remote_ref = fresh.read_ref(&hidden).await.unwrap().unwrap();
    assert_eq!((remote_ref.version, remote_ref.sealed), (2, other));
}
