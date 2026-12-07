#![expect(
    clippy::unwrap_used,
    reason = "test fixtures may panic when setup fails"
)]

use std::fs::{self, File, FileTimes};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, SystemTime};

use tidepack_chunk::ChunkParams;
use tidepack_core::{Entry, ObjectId, RefName};
use tidepack_engine::{
    Checkout, Engine, Machine, NoProgress, SnapMethod, SnapOptions, SnapOutcome, SnapStats,
};
use tidepack_scan::ScanRules;
use tidepack_store::{InitParams, Store};
use tidepack_testkit::TestEnv;

/// The entry at `path` under `root`, via the public tree walk.
fn entry_at(engine: &Engine, root: ObjectId, path: &[u8]) -> Option<Entry> {
    engine.walk_tree(root).find_map(|item| {
        item.ok()
            .filter(|(found, _)| found == path)
            .map(|(_, entry)| entry)
    })
}

fn engine(env: &TestEnv) -> Engine {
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
    Engine::new(
        Arc::new(store),
        Machine {
            id: "machine-1".to_owned(),
            name: "laptop".to_owned(),
        },
    )
}

fn checkout(path: &Path) -> Checkout {
    Checkout {
        path: path.to_path_buf(),
        ref_name: main(),
        rules: ScanRules::default(),
    }
}

fn main() -> RefName {
    RefName::parse("main").unwrap()
}

fn options(method: SnapMethod) -> SnapOptions {
    SnapOptions {
        message: "test".to_owned(),
        method,
        sessions: None,
        allow_empty: false,
    }
}

fn write(root: &Path, path: &str, content: &[u8]) -> PathBuf {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    path
}

/// Give every file the same, old modification time.
fn age_files(dir: &Path) {
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            age_files(&path);
        } else if meta.is_file() {
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(old))
                .unwrap();
        }
    }
}

fn created(outcome: SnapOutcome) -> (ObjectId, SnapStats) {
    match outcome {
        SnapOutcome::Created { id, stats, .. } => (id, stats),
        other => panic!("expected a new snapshot, got {other:?}"),
    }
}

fn head(engine: &Engine) -> (ObjectId, u64) {
    let state = engine
        .store()
        .db()
        .read_ref(&main(), engine.store().crypto())
        .unwrap()
        .unwrap();
    (state.snapshot, state.version)
}

/// File contents under `root`, rebuilt from the store.
fn stored_files(engine: &Engine, root: ObjectId) -> Vec<(String, Vec<u8>)> {
    engine
        .walk_tree(root)
        .filter_map(|item| match item.unwrap() {
            (path, Entry::File { chunks, .. }) => Some((
                String::from_utf8(path).unwrap(),
                chunks
                    .iter()
                    .flat_map(|id| engine.store().get(id).unwrap())
                    .collect(),
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn snap_small_tree_roundtrips_objects() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    let big: Vec<u8> = (0..3_000_000u32).flat_map(|n| n.to_le_bytes()).collect();
    write(&ws, "src/main.rs", b"fn main() {}\n");
    write(&ws, "empty.txt", b"");
    write(&ws, "assets/big.bin", &big);
    let (id, stats) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
            .unwrap(),
    );
    let root = engine.store().get_snapshot(&id).unwrap().root;
    assert_eq!(
        stored_files(&engine, root),
        [
            ("assets/big.bin".to_owned(), big),
            ("empty.txt".to_owned(), Vec::new()),
            ("src/main.rs".to_owned(), b"fn main() {}\n".to_vec()),
        ]
    );
    assert_eq!(stats.files, 3);
    assert!(
        stats.new_chunks > 3,
        "the 12 MB file is cut into several chunks"
    );
}

#[test]
fn tree_ids_match_expected() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let mut roots = Vec::new();
    for name in ["first/place", "second"] {
        let ws = env.workspace(name);
        write(&ws, "a.txt", b"same");
        write(&ws, "dir/b.txt", b"content");
        age_files(&ws);
        let checkout = Checkout {
            ref_name: RefName::parse(&format!("ref-{}", roots.len())).unwrap(),
            ..checkout(&ws)
        };
        let (id, _) = created(
            engine
                .snap(&checkout, options(SnapMethod::Hook), &NoProgress)
                .unwrap(),
        );
        roots.push(engine.store().get_snapshot(&id).unwrap().root);
    }
    assert_eq!(roots[0], roots[1]);
}

#[test]
fn empty_folders_kept() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    fs::create_dir_all(ws.join("logs/archive")).unwrap();
    let (id, _) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
            .unwrap(),
    );
    let root = engine.store().get_snapshot(&id).unwrap().root;
    let Some(Entry::Dir { tree, .. }) = entry_at(&engine, root, b"logs/archive") else {
        panic!("empty folder missing");
    };
    assert!(engine.store().get_tree(&tree).unwrap().is_empty());
}

