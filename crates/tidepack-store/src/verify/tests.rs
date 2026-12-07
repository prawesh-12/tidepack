use std::fs;

use rusqlite::{Connection, params};
use tidepack_chunk::ChunkParams;
use tidepack_core::{CaptureMethod, Encode, Entry, ObjectKind, RefName, Snapshot, TreeBuilder};
use tidepack_testkit::TestEnv;

use super::*;
use crate::db::SnapshotRow;
use crate::pack::{PackWriter, seal_plain};
use crate::rebuild::{RefsSource, rebuild_index};
use crate::store::{InitParams, Store};
use crate::writer::{CommitRequest, RefUpdate};

struct Fixture {
    _env: TestEnv,
    store: Store,
    identity: age::pq::Identity,
}

impl Fixture {
    fn new() -> Self {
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
        Self {
            _env: env,
            store,
            identity,
        }
    }

    fn identities(&self) -> Vec<Box<dyn age::Identity>> {
        vec![Box::new(self.identity.clone())]
    }

    fn raw(&self) -> Connection {
        Connection::open(self.store.dirs().meta_db()).unwrap()
    }

    /// Commit a one-file snapshot and move `branch` to it (creating it, or
    /// from version `expect`). Returns (snapshot, chunk).
    fn snap(
        &self,
        content: &[u8],
        parent: Option<ObjectId>,
        created_at_ms: u64,
        branch: &str,
        expect: Option<u64>,
    ) -> (ObjectId, ObjectId) {
        let txn = self.store.begin_write().unwrap();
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
            created_at_ms,
            method: CaptureMethod::DoubleScan,
            machine_id: "machine".to_owned(),
            machine_name: "laptop".to_owned(),
            message: "test".to_owned(),
            workspace_path: b"/work".to_vec(),
            sessions: None,
            tool_version: "tidepack 0".to_owned(),
        };
        let id = txn.put(ObjectKind::Snapshot, &snapshot.encode()).unwrap();
        txn.commit(CommitRequest {
            snapshot: Some(SnapshotRow {
                id,
                root,
                first_parent: parent,
                log_parent: parent,
                created_at_ms,
                machine_name: "laptop".to_owned(),
                message: "test".to_owned(),
                method: CaptureMethod::DoubleScan,
            }),
            ref_update: Some(RefUpdate {
                name: RefName::parse(branch).unwrap(),
                expect_version: expect,
                new_snapshot: id,
                ownership: None,
            }),
            ..CommitRequest::default()
        })
        .unwrap();
        (id, chunk)
    }

    fn verify(&self, read_data: bool) -> VerifyReport {
        verify(&self.store, VerifyOptions { read_data }).unwrap()
    }

    fn pack_of(&self, id: &ObjectId) -> (String, std::path::PathBuf, u64) {
        let location = self.store.db().lookup(id).unwrap().unwrap();
        (
            hex::encode(location.pack_id.0),
            self.store.dirs().pack_path(&location.pack_id),
            location.pack_offset,
        )
    }
}

#[test]
fn verify_clean_store() {
    let fixture = Fixture::new();
    let (first, _) = fixture.snap(b"one", None, 1_000, "main", None);
    fixture.snap(b"two", Some(first), 2_000, "main", Some(1));
    for read_data in [false, true] {
        let report = fixture.verify(read_data);
        assert_eq!(report.problems, Vec::new(), "read_data={read_data}");
        assert!(report.is_ok());
        assert_eq!((report.snapshots, report.trees, report.refs), (2, 2, 1));
        assert!(report.packs >= 1 && report.objects == 6, "{report:?}");
    }
}

#[test]
fn verify_detects_missing_object() {
    let fixture = Fixture::new();
    let (snapshot, chunk) = fixture.snap(b"one", None, 1_000, "main", None);
    fixture
        .raw()
        .execute(
            "DELETE FROM objects WHERE id = ?1",
            [chunk.as_bytes().as_slice()],
        )
        .unwrap();
    let report = fixture.verify(false);
    assert!(!report.is_ok());
    assert!(
        report.problems.contains(&Problem::MissingObject {
            id: chunk,
            needed_by: Some(snapshot)
        }),
        "{:?}",
        report.problems
    );
}

/// Breaks the index, given the chunk id.
type BreakIndex = fn(&Connection, &[u8]);

