//! Push: lossless, small on repeat, resumable, closure-keeping, and blind
//! to the remote.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use tidepack_core::{Decode, Entry, ObjectId, ObjectKind, RefName, Tree};
use tidepack_engine::Checkout;
use tidepack_restore::{RestoreOptions, apply_restore, plan_restore};
use tidepack_scan::ScanRules;
use tidepack_store::{VerifyOptions, verify};
use tidepack_testkit::read_tree;
use tidepack_transport::proto::ErrorCode;
use tidepack_transport::{PushOptions, Remote, SyncError, SyncTarget, pull, push, refresh_index};

use crate::support::{
    REMOTE, Recorder, World, main_ref, object_ids, pack_objects, random_bytes, snap, snap_ref,
    target, write,
};

fn restore_into(engine: &tidepack_engine::Engine, folder: &Path, snapshot: ObjectId) {
    let root = engine.store().get_snapshot(&snapshot).unwrap().root;
    let checkout = Checkout {
        path: folder.to_path_buf(),
        ref_name: main_ref(),
        rules: ScanRules::default(),
    };
    let plan = plan_restore(engine, &checkout, root).unwrap();
    apply_restore(engine, &checkout, &plan, &RestoreOptions::default()).unwrap();
}

#[tokio::test]
async fn push_then_pull_roundtrip() {
    let world = super::world();
    let main = main_ref();
    write(&world.ws, "src/main.rs", b"fn main() {}\n");
    write(&world.ws, "src/deep/er/mod.rs", &random_bytes(1, 300_000));
    write(&world.ws, "empty", b"");
    fs::create_dir_all(world.ws.join("empty-dir")).unwrap();
    std::os::unix::fs::symlink("src/main.rs", world.ws.join("link")).unwrap();
    let head = snap(&world.a, &world.ws);

    let first = push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &main),
        PushOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!((first.snapshot, first.version), (Some(head), 1));
    assert!(first.whole_packs >= 1, "a fresh remote gets whole packs");

    let b = world.machine("desk");
    let pulled = pull(b.store(), world.remote().as_ref(), &target(&b, &main))
        .await
        .unwrap();
    assert_eq!(pulled.snapshot, head);
    let restored = world.env.workspace("restored");
    restore_into(&b, &restored, head);
    assert_eq!(read_tree(&restored).unwrap(), read_tree(&world.ws).unwrap());
    let report = verify(b.store(), VerifyOptions { read_data: true }).unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
}

#[tokio::test]
async fn second_push_sends_little() {
    let world = super::world();
    let main = main_ref();
    for file in 0..50 {
        write(
            &world.ws,
            &format!("data/{file:02}.bin"),
            &random_bytes(file, 1 << 20),
        );
    }
    snap(&world.a, &world.ws);
    let first = push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &main),
        PushOptions::default(),
    )
    .await
    .unwrap();

    let path = world.ws.join("data/17.bin");
    let mut bytes = fs::read(&path).unwrap();
    bytes[500_000..504_096].copy_from_slice(&random_bytes(99, 4096));
    fs::write(&path, bytes).unwrap();
    snap(&world.a, &world.ws);
    let second = push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &main),
        PushOptions::default(),
    )
    .await
    .unwrap();

    assert!(first.bytes_sent > 50 << 20, "{first:?}");
    assert!(
        second.bytes_sent * 20 < first.bytes_sent,
        "second push sent {} of {} bytes",
        second.bytes_sent,
        first.bytes_sent
    );
    assert_eq!(second.snapshots, 1);
}