#[test]
fn first_snap_creates_main() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    write(&ws, "a.txt", b"one");
    let (id, stats) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Manual), &NoProgress)
            .unwrap(),
    );
    assert_eq!(head(&engine), (id, 1));
    let snapshot = engine.store().get_snapshot(&id).unwrap();
    assert!(snapshot.parents.is_empty());
    assert_eq!(snapshot.machine_name, "laptop");
    assert_eq!(snapshot.workspace_path, ws.as_os_str().as_encoded_bytes());
    assert_eq!(stats.method, Some(tidepack_core::CaptureMethod::DoubleScan));
    let checkout_row = engine
        .store()
        .db()
        .checkout(ws.as_os_str().as_encoded_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(checkout_row.ref_name, main());
}

#[test]
fn second_snap_has_parent() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    write(&ws, "a.txt", b"one");
    let (first, _) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
            .unwrap(),
    );
    write(&ws, "a.txt", b"two");
    let (second, _) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
            .unwrap(),
    );
    assert_eq!(
        engine.store().get_snapshot(&second).unwrap().parents,
        [first]
    );
    assert_eq!(head(&engine), (second, 2));
    let row = engine.store().db().snapshot_row(&second).unwrap().unwrap();
    assert_eq!(
        (row.first_parent, row.log_parent),
        (Some(first), Some(first))
    );
}

#[test]
fn second_snap_reads_only_changed_files() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    for n in 0..20 {
        write(
            &ws,
            &format!("src/file{n}.rs"),
            format!("// {n}").as_bytes(),
        );
    }
    age_files(&ws);
    let (_, first) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
            .unwrap(),
    );
    assert_eq!(first.files_read, 20);

    write(&ws, "src/file7.rs", b"// changed");
    let (id, second) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
            .unwrap(),
    );
    assert_eq!(second.files_read, 1);
    assert_eq!(second.bytes_read, b"// changed".len() as u64);
    let root = engine.store().get_snapshot(&id).unwrap().root;
    let files = stored_files(&engine, root);
    assert_eq!(files.len(), 20);
    assert!(files.contains(&("src/file7.rs".to_owned(), b"// changed".to_vec())));
}

#[test]
fn no_changes_makes_no_snapshot() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    write(&ws, "a.txt", b"one");
    let (id, _) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
            .unwrap(),
    );
    let again = engine
        .snap(&checkout(&ws), options(SnapMethod::Manual), &NoProgress)
        .unwrap();
    assert_eq!(again, SnapOutcome::NoChanges { head: id });
    assert_eq!(head(&engine), (id, 1));
}

#[test]
fn allow_empty_makes_one() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    write(&ws, "a.txt", b"one");
    let (first, _) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
            .unwrap(),
    );
    let forced = SnapOptions {
        allow_empty: true,
        ..options(SnapMethod::Hook)
    };
    let (second, _) = created(engine.snap(&checkout(&ws), forced, &NoProgress).unwrap());
    assert_ne!(first, second);
    assert_eq!(head(&engine), (second, 2));
}

