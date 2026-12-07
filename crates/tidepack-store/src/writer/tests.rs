use std::fs;

use rusqlite::Connection;
use tidepack_chunk::ChunkParams;
use tidepack_core::{CaptureMethod, Encode, Entry, Snapshot, TreeBuilder};
use tidepack_testkit::TestEnv;

use super::*;
use crate::db::SnapshotRow;
use crate::store::{InitParams, Store};

fn new_store(env: &TestEnv) -> (Store, age::pq::Identity) {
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
    (store, identity)
}

fn count(store: &Store, table: &str) -> i64 {
    Connection::open(store.dirs().meta_db())
        .unwrap()
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn pack_files(store: &Store) -> usize {
    walk_files(&store.dirs().packs())
}

fn walk_files(dir: &std::path::Path) -> usize {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().path())
                .map(|path| if path.is_dir() { walk_files(&path) } else { 1 })
                .sum()
        })
        .unwrap_or(0)
}

/// Incompressible bytes, different per seed.
fn noise(len: usize, seed: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut hasher = blake3::Hasher::new();
    hasher.update(&seed.to_le_bytes());
    let mut reader = hasher.finalize_xof();
    out.resize(len, 0);
    reader.fill(&mut out);
    out
}

struct Snap {
    id: ObjectId,
    row: SnapshotRow,
}

/// Put one file (one chunk), its tree and a snapshot; return the snapshot.
fn put_snapshot(txn: &WriteTxn, content: &[u8], parent: Option<ObjectId>) -> Snap {
    let chunk = txn.put(ObjectKind::Chunk, content).unwrap();
    let mut builder = TreeBuilder::new();
    builder
        .add(Entry::File {
            name: b"a.txt".to_vec(),
            perm: 0o644,
            mtime_sec: 1,
            mtime_nsec: 0,
            size: content.len() as u64,
            chunks: vec![chunk],
        })
        .unwrap();
    let root = txn
        .put(ObjectKind::Tree, &builder.build().unwrap().encode())
        .unwrap();
    let snapshot = Snapshot {
        root,
        parents: parent.into_iter().collect(),
        created_at_ms: 1_000,
        method: CaptureMethod::DoubleScan,
        machine_id: "machine".to_owned(),
        machine_name: "laptop".to_owned(),
        message: "test".to_owned(),
        workspace_path: b"/work".to_vec(),
        sessions: None,
        tool_version: "tidepack 0".to_owned(),
    };
    let id = txn.put(ObjectKind::Snapshot, &snapshot.encode()).unwrap();
    Snap {
        id,
        row: SnapshotRow {
            id,
            root,
            first_parent: parent,
            log_parent: parent,
            created_at_ms: 1_000,
            machine_name: "laptop".to_owned(),
            message: "test".to_owned(),
            method: CaptureMethod::DoubleScan,
        },
    }
}

fn main_ref() -> RefName {
    RefName::parse("main").unwrap()
}

fn stat_row(path: &[u8]) -> StatRow {
    StatRow {
        checkout: b"/work".to_vec(),
        path: path.to_vec(),
        size: 1,
        mtime_ns: 1,
        ctime_ns: 1,
        ino: 1,
        dev: 1,
        perm: 0o644,
        chunks: vec![ObjectId::from_bytes([9; 32])],
        cached_at_ns: 1,
    }
}

#[test]
fn writer_dedupes_within_txn() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let txn = store.begin_write().unwrap();
    let chunk = noise(1_000, 1);
    for _ in 0..1_000 {
        txn.put(ObjectKind::Chunk, &chunk).unwrap();
    }
    txn.commit(CommitRequest::default()).unwrap();
    assert_eq!(count(&store, "objects"), 1);
    assert_eq!(pack_files(&store), 1);
    let pack: Vec<u8> = Connection::open(store.dirs().meta_db())
        .unwrap()
        .query_row("SELECT pack_id FROM packs", [], |row| row.get(0))
        .unwrap();
    let path = store.dirs().pack_path(&PackId(pack.try_into().unwrap()));
    let reader = PackReader::open(&path, store.crypto().clone()).unwrap();
    assert_eq!(reader.entries().len(), 1, "the pack holds the chunk once");
}

#[test]
fn writer_dedupes_against_store() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let chunks: Vec<Vec<u8>> = (0..200).map(|seed| noise(2_000, seed)).collect();
    for round in 0..2 {
        let txn = store.begin_write().unwrap();
        for chunk in &chunks {
            txn.put(ObjectKind::Chunk, chunk).unwrap();
        }
        txn.commit(CommitRequest::default()).unwrap();
        assert_eq!(pack_files(&store), 1, "round {round} wrote no new pack");
    }
    assert_eq!(count(&store, "packs"), 1);
    assert_eq!(count(&store, "objects"), 200);
}