/// Changing one file deep in a big tree: the walk decodes only the trees
/// on that file's path, and sends them and the new chunk.
#[tokio::test]
async fn walk_prunes_present_subtrees() {
    let world = super::world();
    let main = main_ref();
    for top in 0..4 {
        for mid in 0..4 {
            for leaf in 0..3 {
                write(
                    &world.ws,
                    &format!("t{top}/m{mid}/l{leaf}/file.txt"),
                    format!("{top}{mid}{leaf}").as_bytes(),
                );
            }
        }
    }
    write(&world.ws, "t0/m0/l0/x/y/deep.txt", b"before");
    snap(&world.a, &world.ws);
    let options = PushOptions::default();
    push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &main),
        options.clone(),
    )
    .await
    .unwrap();

    write(&world.ws, "t0/m0/l0/x/y/deep.txt", b"after");
    snap(&world.a, &world.ws);
    let report = push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &main),
        options.clone(),
    )
    .await
    .unwrap();
    // Only the changed file's path is walked (root, t0, m0, l0, x, y):
    // pruned subtrees are not descended into, so the visit count stays
    // at path depth instead of growing with the whole tree.
    assert!(report.trees_visited <= 8, "{report:?}");
    assert_eq!(report.trees_sent, report.trees_visited);
    assert_eq!(report.chunks_sent, 1);
    assert_eq!(report.snapshots, 1);
}

#[tokio::test]
async fn remote_sees_no_plaintext() {
    let world = super::world();
    let secret_ref = RefName::parse("feature/quiet-zebra-refname").unwrap();
    let names = ["quiet-walrus-filename.txt", "quiet-heron-dirname"];
    let content = b"quiet-otter-file-content-0123456789";
    write(&world.ws, names[0], content);
    write(&world.ws, &format!("{}/inner.txt", names[1]), content);
    write(&world.ws, "big.bin", &random_bytes(5, 200_000));
    snap_ref(&world.a, &world.ws, &secret_ref);

    let recorder = Recorder::new(world.remote());
    push(
        world.a.store(),
        recorder.clone(),
        &target(&world.a, &secret_ref),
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
    ];
    let ids = object_ids(world.a.store());
    assert!(ids.len() > 4);
    for id in ids {
        needles.push(id.as_bytes().to_vec());
        needles.push(id.to_string().into_bytes());
    }

    let mut haystacks = vec![("the requests".to_owned(), recorder.all_bytes())];
    collect_files(&world.remote_home(), &mut haystacks);
    assert!(
        haystacks.len() > 3,
        "the remote stored packs, keys and meta.db"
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

fn collect_files(dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(&path, out);
        } else {
            out.push((path.display().to_string(), fs::read(&path).unwrap()));
        }
    }
}

/// Ten snapshots, each adding a file: ten local data packs.
fn ten_snapshots(world: &World) {
    for n in 0..10 {
        write(
            &world.ws,
            &format!("dir{n}/sub/file{n}.bin"),
            &random_bytes(n, 70_000),
        );
        snap(&world.a, &world.ws);
    }
}

#[tokio::test]
async fn push_resumes_without_resending() {
    let world = super::world();
    let main = main_ref();
    ten_snapshots(&world);
    let options = PushOptions::default();

    let interrupted = Recorder::failing(world.remote(), Some(3));
    push(
        world.a.store(),
        interrupted.clone(),
        &target(&world.a, &main),
        options.clone(),
    )
    .await
    .unwrap_err();
    let landed: Vec<ObjectId> = interrupted
        .landed
        .lock()
        .unwrap()
        .iter()
        .flat_map(|bytes| pack_objects(world.a.store(), bytes))
        .collect();
    assert_eq!(interrupted.landed.lock().unwrap().len(), 3);

    let resumed = Recorder::new(world.remote());
    let report = push(
        world.a.store(),
        resumed.clone(),
        &target(&world.a, &main),
        options.clone(),
    )
    .await
    .unwrap();
    assert_eq!(report.whole_packs, 7, "{report:?}");
    let resent: HashSet<ObjectId> = resumed
        .landed
        .lock()
        .unwrap()
        .iter()
        .flat_map(|bytes| pack_objects(world.a.store(), bytes))
        .collect();
    for id in &landed {
        assert!(!resent.contains(id), "object {id} was sent twice");
    }
    let total = object_ids(world.a.store()).len();
    assert_eq!(landed.len() + resent.len(), total);
}

