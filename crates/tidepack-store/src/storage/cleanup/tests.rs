use tidepack_core::ObjectKind;
use tidepack_testkit::TestEnv;

use super::*;
use crate::store::InitParams;
use crate::{CommitRequest, Store};

fn fixture(env: &TestEnv) -> (Store, PackId) {
    let store = Store::init(
        &env.paths(),
        InitParams {
            workspace_name: "storage-test".into(),
            chunk: Default::default(),
            recipients: vec![Box::new(age::pq::Identity::generate().to_public())],
        },
    )
    .unwrap();
    let txn = store.begin_write().unwrap();
    txn.put(ObjectKind::Chunk, b"one fixture pack").unwrap();
    txn.commit(CommitRequest::default()).unwrap();
    let mut side = StorageSide::open(store.dirs().clone(), store.repo_id())
        .unwrap()
        .unwrap();
    let pack = side.list_packs(None).unwrap().0[0].id;
    side.gc_mark(&[pack]).unwrap();
    (store, pack)
}

// Backdate real marks only in this disposable store.
fn age_marks(store: &Store) {
    store
        .db()
        .conn()
        .execute(
            "UPDATE meta SET value=CAST('0' AS BLOB) WHERE key GLOB 'gc_mark:*'",
            [],
        )
        .unwrap();
}

#[test]
fn retirement_excludes_open_stores_and_preserves_foreign_entries() {
    let env = TestEnv::new();
    let (store, pack) = fixture(&env);
    let id = store.repo_id();
    let dirs = store.dirs().clone();
    let retire = || {
        StorageSide::open(dirs.clone(), id)
            .unwrap()
            .unwrap()
            .drop_repo(&pack_set_digest(&[pack]), 0, &ref_set_digest(&[]))
    };
    let mut collector = StorageSide::open(dirs.clone(), id).unwrap().unwrap();
    let held = (Vec::new(), vec![(pack, "grace".to_owned())]);
    assert_eq!(collector.preview_sweep(&[pack], 0).unwrap(), held);
    assert_eq!(
        collector
            .gc_sweep(&[pack], 0, &ref_set_digest(&[]))
            .unwrap(),
        held
    );
    drop(collector);
    assert_eq!(retire().unwrap(), held);
    age_marks(&store);
    assert!(matches!(retire(), Err(StoreError::CleanupConflict(_))));
    drop(store);
    // An earlier binary has an active SQLite connection but holds no
    // directory pin. This connection has already read the repository.
    let older = crate::MetaDb::open(&dirs.meta_db()).unwrap();
    assert!(matches!(retire(), Err(StoreError::CleanupConflict(_))));
    drop(older);
    let foreign = dirs.keys().join("backup.notes");
    fs::write(&foreign, b"keep me").unwrap();
    let refused = retire();
    assert!(
        matches!(&refused, Err(StoreError::CleanupPath(p)) if p == &foreign),
        "{refused:?}"
    );
    assert_eq!(fs::read(&foreign).unwrap(), b"keep me");
    assert!(dirs.pack_path(&pack).is_file());
    fs::remove_file(foreign).unwrap();
    let competing = StorageSide::open(dirs.clone(), id).unwrap().unwrap();
    assert!(matches!(retire(), Err(StoreError::CleanupConflict(_))));
    assert_eq!(
        competing
            .drop_repo(&pack_set_digest(&[pack]), 0, &ref_set_digest(&[]))
            .unwrap()
            .0,
        [pack]
    );
    assert!(!dirs.root().exists());
}