#[test]
fn concurrent_snaps_both_land() {
    let env = TestEnv::new();
    let engine = engine(&env);
    // Two folders on one ref, snapped at once: like two hooks firing
    // together on two checkouts of the same workspace.
    let folders: Vec<PathBuf> = ["one", "two"]
        .iter()
        .map(|name| {
            let ws = env.workspace(name);
            write(&ws, "who.txt", name.as_bytes());
            ws
        })
        .collect();
    let barrier = Arc::new(Barrier::new(2));
    let handles: Vec<_> = folders
        .into_iter()
        .map(|ws| {
            let (engine, barrier) = (engine.clone(), barrier.clone());
            thread::spawn(move || {
                barrier.wait();
                engine
                    .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
                    .unwrap()
            })
        })
        .collect();
    let ids: Vec<ObjectId> = handles
        .into_iter()
        .map(|handle| created(handle.join().unwrap()).0)
        .collect();

    let (tip, version) = head(&engine);
    assert_eq!(version, 2);
    let tip_snapshot = engine.store().get_snapshot(&tip).unwrap();
    let mut history = vec![tip];
    history.extend(tip_snapshot.parents.iter().copied());
    for id in ids {
        assert!(history.contains(&id), "snapshot {id} was lost");
    }
}

#[test]
fn walk_tree_order_is_bytes() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    // No B.txt/b.txt pair: case-insensitive filesystems (APFS by
    // default) would collapse them into one file.
    for path in [
        "d.txt",
        "B.txt",
        "a/z.txt",
        "a/b/c.txt",
        "a-b.txt",
        "\u{e9}.txt",
    ] {
        write(&ws, path, b"x");
    }
    let (id, _) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
            .unwrap(),
    );
    let root = engine.store().get_snapshot(&id).unwrap().root;
    let paths: Vec<String> = engine
        .walk_tree(root)
        .map(|item| String::from_utf8(item.unwrap().0).unwrap())
        .collect();
    assert_eq!(
        paths,
        [
            "B.txt",
            "a",
            "a/b",
            "a/b/c.txt",
            "a/z.txt",
            "a-b.txt",
            "d.txt",
            "\u{e9}.txt"
        ]
    );
}

#[test]
fn walk_tree_lookup_by_path() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    write(&ws, "a/b/c.txt", b"deep");
    std::os::unix::fs::symlink("c.txt", ws.join("a/b/link")).unwrap();
    let (id, _) = created(
        engine
            .snap(&checkout(&ws), options(SnapMethod::Hook), &NoProgress)
            .unwrap(),
    );
    let root = engine.store().get_snapshot(&id).unwrap().root;
    assert!(matches!(
        entry_at(&engine, root, b"a/b/c.txt"),
        Some(Entry::File { size: 4, .. })
    ));
    assert!(matches!(
        entry_at(&engine, root, b"a/b/link"),
        Some(Entry::Symlink { target, .. }) if target == b"c.txt"
    ));
    assert!(matches!(
        entry_at(&engine, root, b"a/b"),
        Some(Entry::Dir { .. })
    ));
    assert_eq!(entry_at(&engine, root, b"a/missing"), None);
    assert_eq!(entry_at(&engine, root, b"a/b/c.txt/under-a-file"), None);
}

/// Capture the test environment's Claude sessions into the store and
/// return the sessions tree id.
fn capture_sessions(env: &TestEnv, engine: &Engine, ws: &Path) -> Option<ObjectId> {
    let owned = tidepack_agents::adapters(&env.paths());
    let refs: Vec<&dyn tidepack_agents::SessionAdapter> =
        owned.iter().map(|a| a.as_ref()).collect();
    let store = engine.store().clone();
    let files = tidepack_agents::capture_files(&refs, ws, &[]).unwrap()?;
    let txn = store.begin_write().unwrap();
    let id = tidepack_agents::put_captured(&store, &txn, &files).unwrap();
    txn.commit(tidepack_store::CommitRequest::default())
        .unwrap();
    Some(id)
}

fn claude_session(env: &TestEnv, ws: &Path) {
    let cwd = ws.to_string_lossy().into_owned();
    let folder = env
        .paths()
        .claude_config_dir()
        .join("projects")
        .join(tidepack_agents::claude::encode_workspace_path(ws));
    write(
        &folder,
        "sid-1.jsonl",
        format!(
            "{{\"sessionId\":\"sid-1\",\"cwd\":\"{cwd}\",\"version\":\"2.1.337\",\"type\":\"user\",\"message\":{{\"content\":\"lorem\"}}}}\n"
        )
        .as_bytes(),
    );
}