/// Stop the push after each possible pack: whatever landed, every tree
/// and snapshot the remote holds has all it points to. Tree packs are
/// small here, so trees span many packs and their order is what keeps
/// this true.
#[tokio::test]
async fn interrupted_push_keeps_closure() {
    let world = super::world();
    let main = main_ref();
    ten_snapshots(&world);
    let options = PushOptions {
        pack_target: 600,
        in_flight: 4,
        release: false,
        ..PushOptions::default()
    };

    let full = Recorder::new(world.remote());
    let report = push(
        world.a.store(),
        full.clone(),
        &target(&world.a, &main),
        options.clone(),
    )
    .await
    .unwrap();
    let total = report.packs_sent;
    assert!(
        total - report.whole_packs >= 5,
        "few tree packs: {report:?}"
    );

    for stop in 0..total {
        let remote_home = world.env.root.path().join(format!("remote-{stop}"));
        let remote: Arc<dyn Remote> = world.remote_at(&remote_home);
        let recorder = Recorder::failing(remote, Some(stop));
        let name = format!("remote-{stop}");
        let target = SyncTarget {
            remote_name: &name,
            ..target(&world.a, &main)
        };
        let error = push(world.a.store(), recorder, &target, options.clone())
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                SyncError::Remote {
                    code: ErrorCode::Internal,
                    ..
                }
            ),
            "stopped after {stop} packs: {error:?}"
        );
        let dirs = tidepack_store::StoreDirs::at(remote_home.join(world.repo_id().to_string()));
        let store =
            tidepack_store::Store::open_dirs(dirs, world.repo_id(), &world.identities()).unwrap();
        let present: HashSet<ObjectId> = object_ids(&store).into_iter().collect();
        for id in &present {
            let (kind, bytes) = store.get_with_kind(id).unwrap();
            let children: Vec<ObjectId> = match kind {
                ObjectKind::Chunk => continue,
                ObjectKind::Snapshot => {
                    let snapshot = tidepack_core::Snapshot::decode(&bytes).unwrap();
                    let mut children = vec![snapshot.root];
                    children.extend(snapshot.parents.first());
                    children
                }
                ObjectKind::Tree => Tree::decode(&bytes)
                    .unwrap()
                    .entries()
                    .iter()
                    .flat_map(|entry| match entry {
                        Entry::Dir { tree, .. } => vec![*tree],
                        Entry::File { chunks, .. } => chunks.clone(),
                        Entry::Symlink { .. } => Vec::new(),
                    })
                    .collect(),
            };
            for child in children {
                assert!(
                    present.contains(&child),
                    "stopped after {stop} packs: {kind:?} {id} lacks {child}"
                );
            }
        }
    }
}

#[tokio::test]
async fn push_takes_and_releases_lease() {
    let world = super::world();
    let main = main_ref();
    for fail_after in [None, Some(0)] {
        write(&world.ws, "a.txt", format!("{fail_after:?}").as_bytes());
        snap(&world.a, &world.ws);
        let recorder = Recorder::failing(world.remote(), fail_after);
        let result = push(
            world.a.store(),
            recorder.clone(),
            &target(&world.a, &main),
            PushOptions::default(),
        )
        .await;
        assert_eq!(result.is_ok(), fail_after.is_none());
        let methods = recorder.methods();
        let position = |name: &str| methods.iter().position(|method| method == name);
        let acquired = position("lease_acquire").unwrap();
        let first_put = position("put_pack").unwrap();
        let released = position("lease_release").unwrap();
        assert!(acquired < first_put && first_put < released, "{methods:?}");
        if fail_after.is_none() {
            assert!(position("cas_ref").unwrap() < released, "{methods:?}");
        }
        assert!(world.remote_side().live_leases().unwrap().is_empty());
    }
}

