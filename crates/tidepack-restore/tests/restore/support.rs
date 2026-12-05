//! Shared setup: a store, snapshots, restores and folder fixtures.

use std::collections::BTreeMap;
use std::fs::{self, File, FileTimes};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tidepack_chunk::ChunkParams;
use tidepack_core::{ObjectId, RefName};
use tidepack_engine::{
    Checkout, Engine, Machine, NoProgress, SnapMethod, SnapOptions, SnapOutcome, SnapStats,
};
use tidepack_restore::{RestoreOptions, RestoreStats, apply_restore, plan_restore};
use tidepack_scan::ScanRules;
use tidepack_store::{InitParams, Store};
use tidepack_testkit::TestEnv;

pub fn engine(env: &TestEnv) -> Engine {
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

pub fn checkout(path: &Path) -> Checkout {
    Checkout {
        path: path.to_path_buf(),
        ref_name: RefName::parse("main").unwrap(),
        rules: ScanRules::default(),
    }
}

/// Snapshot the folder (always a new snapshot); returns its root tree and
/// the snap's stats.
pub fn snap(engine: &Engine, folder: &Path) -> (ObjectId, SnapStats) {
    let options = SnapOptions {
        message: "test".to_owned(),
        method: SnapMethod::Hook,
        sessions: None,
        allow_empty: true,
    };
    match engine
        .snap(&checkout(folder), options, &NoProgress)
        .unwrap()
    {
        SnapOutcome::Created { id, stats, .. } => {
            (engine.store().get_snapshot(&id).unwrap().root, stats)
        }
        other => panic!("expected a snapshot, got {other:?}"),
    }
}

pub fn restore(
    engine: &Engine,
    folder: &Path,
    root: ObjectId,
    options: RestoreOptions,
) -> tidepack_restore::Result<RestoreStats> {
    let checkout = checkout(folder);
    let plan = plan_restore(engine, &checkout, root)?;
    apply_restore(engine, &checkout, &plan, &options)
}

pub fn write(root: &Path, path: &str, content: &[u8]) -> PathBuf {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, content).unwrap();
    path
}

pub fn time(sec: i64, nsec: u32) -> SystemTime {
    let base = if sec >= 0 {
        UNIX_EPOCH + Duration::from_secs(sec.unsigned_abs())
    } else {
        UNIX_EPOCH - Duration::from_secs(sec.unsigned_abs())
    };
    base + Duration::from_nanos(u64::from(nsec))
}

pub fn set_mtime(path: &Path, when: SystemTime) {
    File::open(path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(when))
        .unwrap();
}

/// Give every file below `dir` an old modification time, so the stat
/// cache trusts it.
pub fn age_files(dir: &Path) {
    for (path, meta) in walk(dir) {
        if meta.is_file() {
            set_mtime(&path, time(1_700_000_000, 0));
        }
    }
}

/// Every file's mtime in nanoseconds, by path relative to `dir`.
pub fn mtimes(dir: &Path) -> BTreeMap<Vec<u8>, i64> {
    walk(dir)
        .into_iter()
        .filter(|(_, meta)| meta.is_file())
        .map(|(path, meta)| {
            (
                path.strip_prefix(dir)
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
                    .to_vec(),
                meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
            )
        })
        .collect()
}

/// Every path below `dir`, never following symlinks.
pub fn walk(dir: &Path) -> Vec<(PathBuf, fs::Metadata)> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let meta = fs::symlink_metadata(&path).unwrap();
        let is_dir = meta.is_dir();
        found.push((path.clone(), meta));
        if is_dir {
            found.extend(walk(&path));
        }
    }
    found
}

/// Delete everything inside `dir`, read-only folders included.
pub fn wipe(dir: &Path) {
    make_writable(dir);
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if fs::symlink_metadata(&path).unwrap().is_dir() {
            fs::remove_dir_all(&path).unwrap();
        } else {
            fs::remove_file(&path).unwrap();
        }
    }
}

pub fn make_writable(dir: &Path) {
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
    for (path, meta) in walk(dir) {
        if meta.is_dir() {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
}

/// Names below `dir` that look like restore temp files.
pub fn temp_files(dir: &Path) -> Vec<PathBuf> {
    walk(dir)
        .into_iter()
        .map(|(path, _)| path)
        .filter(|path| {
            path.as_os_str()
                .as_bytes()
                .windows(13)
                .any(|w| w == b"tidepack-tmp-")
        })
        .collect()
}