#[test]
fn seals_at_target_size() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let target = 1_048_576;
    let txn = store
        .begin_write_with(WriteOptions {
            pack_target: target,
            ..WriteOptions::default()
        })
        .unwrap();
    let chunk_len = 256 * 1024;
    for seed in 0..20 {
        txn.put(ObjectKind::Chunk, &noise(chunk_len, seed)).unwrap();
    }
    txn.commit(CommitRequest::default()).unwrap();

    let sizes: Vec<i64> = {
        let conn = Connection::open(store.dirs().meta_db()).unwrap();
        let mut stmt = conn.prepare("SELECT size FROM packs").unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert!(sizes.len() >= 5, "5 MiB in 1 MiB packs: {sizes:?}");
    let sealed_entry = 24 + 16 + crate::padme((9 + chunk_len) as u64) as i64;
    for size in sizes {
        // Entry bytes stay at most one entry over the target; the header,
        // footer and trailer come on top.
        assert!(
            size <= target as i64 + sealed_entry + 4_096,
            "pack of {size} bytes"
        );
    }
}

#[test]
fn commit_makes_objects_visible() {
    let env = TestEnv::new();
    let (store, identity) = new_store(&env);
    let txn = store
        .begin_write_with(WriteOptions {
            pack_target: 4_096,
            ..WriteOptions::default()
        })
        .unwrap();
    let snap = put_snapshot(&txn, b"hello", None);
    // Enough puts to pass one dedupe batch, in packs small enough that
    // several are sealed (fsynced and renamed) before the commit.
    let chunks: Vec<ObjectId> = (0..300)
        .map(|seed| {
            txn.put(ObjectKind::Chunk, &noise(3_000, 1_000 + seed))
                .unwrap()
        })
        .collect();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while pack_files(&store) < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "writer never sealed a pack"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // Sealed packs on disk are still invisible to readers until COMMIT.
    for id in [snap.id, snap.row.root, chunks[0]] {
        assert!(!store.has(&id).unwrap());
    }

    let outcome = txn
        .commit(CommitRequest {
            snapshot: Some(snap.row.clone()),
            ref_update: Some(RefUpdate {
                name: main_ref(),
                expect_version: None,
                new_snapshot: snap.id,
                ownership: None,
            }),
            ..CommitRequest::default()
        })
        .unwrap();
    assert_eq!(
        outcome,
        CommitOutcome::Committed {
            new_ref_version: Some(1)
        }
    );
    assert!(store.has(&snap.id).unwrap());
    assert_eq!(fs::read_dir(store.dirs().tmp()).unwrap().count(), 0);

    // Everything survives a reopen and reads back checked.
    let repo_id = store.repo_id();
    drop(store);
    let identities: Vec<Box<dyn age::Identity>> = vec![Box::new(identity)];
    let store = Store::open(&env.paths(), repo_id, &identities).unwrap();
    let snapshot = store.get_snapshot(&snap.id).unwrap();
    assert_eq!(snapshot.root, snap.row.root);
    let tree = store.get_tree(&snapshot.root).unwrap();
    let Entry::File { chunks, .. } = &tree.entries()[0] else {
        panic!("expected a file entry");
    };
    assert_eq!(store.get(&chunks[0]).unwrap(), b"hello");
    assert_eq!(store.db().snapshot_row(&snap.id).unwrap(), Some(snap.row));
    let head = store
        .db()
        .read_ref(&main_ref(), store.crypto())
        .unwrap()
        .unwrap();
    assert_eq!((head.snapshot, head.version), (snap.id, 1));
}

#[test]
fn ref_create_then_update() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let assigned = Ownership {
        fence: 1,
        owner: Some("ab".repeat(16)),
        owner_name: Some("desk".into()),
        lease_ms: 90_000,
    };
    let commit = |content: &[u8], parent: Option<ObjectId>, expect: Option<u64>| {
        let txn = store.begin_write().unwrap();
        let snap = put_snapshot(&txn, content, parent);
        let outcome = txn
            .commit(CommitRequest {
                snapshot: Some(snap.row.clone()),
                ref_update: Some(RefUpdate {
                    name: main_ref(),
                    expect_version: expect,
                    new_snapshot: snap.id,
                    ownership: expect.is_none().then(|| assigned.clone()),
                }),
                ..CommitRequest::default()
            })
            .unwrap();
        (snap.id, outcome)
    };

    let (first, created) = commit(b"one", None, None);
    assert_eq!(
        created,
        CommitOutcome::Committed {
            new_ref_version: Some(1)
        }
    );
    let (second, updated) = commit(b"two", Some(first), Some(1));
    assert_eq!(
        updated,
        CommitOutcome::Committed {
            new_ref_version: Some(2)
        }
    );
    let head = store
        .db()
        .read_ref(&main_ref(), store.crypto())
        .unwrap()
        .unwrap();
    assert_eq!((head.snapshot, head.version), (second, 2));
    assert_eq!(head.ownership(), assigned);

    // Creating again, or updating from a stale version, conflicts.
    for stale in [None, Some(1)] {
        let (_, outcome) = commit(b"three", Some(first), stale);
        let CommitOutcome::RefConflict {
            current: Some(current),
        } = outcome
        else {
            panic!("expected a conflict, got {outcome:?}");
        };
        assert_eq!((current.snapshot, current.version), (second, 2));
    }
    let refs = store.db().list_refs(store.crypto()).unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].name, main_ref());
}