/// Packs a remote side received are indexed when that store is opened
/// with the key: objects, snapshots and refs all read back.
#[tokio::test]
async fn catch_up_indexes_served_packs() {
    let world = super::world();
    let main = main_ref();
    write(&world.ws, "a/b.txt", b"served");
    let first = snap(&world.a, &world.ws);
    write(&world.ws, "a/c.txt", b"served too");
    let head = snap(&world.a, &world.ws);
    push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &main),
        PushOptions::default(),
    )
    .await
    .unwrap();

    let served = world.open_remote();
    let state = served
        .db()
        .read_ref(&main, served.crypto())
        .unwrap()
        .unwrap();
    assert_eq!(state.snapshot, head);
    let row = served.db().snapshot_row(&head).unwrap().unwrap();
    assert_eq!(row.first_parent, Some(first));
    assert!(served.db().snapshot_row(&first).unwrap().is_some());
    let report = verify(&served, VerifyOptions { read_data: true }).unwrap();
    assert!(report.is_ok(), "{:?}", report.problems);
}

#[tokio::test]
async fn remote_index_refresh() {
    let world = super::world();
    let main = main_ref();
    let store = world.a.store();
    for n in 0..3 {
        write(&world.ws, &format!("f{n}.bin"), &random_bytes(n, 50_000));
        snap(&world.a, &world.ws);
        push(
            store,
            world.remote(),
            &target(&world.a, &main),
            PushOptions::default(),
        )
        .await
        .unwrap();
    }
    let remote = world.remote();
    remote.hello(world.repo_id()).await.unwrap();
    let report = refresh_index(store, remote.as_ref(), REMOTE).await.unwrap();
    let listed = remote.list_packs(None).await.unwrap().packs;
    assert_eq!(report.packs, listed.len());
    let known = store.remote_packs(REMOTE).unwrap();
    assert_eq!(known.len(), listed.len());

    // A pack leaves the remote (as gc would remove it).
    let gone = listed.iter().find(|info| !info.is_tree).unwrap().id;
    let gone_path = world.remote_dirs().pack_path(&gone);
    let gone_objects = pack_objects(store, &fs::read(&gone_path).unwrap());
    assert!(!gone_objects.is_empty());
    let conn = rusqlite::Connection::open(world.remote_dirs().meta_db()).unwrap();
    conn.execute("DELETE FROM packs WHERE pack_id = ?1", [gone.0.as_slice()])
        .unwrap();
    fs::remove_file(gone_path).unwrap();

    let report = refresh_index(store, remote.as_ref(), REMOTE).await.unwrap();
    assert_eq!(report.removed, 1);
    let listed: HashSet<_> = remote
        .list_packs(None)
        .await
        .unwrap()
        .packs
        .iter()
        .map(|info| info.id)
        .collect();
    let known: HashSet<_> = store.remote_packs(REMOTE).unwrap().into_keys().collect();
    assert_eq!(known, listed);
    for location in store.remote_lookup_many(REMOTE, &gone_objects).unwrap() {
        assert!(
            location.is_none(),
            "an object of the removed pack is still indexed"
        );
    }
    // Everything in the packs that stayed is still found.
    for pack in &listed {
        let bytes = fs::read(world.remote_dirs().pack_path(pack)).unwrap();
        let ids = pack_objects(store, &bytes);
        for location in store.remote_lookup_many(REMOTE, &ids).unwrap() {
            assert!(location.is_some());
        }
    }
}

/// WHEN lease renewal keeps failing past half the TTL THE SYSTEM SHALL
/// abort the push uncommitted (the lease may already have expired
/// for gc), instead of committing references on a dead lease.
#[tokio::test]
async fn lost_lease_aborts_push_without_committing() {
    let delay = Duration::from_millis(400);
    for (put_delay, reply_delay) in [(delay, None), (Duration::ZERO, Some(delay))] {
        let world = super::world();
        write(&world.ws, "big.bin", &random_bytes(3, 300_000));
        snap(&world.a, &world.ws);
        let remote = Recorder::stalled_lease(world.remote(), put_delay, reply_delay);
        let options = PushOptions {
            lease_ttl: Duration::from_millis(600),
            lease_renew_after: Duration::ZERO,
            ..Default::default()
        };
        let err = push(
            world.a.store(),
            remote.clone(),
            &target(&world.a, &main_ref()),
            options,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, SyncError::LeaseLost), "{err:?}");
        let calls = remote.methods();
        assert!(calls.iter().any(|m| m == "lease_renew"));
        assert!(!calls.iter().any(|m| m == "cas_ref"), "{calls:?}");
        assert!(world.remote_side().list_refs().unwrap().is_empty());
    }
}