#[test]
fn verify_detects_index_mismatch() {
    let cases: [(&str, BreakIndex); 2] = [
        ("moved_offset", |conn, id| {
            conn.execute(
                "UPDATE objects SET pack_offset = pack_offset + 1 WHERE id = ?1",
                [id],
            )
            .unwrap();
        }),
        ("pack_row_without_file", |conn, _| {
            conn.execute(
                "INSERT INTO packs(pack_id, is_tree, size, created_at) VALUES (?1, 0, 1, 1)",
                [[7u8; 32].as_slice()],
            )
            .unwrap();
        }),
    ];
    for (name, break_index) in cases {
        let fixture = Fixture::new();
        let (_, chunk) = fixture.snap(b"one", None, 1_000, "main", None);
        let (pack, _, _) = fixture.pack_of(&chunk);
        break_index(&fixture.raw(), chunk.as_bytes());
        let report = fixture.verify(false);
        let expected = if name == "moved_offset" {
            pack
        } else {
            hex::encode([7u8; 32])
        };
        assert!(!report.is_ok(), "{name}");
        assert!(
            report.problems.iter().any(|problem| matches!(
                problem,
                Problem::IndexMismatch { pack, .. } if *pack == expected
            )),
            "{name}: {:?}",
            report.problems
        );
    }
}

#[test]
fn verify_detects_flipped_byte() {
    let fixture = Fixture::new();
    let content = vec![0x5a_u8; 4_000];
    let (_, chunk) = fixture.snap(&content, None, 1_000, "main", None);
    let (pack, path, offset) = fixture.pack_of(&chunk);
    let mut bytes = fs::read(&path).unwrap();
    bytes[offset as usize + 40] ^= 0x01;
    fs::write(&path, &bytes).unwrap();

    let report = fixture.verify(true);
    assert!(!report.is_ok());
    assert!(
        report.problems.contains(&Problem::CorruptPack {
            pack: pack.clone(),
            reason: "content does not match its name".to_owned()
        }),
        "{:?}",
        report.problems
    );
    assert!(
        report.problems.iter().any(|problem| matches!(
            problem,
            Problem::CorruptObject { pack: Some(p), id, .. } if *p == pack && *id == chunk
        )),
        "{:?}",
        report.problems
    );
}

#[test]
fn verify_detects_tampered_ref() {
    let fixture = Fixture::new();
    fixture.snap(b"one", None, 1_000, "main", None);
    let conn = fixture.raw();
    // A ref row whose numbers no longer match its sealed record (a
    // rollback), or that names an owner the record doesn't (a machine
    // given renewals it was never granted).
    for (change, undo, expect) in [
        (
            "UPDATE refs SET version = version + 1",
            "UPDATE refs SET version = version - 1",
            "numbers",
        ),
        (
            "UPDATE refs SET owner = 'eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee'",
            "UPDATE refs SET owner = NULL",
            "owner",
        ),
    ] {
        conn.execute(change, []).unwrap();
        let report = fixture.verify(false);
        assert!(!report.is_ok(), "{expect}");
        assert!(
            matches!(&report.problems[..], [Problem::TamperedRef { reason, .. }] if reason.contains(expect)),
            "{expect}: {:?}",
            report.problems
        );
        conn.execute(undo, []).unwrap();
        assert!(fixture.verify(false).is_ok(), "{expect}: undone");
    }
}

#[test]
fn verify_reports_orphans_but_passes() {
    let fixture = Fixture::new();
    fixture.snap(b"one", None, 1_000, "main", None);
    // A pack sealed by a writer that crashed before COMMIT.
    let crypto = fixture.store.crypto().clone();
    let mut writer = PackWriter::create(fixture.store.dirs(), false, crypto.clone()).unwrap();
    let plain = b"orphaned".to_vec();
    let id = crypto.keys.id_key().for_chunk(&plain);
    writer
        .append(
            id,
            ObjectKind::Chunk,
            &seal_plain(&crypto, id, ObjectKind::Chunk, &plain).unwrap(),
        )
        .unwrap();
    let orphan = writer.seal().unwrap();
    let stale = fixture.store.dirs().tmp().join("half-written");
    fs::write(&stale, b"x").unwrap();

    let report = fixture.verify(true);
    assert!(report.is_ok(), "{:?}", report.problems);
    assert_eq!(
        report.problems,
        vec![
            Problem::OrphanPack {
                pack: hex::encode(orphan.id.0)
            },
            Problem::StaleTmp { path: stale }
        ]
    );
}