#[test]
fn snap_captures_sessions() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("shop-api");
    write(&ws, "a.txt", b"one");
    claude_session(&env, &ws);
    let sessions = capture_sessions(&env, &engine, &ws).expect("sessions captured");
    let mut opts = options(SnapMethod::Hook);
    opts.sessions = Some(sessions);
    let (id, _) = created(engine.snap(&checkout(&ws), opts, &NoProgress).unwrap());
    let snapshot = engine.store().get_snapshot(&id).unwrap();
    assert_eq!(snapshot.sessions, Some(sessions));
    let paths: Vec<String> = engine
        .walk_tree(sessions)
        .map(|item| String::from_utf8(item.unwrap().0).unwrap())
        .collect();
    assert!(paths.contains(&"manifest.json".to_owned()), "{paths:?}");
    assert!(
        paths.contains(&"claude/sid-1.jsonl".to_owned()),
        "{paths:?}"
    );
    let manifest_entry = entry_at(&engine, sessions, b"manifest.json").expect("manifest in tree");
    let Entry::File { chunks, .. } = manifest_entry else {
        panic!("manifest is a file");
    };
    let bytes: Vec<u8> = chunks
        .iter()
        .flat_map(|c| engine.store().get(c).unwrap())
        .collect();
    let manifest = tidepack_agents::Manifest::from_bytes(&bytes).unwrap();
    let claude = manifest.agent(tidepack_agents::AgentKind::Claude).unwrap();
    assert_eq!(claude.last_session_id.as_deref(), Some("sid-1"));
    assert_eq!(claude.sessions[0].id, "sid-1");
}

#[test]
fn sessions_unchanged_no_new_snapshot() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("shop-api");
    write(&ws, "a.txt", b"one");
    claude_session(&env, &ws);
    let sessions = capture_sessions(&env, &engine, &ws).unwrap();
    let mut opts = options(SnapMethod::Hook);
    opts.sessions = Some(sessions);
    let first_sessions = sessions;
    let (id, _) = created(engine.snap(&checkout(&ws), opts, &NoProgress).unwrap());
    // Nothing changed on disk or in the captured sessions: no new snapshot.
    let sessions = capture_sessions(&env, &engine, &ws).unwrap();
    assert_eq!(sessions, first_sessions);
    let mut opts2 = options(SnapMethod::Hook);
    opts2.sessions = Some(sessions);
    match engine.snap(&checkout(&ws), opts2, &NoProgress).unwrap() {
        SnapOutcome::NoChanges { head } => assert_eq!(head, id),
        other => panic!("expected no new snapshot, got {other:?}"),
    }
}

#[test]
fn protected_paths_select_raw_chunks_even_when_content_is_shared() {
    use tidepack_chunk::Compression;
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("encode");
    let mut co = checkout(&ws);
    let existing = vec![b'a'; 8000];
    let shared = vec![b'b'; 8000];
    let ordinary = vec![b'c'; 8000];
    write(&ws, "old", &existing);
    let snap = |co: &Checkout| {
        engine
            .snap(co, options(SnapMethod::Manual), &NoProgress)
            .unwrap()
    };
    snap(&co);
    let store = engine.store();
    let encoding = |bytes: &[u8]| {
        let id = store.crypto().keys.id_key().for_chunk(bytes);
        let (_, encoding, checked) = store.get_with_encoding(&id).unwrap();
        assert_eq!(checked, bytes);
        encoding
    };
    assert_ne!(encoding(&existing), Compression::None);
    co.rules.never_compress.push("*.raw".to_owned());
    write(&ws, "z.raw", &shared);
    write(&ws, "a", &shared);
    write(&ws, "old.raw", &existing);
    write(&ws, "ordinary", &ordinary);
    snap(&co);
    assert_eq!(encoding(&existing), Compression::None);
    assert_eq!(encoding(&shared), Compression::None);
    assert_ne!(encoding(&ordinary), Compression::None);
}