/// WHEN a pack the push counted as present vanishes mid-push (a gc
/// racing past an expired lease) THE SYSTEM SHALL re-plan, upload
/// the missing objects, and only then commit.
#[tokio::test]
async fn push_recovers_when_counted_pack_vanishes_mid_push() {
    let world = super::world();
    write(&world.ws, "big.bin", &random_bytes(7, 400_000));
    let _v1 = snap(&world.a, &world.ws);
    push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &main_ref()),
        Default::default(),
    )
    .await
    .unwrap();
    let b = world.machine("desk");
    pull(b.store(), world.remote().as_ref(), &target(&b, &main_ref()))
        .await
        .unwrap();
    let target_pack = b
        .store()
        .remote_packs(REMOTE)
        .unwrap()
        .into_values()
        .find(|info| !info.is_tree)
        .expect("a data pack")
        .id;
    write(&world.ws, "small.txt", b"new");
    let v2 = snap(&b, &world.ws);
    let remote = Recorder::vanishing(world.remote(), target_pack);
    push(
        b.store(),
        remote,
        &target(&b, &main_ref()),
        Default::default(),
    )
    .await
    .unwrap();
    // The committed head is complete: it pulls and restores whole.
    let check = world.machine("check");
    pull(
        check.store(),
        world.remote().as_ref(),
        &target(&check, &main_ref()),
    )
    .await
    .unwrap();
    let folder = world.env.workspace("restored");
    restore_into(&check, &folder, v2);
    assert_eq!(fs::read(folder.join("big.bin")).unwrap().len(), 400_000);
    assert_eq!(fs::read(folder.join("small.txt")).unwrap(), b"new");
}

#[tokio::test]
async fn whole_pack_does_not_publish_an_unrelated_object() {
    let world = super::world();
    let store = world.a.store();
    let data = random_bytes(64, 8000);
    let txn = store.begin_write().unwrap();
    txn.put(ObjectKind::Chunk, &data).unwrap();
    let other = txn.put(ObjectKind::Chunk, b"other ref's note").unwrap();
    txn.commit(Default::default()).unwrap();
    write(&world.ws, "selected", &data);
    let head = snap(&world.a, &world.ws);
    let remote = Recorder::new(world.remote());
    push(
        store,
        remote.clone(),
        &target(&world.a, &main_ref()),
        Default::default(),
    )
    .await
    .unwrap();
    assert!(
        remote
            .landed
            .lock()
            .unwrap()
            .iter()
            .all(|bytes| !pack_objects(store, bytes).contains(&other))
    );
    let check = world.machine("check");
    pull(check.store(), remote.as_ref(), &target(&check, &main_ref()))
        .await
        .unwrap();
    let out = world.env.workspace("restored");
    restore_into(&check, &out, head);
    assert_eq!(fs::read(out.join("selected")).unwrap(), data);
}

#[tokio::test]
async fn first_push_replaces_a_new_pack_that_disappeared_before_commit() {
    let world = super::world();
    let data = random_bytes(73, 8000);
    write(&world.ws, "new", &data);
    let head = snap(&world.a, &world.ws);
    let store = world.a.store();
    let id = store.crypto().keys.id_key().for_chunk(&data);
    let pack = store.db().lookup(&id).unwrap().unwrap().pack_id;
    let remote = Recorder::vanishing(world.remote(), pack);
    push(
        store,
        remote.clone(),
        &target(&world.a, &main_ref()),
        Default::default(),
    )
    .await
    .unwrap();
    let check = world.machine("check");
    pull(check.store(), remote.as_ref(), &target(&check, &main_ref()))
        .await
        .unwrap();
    let out = world.env.workspace("restored");
    restore_into(&check, &out, head);
    assert_eq!(fs::read(out.join("new")).unwrap(), data);
}