#[cfg(feature = "failpoints")]
#[test]
fn interrupted_cleanup_recovers_on_reopen() {
    use std::os::unix::process::ExitStatusExt;

    if let Some(id) = std::env::var_os("TIDEPACK_TEST_CLEANUP_REPO") {
        let id: RepoId = id.to_str().unwrap().parse().unwrap();
        let dirs = StoreDirs::at(
            PathBuf::from(std::env::var_os("TIDEPACK_HOME").unwrap()).join(id.to_string()),
        );
        let mut side = StorageSide::open(dirs, id).unwrap().unwrap();
        let pack = side.list_packs(None).unwrap().0[0].id;
        if std::env::var("TIDEPACK_FAILPOINT").unwrap() == "remote_gc.after_unindex" {
            side.gc_sweep(&[pack], 0, &ref_set_digest(&[])).unwrap();
        } else {
            side.drop_repo(&pack_set_digest(&[pack]), 0, &ref_set_digest(&[]))
                .unwrap();
        }
        panic!("the selected interruption did not happen");
    }
    for point in [
        "remote_gc.after_unindex",
        "remote_gc.before_detach",
        "remote_gc.after_detach",
        "remote_gc.after_reap_entry",
    ] {
        let env = TestEnv::new();
        let (store, pack) = fixture(&env);
        age_marks(&store);
        let dirs = store.dirs().clone();
        let id = store.repo_id();
        drop(store);
        let result = env
            .command(&std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::cleanup::tests::interrupted_cleanup_recovers_on_reopen",
            ])
            .current_dir(env.root())
            .env("TIDEPACK_TEST_CLEANUP_REPO", id.to_string())
            .env("TIDEPACK_FAILPOINT", point)
            .output()
            .unwrap();
        assert_eq!(result.status.signal(), Some(6), "{result:?}");
        let open = || StorageSide::open(dirs.clone(), id).unwrap();
        if point == "remote_gc.after_unindex" {
            assert!(dirs.pack_path(&pack).exists());
            let side = open().unwrap();
            assert_eq!(side.has_packs(&[pack]).unwrap(), [false]);
            assert!(!dirs.pack_path(&pack).exists());
        } else {
            if point == "remote_gc.before_detach" {
                let side = open().unwrap();
                assert_eq!(side.footers(&[pack]).unwrap().len(), 1);
                side.drop_repo(&pack_set_digest(&[pack]), 0, &ref_set_digest(&[]))
                    .unwrap();
            }
            assert!(open().is_none());
            assert_eq!(fs::read_dir(env.paths().home()).unwrap().count(), 0);
        }
    }
}

#[test]
fn sweep_rechecks_recreated_side_ref_at_same_version() {
    use crate::{CasOutcome, CasRequest, HiddenRef, RefState, hidden_ref_name, seal_ref_record};
    use tidepack_core::{ObjectId, RefName};

    let env = TestEnv::new();
    let (store, pack) = fixture(&env);
    age_marks(&store);
    let mut side = StorageSide::open(store.dirs().clone(), store.repo_id())
        .unwrap()
        .unwrap();
    let name = RefName::parse("main").unwrap().side("other", 1);
    let create = |side: &mut StorageSide, snapshot| {
        let state = RefState {
            name: name.clone(),
            snapshot,
            version: 1,
            fence: 0,
            owner: None,
            owner_name: None,
            lease_ms: 0,
        };
        let result = side
            .cas_ref(&CasRequest {
                hidden: HiddenRef(hidden_ref_name(&store.crypto().keys, &name)),
                machine: "other".into(),
                expect_version: None,
                fence: 0,
                expect_new_fence: 0,
                owner_change: None,
                force: false,
                new_sealed: seal_ref_record(store.crypto(), &state).unwrap(),
            })
            .unwrap();
        assert_eq!(
            result,
            CasOutcome::Ok {
                version: 1,
                fence: 0
            }
        );
    };
    create(&mut side, ObjectId::from_bytes([3; 32]));
    let observed = ref_set_digest(&side.list_refs().unwrap());
    assert!(store.delete_ref(&name).unwrap());
    create(&mut side, ObjectId::from_bytes([4; 32]));
    let (deleted, kept) = side.gc_sweep(&[pack], 0, &observed).unwrap();
    assert!(deleted.is_empty());
    assert_eq!(kept, [(pack, "refs changed".into())]);
    assert!(store.dirs().pack_path(&pack).is_file());
}