#[test]
fn ref_conflict_rolls_back_everything() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let txn = store.begin_write().unwrap();
    let first = put_snapshot(&txn, b"one", None);
    txn.commit(CommitRequest {
        snapshot: Some(first.row.clone()),
        ref_update: Some(RefUpdate {
            name: main_ref(),
            expect_version: None,
            new_snapshot: first.id,
            ownership: None,
        }),
        ..CommitRequest::default()
    })
    .unwrap();
    let (snapshots, objects) = (count(&store, "snapshots"), count(&store, "objects"));

    let txn = store.begin_write().unwrap();
    let second = put_snapshot(&txn, b"two", Some(first.id));
    let outcome = txn
        .commit(CommitRequest {
            snapshot: Some(second.row.clone()),
            ref_update: Some(RefUpdate {
                name: main_ref(),
                expect_version: Some(7),
                new_snapshot: second.id,
                ownership: None,
            }),
            stat_cache: vec![stat_row(b"a.txt")],
            checkout: Some(CheckoutRow {
                path: b"/work".to_vec(),
                ref_name: main_ref(),
                created_at: 1,
            }),
            ..CommitRequest::default()
        })
        .unwrap();
    assert!(matches!(
        outcome,
        CommitOutcome::RefConflict { current: Some(_) }
    ));
    assert_eq!(count(&store, "snapshots"), snapshots);
    assert_eq!(count(&store, "objects"), objects);
    assert_eq!(count(&store, "stat_cache"), 0);
    assert_eq!(count(&store, "checkouts"), 0);
    assert!(!store.has(&second.id).unwrap());
    let head = store
        .db()
        .read_ref(&main_ref(), store.crypto())
        .unwrap()
        .unwrap();
    assert_eq!((head.snapshot, head.version), (first.id, 1));
}

#[test]
fn commit_rejects_missing_root() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let txn = store.begin_write().unwrap();
    let snap = put_snapshot(&txn, b"x", None);
    let missing = ObjectId::from_bytes([0xee; 32]);
    let result = txn.commit(CommitRequest {
        snapshot: Some(SnapshotRow {
            root: missing,
            ..snap.row
        }),
        ref_update: Some(RefUpdate {
            name: main_ref(),
            expect_version: None,
            new_snapshot: snap.id,
            ownership: None,
        }),
        ..CommitRequest::default()
    });
    assert!(
        matches!(result, Err(StoreError::MissingRoot(id)) if id == missing),
        "{result:?}"
    );
    assert_eq!(count(&store, "snapshots"), 0);
    assert_eq!(count(&store, "refs"), 0);
    assert_eq!(count(&store, "objects"), 0);
}

#[test]
fn abort_leaves_no_trace() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let txn = store
        .begin_write_with(WriteOptions {
            pack_target: 4_096,
            ..WriteOptions::default()
        })
        .unwrap();
    for seed in 0..10 {
        txn.put(ObjectKind::Chunk, &noise(3_000, seed)).unwrap();
    }
    put_snapshot(&txn, b"x", None);
    txn.abort().unwrap();

    for table in ["packs", "objects", "snapshots", "refs"] {
        assert_eq!(count(&store, table), 0, "{table}");
    }
    assert_eq!(fs::read_dir(store.dirs().tmp()).unwrap().count(), 0);
    assert_eq!(pack_files(&store), 0);
    // The lock was released with the transaction.
    store.begin_write().unwrap().abort().unwrap();
}

#[test]
fn get_verifies_hash() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let txn = store.begin_write().unwrap();
    let id = txn.put(ObjectKind::Chunk, &noise(5_000, 3)).unwrap();
    txn.commit(CommitRequest::default()).unwrap();
    assert!(store.get(&id).is_ok());

    let location = store.db().lookup(&id).unwrap().unwrap();
    let path = store.dirs().pack_path(&location.pack_id);
    let mut bytes = fs::read(&path).unwrap();
    bytes[location.pack_offset as usize + 100] ^= 0x01;
    fs::write(&path, &bytes).unwrap();

    let result = store.get(&id);
    assert!(
        matches!(&result, Err(StoreError::Corrupt { id: Some(bad), .. }) if *bad == id),
        "{result:?}"
    );
    assert!(matches!(
        store.get(&ObjectId::from_bytes([1; 32])),
        Err(StoreError::NotFound(_))
    ));
}
