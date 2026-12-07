//! Pull: forward, keep diverged work, trust nothing the remote sends, and
//! catch a remote that goes back or swaps a ref.

use std::fs;
use std::os::unix::fs::FileExt;

use tidepack_core::RefName;
use tidepack_store::refs::DEFAULT_LEASE_MS;
use tidepack_store::{RefState, seal_ref_record};
use tidepack_transport::{PullOutcome, PushOptions, SyncError, pull, push};

use crate::support::{World, head, main_ref, object_ids, snap, snap_ref, target, write};

async fn push_main(world: &World) {
    push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &main_ref()),
        PushOptions::default(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn pull_fast_forwards() {
    let world = super::world();
    let main = main_ref();
    let b = world.machine("desk");
    write(&world.ws, "a.txt", b"one");
    let first = snap(&world.a, &world.ws);
    push_main(&world).await;

    let report = pull(b.store(), world.remote().as_ref(), &target(&b, &main))
        .await
        .unwrap();
    assert_eq!(report.outcome, PullOutcome::Created);
    assert_eq!(head(&b, &main), Some(first));

    write(&world.ws, "a.txt", b"two");
    let second = snap(&world.a, &world.ws);
    push_main(&world).await;
    let report = pull(b.store(), world.remote().as_ref(), &target(&b, &main))
        .await
        .unwrap();
    assert_eq!(report.outcome, PullOutcome::FastForward { from: first });
    assert_eq!((report.snapshot, report.snapshots), (second, 1));
    assert_eq!(head(&b, &main), Some(second));

    let report = pull(b.store(), world.remote().as_ref(), &target(&b, &main))
        .await
        .unwrap();
    assert_eq!(report.outcome, PullOutcome::UpToDate);
    assert_eq!(report.objects_fetched, 0);
}

#[tokio::test]
async fn pull_saves_diverged_local_as_side_ref() {
    let world = super::world();
    let main = main_ref();
    let b = world.machine("desk");
    write(&world.ws, "a.txt", b"one");
    snap(&world.a, &world.ws);
    push_main(&world).await;
    pull(b.store(), world.remote().as_ref(), &target(&b, &main))
        .await
        .unwrap();

    // Both machines go on from there.
    let ws_b = world.env.workspace("b");
    write(&ws_b, "b.txt", b"desk work");
    let on_b = snap(&b, &ws_b);
    write(&world.ws, "a.txt", b"laptop work");
    let on_a = snap(&world.a, &world.ws);
    push_main(&world).await;

    let report = pull(b.store(), world.remote().as_ref(), &target(&b, &main))
        .await
        .unwrap();
    let side = RefName::parse("main@desk-1").unwrap();
    assert_eq!(
        report.outcome,
        PullOutcome::Diverged {
            side_ref: side.clone(),
            local: on_b
        }
    );
    assert_eq!(head(&b, &main), Some(on_a));
    assert_eq!(head(&b, &side), Some(on_b));
    assert!(b.store().get_snapshot(&on_b).is_ok());
}

#[tokio::test]
async fn pull_rejects_tampered_object() {
    let world = super::world();
    let main = main_ref();
    write(
        &world.ws,
        "a.bin",
        &crate::support::random_bytes(3, 100_000),
    );
    snap(&world.a, &world.ws);
    push_main(&world).await;

    // Flip one byte inside the first object of a data pack.
    let side = world.remote_side();
    let (packs, _) = side.list_packs(None).unwrap();
    let data = packs.iter().find(|info| !info.is_tree).unwrap();
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(world.remote_dirs().pack_path(&data.id))
        .unwrap();
    let mut byte = [0u8];
    file.read_exact_at(&mut byte, 40).unwrap();
    file.write_all_at(&[byte[0] ^ 0x10], 40).unwrap();

    let b = world.machine("desk");
    let error = pull(b.store(), world.remote().as_ref(), &target(&b, &main))
        .await
        .unwrap_err();
    assert!(
        matches!(error, SyncError::CorruptRemote { .. }),
        "{error:?}"
    );
    assert!(object_ids(b.store()).is_empty(), "something was stored");
    assert_eq!(head(&b, &main), None);
    let packs = fs::read_dir(b.store().dirs().packs()).unwrap().count();
    assert_eq!(packs, 0, "a pack of the failed pull was kept");
}

/// The ref row on the remote, as the remote stores it.
#[derive(Clone)]
struct Row {
    version: i64,
    fence: i64,
    owner: Option<String>,
    sealed: Vec<u8>,
}

fn read_row(world: &World, hidden: &[u8]) -> Row {
    let conn = rusqlite::Connection::open(world.remote_dirs().meta_db()).unwrap();
    conn.query_row(
        "SELECT version, fence, owner, sealed FROM refs WHERE hidden = ?1",
        [hidden],
        |row| {
            Ok(Row {
                version: row.get(0)?,
                fence: row.get(1)?,
                owner: row.get(2)?,
                sealed: row.get(3)?,
            })
        },
    )
    .unwrap()
}

fn write_row(world: &World, hidden: &[u8], row: &Row) {
    let conn = rusqlite::Connection::open(world.remote_dirs().meta_db()).unwrap();
    conn.execute(
        "UPDATE refs SET version = ?2, fence = ?3, owner = ?4, sealed = ?5 WHERE hidden = ?1",
        rusqlite::params![hidden, row.version, row.fence, row.owner, row.sealed],
    )
    .unwrap();
}

#[tokio::test]
async fn ref_check_table() {
    let world = super::world();
    let main = main_ref();
    let other = RefName::parse("other").unwrap();
    let b = world.machine("desk");
    let keys = &world.a.store().crypto().keys;
    let hidden_main = tidepack_store::hidden_ref_name(keys, &main);
    let hidden_other = tidepack_store::hidden_ref_name(keys, &other);

    write(&world.ws, "a.txt", b"one");
    let first = snap(&world.a, &world.ws);
    push_main(&world).await;
    let v1 = read_row(&world, &hidden_main);
    pull(b.store(), world.remote().as_ref(), &target(&b, &main))
        .await
        .unwrap();
    write(&world.ws, "a.txt", b"two");
    snap(&world.a, &world.ws);
    push_main(&world).await;
    let v2 = read_row(&world, &hidden_main);
    pull(b.store(), world.remote().as_ref(), &target(&b, &main))
        .await
        .unwrap();
    // B has now seen main at version 2.

    snap_ref(&world.a, &world.env.workspace("o"), &other);
    push(
        world.a.store(),
        world.remote(),
        &target(&world.a, &other),
        PushOptions::default(),
    )
    .await
    .unwrap();
    let other_row = read_row(&world, &hidden_other);

    let swapped = Row {
        sealed: seal_ref_record(
            world.a.store().crypto(),
            &RefState {
                name: main.clone(),
                snapshot: first,
                version: 2,
                fence: 0,
                owner: None,
                owner_name: None,
                lease_ms: DEFAULT_LEASE_MS,
            },
        )
        .unwrap(),
        ..v2.clone()
    };
    let renumbered = Row {
        version: 3,
        ..v2.clone()
    };
    // The remote shows an owner the sealed record doesn't name, so that
    // machine's renewals would pass.
    let owner_added = Row {
        owner: Some("ee".repeat(16)),
        ..v2.clone()
    };
    for (name, row, rolled_back) in [
        ("remote_rollback_detected", v1, true),
        ("remote_swap_detected", swapped, false),
        ("sealed_numbers_mismatch_detected", renumbered, false),
        ("owner_mismatch_detected", owner_added, false),
        ("record_moved_to_other_name_detected", other_row, false),
    ] {
        write_row(&world, &hidden_main, &row);
        let error = pull(b.store(), world.remote().as_ref(), &target(&b, &main))
            .await
            .unwrap_err();
        let matched = if rolled_back {
            matches!(
                error,
                SyncError::RemoteRolledBack {
                    seen: 2,
                    found: 1,
                    ..
                }
            )
        } else {
            matches!(error, SyncError::RemoteTampered { .. })
        };
        assert!(matched, "{name}: {error:?}");
        assert!(!error.to_string().is_empty());
        write_row(&world, &hidden_main, &v2);
    }
    // The genuine state still pulls.
    pull(b.store(), world.remote().as_ref(), &target(&b, &main))
        .await
        .unwrap();
}

#[test]
fn equivalent_urls_keep_rollback_observations_and_owned_fences() {
    use tidepack_store::SeenRef;
    use tidepack_transport::index::{check_remote_ref, seen_remote_ref};
    let world = super::world();
    let name = main_ref();
    let store = world.a.store();
    let newest = snap(&world.a, &world.ws);
    for (old, canonical) in [
        ("ssh://desktop~", "ssh://desktop/~"),
        ("s3://bucket/", "s3://bucket"),
        ("file:///example/", "file:///example"),
    ] {
        store
            .hold_fence(
                old,
                &name,
                SeenRef {
                    snapshot: newest,
                    version: 3,
                    fence: 2,
                },
            )
            .unwrap();
        store
            .record_remote_ref(canonical, &name, newest, 4)
            .unwrap();
        let seen = seen_remote_ref(store, canonical, &name).unwrap().unwrap();
        assert_eq!((seen.version, seen.snapshot, seen.fence), (4, newest, 2));
        assert!(matches!(
            check_remote_ref(store, canonical, &name, None),
            Err(SyncError::RemoteRolledBack { seen: 4, .. })
        ));
    }
}

#[tokio::test]
async fn pull_completes_a_tree_saved_by_an_earlier_batch() {
    use tidepack_core::{Encode, ObjectKind};
    let world = super::world();
    write(&world.ws, "folder/note", b"kept across a retry");
    let head = snap(&world.a, &world.ws);
    push_main(&world).await;
    let root = world.a.store().get_snapshot(&head).unwrap().root;
    let partial = world.machine("partial");
    let txn = partial.store().begin_write().unwrap();
    txn.put(
        ObjectKind::Tree,
        &world.a.store().get_tree(&root).unwrap().encode(),
    )
    .unwrap();
    txn.commit(Default::default()).unwrap();
    pull(
        partial.store(),
        world.remote().as_ref(),
        &target(&partial, &main_ref()),
    )
    .await
    .unwrap();
    let folder = world.env.workspace("from-partial");
    let checkout = tidepack_engine::Checkout {
        path: folder.clone(),
        rules: Default::default(),
        ref_name: main_ref(),
    };
    let plan = tidepack_restore::plan_restore(&partial, &checkout, root).unwrap();
    tidepack_restore::apply_restore(&partial, &checkout, &plan, &Default::default()).unwrap();
    assert_eq!(
        fs::read(folder.join("folder/note")).unwrap(),
        b"kept across a retry"
    );
}
