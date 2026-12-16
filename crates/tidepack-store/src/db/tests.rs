use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::time::{Duration, Instant};

use tidepack_chunk::ChunkParams;
use tidepack_testkit::TestEnv;

use super::*;
use crate::lock::StoreLock;
use crate::store::{InitParams, Store};

fn init_params(recipients: Vec<Box<dyn age::Recipient + Send>>) -> InitParams {
    InitParams {
        workspace_name: "shop-api".to_owned(),
        chunk: ChunkParams::default(),
        recipients,
    }
}

fn new_store(env: &TestEnv) -> (Store, age::pq::Identity) {
    let identity = age::pq::Identity::generate();
    let store = Store::init(
        &env.paths(),
        init_params(vec![Box::new(identity.to_public())]),
    )
    .unwrap();
    (store, identity)
}

/// A raw connection for planting rows the store writer would write.
fn raw(store: &Store) -> Connection {
    Connection::open(store.dirs().meta_db()).unwrap()
}

fn id(byte: u8, rest: u8) -> ObjectId {
    let mut bytes = [rest; 32];
    bytes[0] = byte;
    ObjectId::from_bytes(bytes)
}

#[test]
fn create_sets_pragmas() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let conn = raw(&store);
    let pragma = |name: &str| -> String {
        conn.query_row(&format!("PRAGMA {name}"), [], |row| {
            row.get::<_, rusqlite::types::Value>(0)
        })
        .map(|value| format!("{value:?}"))
        .unwrap()
    };
    // Persistent per-file settings, read through a fresh connection.
    assert_eq!(pragma("journal_mode"), r#"Text("wal")"#);
    assert_eq!(pragma("auto_vacuum"), "Integer(2)", "INCREMENTAL");

    // Per-connection settings, read through the store's own connection.
    let own = store.db();
    let value = |name: &str| -> i64 {
        own.conn
            .query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(value("synchronous"), 2, "FULL");
    assert_eq!(value("foreign_keys"), 1);
    assert_eq!(value("busy_timeout"), 30_000);
}

#[test]
fn schema_v1_pinned() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let conn = raw(&store);
    let mut stmt = conn
        .prepare("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name")
        .unwrap();
    let dump: Vec<String> = stmt
        .query_map([], |row| {
            Ok(format!(
                "{} {}\n{}",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    insta::assert_snapshot!(dump.join("\n\n"));
}

#[test]
fn store_modes_are_private() {
    // umask is process-global: save and restore it so sibling tests
    // under plain `cargo test` (shared process) are not poisoned.
    let previous_umask = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0));
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let root = store.dirs().root().to_path_buf();
    StoreLock::acquire(&store.dirs().lock_file(), Duration::ZERO).unwrap();

    let mut seen = BTreeMap::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            let relative = path
                .strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let relative = if relative.starts_with("keys/") {
                "keys/<key-id>.age".to_owned()
            } else {
                relative
            };
            seen.insert(relative, (meta.is_dir(), meta.mode() & 0o777));
            if meta.is_dir() {
                stack.push(path);
            }
        }
    }
    assert_eq!(fs::metadata(&root).unwrap().mode() & 0o777, 0o700);
    for (path, (is_dir, mode)) in &seen {
        let expected = if *is_dir { 0o700 } else { 0o600 };
        assert_eq!(*mode, expected, "{path}");
    }
    let names: HashSet<&str> = seen.keys().map(String::as_str).collect();
    for required in [
        "meta.db",
        "store.lock",
        "keys",
        "keys/<key-id>.age",
        "packs",
        "tmp",
    ] {
        assert!(
            names.contains(required),
            "{required} missing from {names:?}"
        );
    }

    // A store folder others can write into is refused.
    drop(store);
    fs::set_permissions(&root, fs::Permissions::from_mode(0o770)).unwrap();
    let repo_id = root.file_name().unwrap().to_str().unwrap().parse().unwrap();
    let result = Store::open(&env.paths(), repo_id, &[]);
    assert!(
        matches!(&result, Err(StoreError::Io(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
        "{result:?}"
    );
    rustix::process::umask(previous_umask);
}

#[test]
fn open_existing() {
    let env = TestEnv::new();
    let (store, identity) = new_store(&env);
    let repo_id = store.repo_id();
    let meta = store.db().meta().clone();
    drop(store);

    let identities: Vec<Box<dyn age::Identity>> = vec![Box::new(identity)];
    let reopened = Store::open(&env.paths(), repo_id, &identities).unwrap();
    assert_eq!(reopened.db().meta(), &meta);
    assert!(!reopened.db().is_read_only());
    assert_eq!(reopened.config().workspace_name, "shop-api");
    assert_eq!(reopened.config().chunk, ChunkParams::default());
}

#[test]
fn open_newer_schema_is_read_only() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let path = store.dirs().meta_db();
    drop(store);
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE meta SET value = 99 WHERE key = 'schema_version'",
            [],
        )
        .unwrap();

    let db = MetaDb::open(&path).unwrap();
    assert!(db.is_read_only());
    assert!(matches!(
        db.check_writable(),
        Err(StoreError::ReadOnly { found: 99 })
    ));
    let write = db.conn.execute("DELETE FROM packs", []);
    assert!(write.is_err(), "the connection itself refuses writes");
    drop(db);
    let version: i64 = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, 99, "never migrated down");
}