#[test]
fn rebuild_after_deleting_meta_db() {
    let fixture = Fixture::new();
    let (first, _) = fixture.snap(b"one", None, 1_000, "main", None);
    let (newest, _) = fixture.snap(b"two", Some(first), 3_000, "main", Some(1));
    let (side, _) = fixture.snap(b"three", Some(first), 2_000, "side", None);
    let dirs = fixture.store.dirs().clone();
    let repo_id = fixture.store.repo_id();
    let identities = fixture.identities();
    let Fixture { _env, store, .. } = fixture;
    drop(store);
    for suffix in ["", "-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{suffix}", dirs.meta_db().display()));
    }

    let report = rebuild_index(&dirs, repo_id, &identities).unwrap();
    assert_eq!(report.backup, None);
    assert!(report.config_defaulted);
    assert_eq!(report.snapshots, 3);
    assert_eq!(
        report.refs,
        RefsSource::Heads {
            main: Some(newest),
            recovered: vec![(
                RefName::parse(&format!("recovered/{}", &side.to_string()[..12])).unwrap(),
                side
            )],
        }
    );

    let store = Store::open_dirs(dirs, repo_id, &identities).unwrap();
    let main = store
        .db()
        .read_ref(&RefName::parse("main").unwrap(), store.crypto())
        .unwrap()
        .unwrap();
    assert_eq!(main.snapshot, newest);
    let row = store.db().snapshot_row(&newest).unwrap().unwrap();
    assert_eq!(
        (row.first_parent, row.log_parent),
        (Some(first), Some(first))
    );
    for (id, content) in [(first, &b"one"[..]), (newest, b"two"), (side, b"three")] {
        let root = store.get_snapshot(&id).unwrap().root;
        let tree = store.get_tree(&root).unwrap();
        let Entry::File { chunks, .. } = &tree.entries()[0] else {
            panic!("not a file");
        };
        assert_eq!(store.get(&chunks[0]).unwrap(), content);
    }
    let check = verify(&store, VerifyOptions { read_data: true }).unwrap();
    assert_eq!(check.problems, Vec::new());
}

#[test]
fn rebuild_keeps_refs_from_readable_db() {
    let fixture = Fixture::new();
    let (first, _) = fixture.snap(b"one", None, 1_000, "main", None);
    let (feature, _) = fixture.snap(b"two", Some(first), 2_000, "feature", None);
    fixture.snap(b"three", None, 3_000, "doomed", None);
    let conn = fixture.raw();
    conn.execute(
        "INSERT INTO checkouts(path, ref_name, created_at) VALUES (?1, 'feature', 5)",
        params![b"/work".as_slice()],
    )
    .unwrap();
    // One ref row tampered with: it must be dropped, not copied.
    let doomed = crate::refs::hidden_ref_name(
        &fixture.store.crypto().keys,
        &RefName::parse("doomed").unwrap(),
    );
    conn.execute(
        "UPDATE refs SET sealed = zeroblob(80) WHERE hidden = ?1",
        [doomed.as_slice()],
    )
    .unwrap();
    drop(conn);
    fs::write(fixture.store.dirs().tmp().join("leftover"), b"x").unwrap();
    let dirs = fixture.store.dirs().clone();
    let repo_id = fixture.store.repo_id();
    let identities = fixture.identities();
    let Fixture { _env, store, .. } = fixture;
    drop(store);

    let report = rebuild_index(&dirs, repo_id, &identities).unwrap();
    assert_eq!(report.refs, RefsSource::Copied { refs: 2 });
    assert_eq!(report.dropped_refs, 1);
    assert!(!report.config_defaulted);
    assert!(report.backup.as_ref().is_some_and(|path| path.is_file()));

    let store = Store::open_dirs(dirs, repo_id, &identities).unwrap();
    assert_eq!(store.config().workspace_name, "shop-api");
    let head = |name: &str| {
        store
            .db()
            .read_ref(&RefName::parse(name).unwrap(), store.crypto())
            .unwrap()
            .map(|state| state.snapshot)
    };
    assert_eq!(head("feature"), Some(feature));
    assert_eq!(head("main"), Some(first));
    assert_eq!(head("doomed"), None);
    assert_eq!(
        store
            .db()
            .checkout(b"/work")
            .unwrap()
            .unwrap()
            .ref_name
            .as_str(),
        "feature"
    );
    let check = verify(&store, VerifyOptions::default()).unwrap();
    assert_eq!(check.problems, Vec::new(), "tmp/ emptied, nothing broken");
}