#[test]
fn lookup_many_batches() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let conn = raw(&store);
    let pack = [7u8; 32];
    conn.execute(
        "INSERT INTO packs(pack_id, is_tree, size, created_at) VALUES (?1, 0, 1, 0)",
        [pack.as_slice()],
    )
    .unwrap();
    // 1,200 ids span three batches; every third one is stored.
    let ids: Vec<ObjectId> = (0..1_200u32)
        .map(|n| {
            let mut bytes = [0u8; 32];
            bytes[..4].copy_from_slice(&n.to_be_bytes());
            ObjectId::from_bytes(bytes)
        })
        .collect();
    for (n, id) in ids.iter().enumerate().filter(|(n, _)| n % 3 == 0) {
        conn.execute(
            "INSERT INTO objects(id, pack_id, kind, pack_offset, stored_len) VALUES (?1, ?2, 1, ?3, 50)",
            params![id.as_bytes().as_slice(), pack.as_slice(), n as i64],
        )
        .unwrap();
    }
    let found = store.db().lookup_many(&ids).unwrap();
    assert_eq!(found.len(), ids.len());
    for (n, location) in found.iter().enumerate() {
        match location {
            Some(location) => {
                assert_eq!(n % 3, 0);
                assert_eq!(location.pack_offset, n as u64);
                assert_eq!(location.pack_id, PackId(pack));
                assert_eq!(Some(*location), store.db().lookup(&ids[n]).unwrap());
            }
            None => assert_ne!(n % 3, 0, "row {n} missing"),
        }
    }
}

#[test]
fn resolve_prefix_cases() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let conn = raw(&store);
    let snapshots = [id(0xab, 0x11), id(0xab, 0x22), id(0xcd, 0x11)];
    for snapshot in snapshots {
        conn.execute(
            "INSERT INTO snapshots(id, root, created_at_ms, machine_name, message, method)
             VALUES (?1, ?1, 0, 'laptop', '', 1)",
            [snapshot.as_bytes().as_slice()],
        )
        .unwrap();
    }
    let resolve = |prefix: &str| store.db().resolve_prefix(prefix).unwrap();
    assert_eq!(resolve("ef0000"), vec![], "none");
    assert_eq!(resolve("cd1111"), vec![snapshots[2]], "one");
    assert_eq!(
        resolve("CD111"),
        vec![snapshots[2]],
        "odd length, upper case"
    );
    assert_eq!(resolve("ab"), vec![snapshots[0], snapshots[1]], "ambiguous");
    assert_eq!(
        resolve(&snapshots[1].to_string()),
        vec![snapshots[1]],
        "full id"
    );
    assert_eq!(
        store
            .db()
            .snapshot_row(&snapshots[1])
            .unwrap()
            .map(|row| row.machine_name),
        Some("laptop".to_owned())
    );
}

#[test]
fn second_writer_waits_then_fails() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let path = store.dirs().lock_file();
    let _held = StoreLock::acquire(&path, Duration::ZERO).unwrap();

    let started = Instant::now();
    let second = StoreLock::acquire(&path, Duration::from_secs(1));
    let waited = started.elapsed();
    assert!(
        matches!(second, Err(StoreError::StoreBusy { holder_pid: Some(pid) }) if pid == std::process::id()),
        "{second:?}"
    );
    assert!(waited >= Duration::from_secs(1), "gave up after {waited:?}");
    let message = StoreLock::acquire(&path, Duration::ZERO)
        .unwrap_err()
        .to_string();
    assert!(
        message.contains(&std::process::id().to_string()),
        "{message}"
    );
}

#[test]
fn lock_released_on_drop() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let path = store.dirs().lock_file();
    drop(StoreLock::acquire(&path, Duration::ZERO).unwrap());
    assert!(StoreLock::acquire(&path, Duration::ZERO).is_ok());
}

/// A hardware-key plugin whose device is unplugged: wrapping fails.
struct UnpluggedPlugin;

impl age::Recipient for UnpluggedPlugin {
    fn wrap_file_key(
        &self,
        _file_key: &age_core::format::FileKey,
    ) -> Result<
        (
            Vec<age_core::format::Stanza>,
            std::collections::HashSet<String>,
        ),
        age::EncryptError,
    > {
        Err(age::EncryptError::Io(std::io::Error::other(
            "device not found",
        )))
    }
}

#[test]
fn init_is_all_or_nothing() {
    let env = TestEnv::new();
    let identity = age::pq::Identity::generate();
    // The key file for the second recipient fails after meta.db and the
    // first key file were written.
    let result = Store::init(
        &env.paths(),
        init_params(vec![
            Box::new(identity.to_public()),
            Box::new(UnpluggedPlugin),
        ]),
    );
    assert!(result.is_err());
    let left: Vec<_> = fs::read_dir(env.paths().home())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "half-made store left behind: {left:?}");
}

#[test]
fn readonly_open_refuses_other_schema_versions() {
    let env = TestEnv::new();
    let (store, _) = new_store(&env);
    let path = store.dirs().meta_db();
    {
        let conn = raw(&store);
        conn.execute(
            "UPDATE meta SET value = 99 WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    }
    let refused = MetaDb::open_readonly(&path).unwrap_err();
    assert!(
        refused.to_string().contains("schema version 99"),
        "{refused}"
    );
    let refused = MetaDb::open_existing(&path).unwrap_err();
    assert!(
        refused.to_string().contains("schema version 99"),
        "{refused}"
    );
}
