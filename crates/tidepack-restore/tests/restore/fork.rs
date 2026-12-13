//! Forks: a second working copy on its own ref, sharing nothing writable
//! with the original.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use tidepack_core::{ObjectId, RefName};
use tidepack_engine::Engine;
use tidepack_restore::{ForkStats, GitLayout, RestoreError, fork};
use tidepack_testkit::{TestEnv, read_tree};

use crate::support::*;

/// A workspace with files, an executable, a symlink and an empty folder,
/// aged so the stat cache trusts it, and one snapshot of it.
fn source(env: &TestEnv, engine: &Engine) -> (PathBuf, ObjectId) {
    let ws = env.workspace("shop-api");
    write(&ws, "src/main.rs", b"fn main() {}\n");
    write(&ws, "src/lib/deep.rs", &vec![b'd'; 70_000]);
    let script = write(&ws, "run.sh", b"#!/bin/sh\n");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    symlink("src/main.rs", ws.join("main-link")).unwrap();
    fs::create_dir(ws.join("empty")).unwrap();
    age_files(&ws);
    snap(engine, &ws);
    (ws, head(engine, "main").unwrap())
}

fn head(engine: &Engine, name: &str) -> Option<ObjectId> {
    let store = engine.store();
    store
        .db()
        .read_ref(&RefName::parse(name).unwrap(), store.crypto())
        .unwrap()
        .map(|state| state.snapshot)
}

fn fork_to(
    engine: &Engine,
    ws: &Path,
    snapshot: ObjectId,
    to: &Path,
    name: &str,
) -> tidepack_restore::Result<ForkStats> {
    fork(
        engine,
        &checkout(ws),
        snapshot,
        to,
        &RefName::parse(name).unwrap(),
    )
}

#[test]
fn fork_equals_snapshot() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let (ws, snapshot) = source(&env, &engine);
    let to = env.root().join("shop-api-try");
    let stats = fork_to(&engine, &ws, snapshot, &to, "fork/try").unwrap();

    assert_eq!(read_tree(&to).unwrap(), read_tree(&ws).unwrap());
    // Every file came from the unchanged source folder, none from the store.
    assert_eq!(
        (stats.reflinked + stats.copied, stats.from_store),
        (3, 0),
        "{stats:?}"
    );
    assert_eq!(head(&engine, "fork/try"), Some(snapshot));
    let key = to.canonicalize().unwrap();
    let row = engine
        .store()
        .db()
        .checkout(key.as_os_str().as_encoded_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(row.ref_name.as_str(), "fork/try");
}

#[test]
fn fork_uses_store_for_changed_files() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let (ws, snapshot) = source(&env, &engine);
    // Same size, different bytes, after the snapshot.
    fs::write(ws.join("src/main.rs"), b"fn evil() {}\n").unwrap();
    let to = env.root().join("fork");
    let stats = fork_to(&engine, &ws, snapshot, &to, "fork/clean").unwrap();
    assert_eq!(fs::read(to.join("src/main.rs")).unwrap(), b"fn main() {}\n");
    assert_eq!(stats.from_store, 1, "{stats:?}");
}

#[test]
fn edit_in_fork_doesnt_touch_original() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let (ws, snapshot) = source(&env, &engine);
    let before = read_tree(&ws).unwrap();
    let to = env.root().join("fork");
    fork_to(&engine, &ws, snapshot, &to, "fork/edit").unwrap();
    for (path, meta) in walk(&to) {
        if meta.is_file() {
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_len(0)
                .unwrap();
            fs::write(&path, b"changed in the fork").unwrap();
        }
    }
    assert_eq!(read_tree(&ws).unwrap(), before);
}

/// Rows: `fork_refuses_existing_dir`, `fork_ref_must_be_new`, a fork
/// inside the workspace, and a fork of an older snapshot whose recorded
/// `.git` is a gitfile (even though the source folder is standalone by
/// the time of the fork). Each refusal leaves no ref and no new folder.
#[test]
fn fork_refusals() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let (ws, snapshot) = source(&env, &engine);
    let taken = env.root().join("taken");
    fs::create_dir(&taken).unwrap();
    fork_to(
        &engine,
        &ws,
        snapshot,
        &env.root().join("first"),
        "fork/used",
    )
    .unwrap();

    // A snapshot taken while `.git` was a gitfile, then the source folder
    // becomes standalone. Forking that older snapshot must still refuse:
    // the snapshot, not today's folder, decides.
    write(&ws, ".git", b"gitdir: /elsewhere/.git/worktrees/shop-api\n");
    snap(&engine, &ws);
    let linked_snapshot = head(&engine, "main").unwrap();
    fs::remove_file(ws.join(".git")).unwrap();
    fs::create_dir(ws.join(".git")).unwrap();

    let linked_to = env.root().join("linked-fork");
    let rows: [(&str, ObjectId, PathBuf, &str); 4] = [
        (
            "fork_refuses_existing_dir",
            snapshot,
            taken.clone(),
            "fork/a",
        ),
        (
            "fork_ref_must_be_new",
            snapshot,
            env.root().join("second"),
            "fork/used",
        ),
        (
            "fork_refuses_inside_workspace",
            snapshot,
            ws.join("nested"),
            "fork/b",
        ),
        (
            "fork_refuses_linked_snapshot",
            linked_snapshot,
            linked_to.clone(),
            "fork/linked",
        ),
    ];
    for (name, snap_id, to, ref_name) in rows {
        let result = fork_to(&engine, &ws, snap_id, &to, ref_name);
        let ok = match name {
            "fork_refuses_existing_dir" => matches!(result, Err(RestoreError::TargetExists { .. })),
            "fork_ref_must_be_new" => matches!(result, Err(RestoreError::RefExists { .. })),
            "fork_refuses_linked_snapshot" => matches!(
                result,
                Err(RestoreError::NotPortable {
                    layout: GitLayout::GitFile
                })
            ),
            _ => matches!(result, Err(RestoreError::InsideWorkspace { .. })),
        };
        assert!(ok, "{name}: {result:?}");
        if ref_name != "fork/used" {
            assert_eq!(head(&engine, ref_name), None, "{name}");
        }
    }
    assert!(!env.root().join("second").exists());
    assert!(!ws.join("nested").exists());
    assert!(!linked_to.exists());
    assert_eq!(fs::read_dir(&taken).unwrap().count(), 0);
}
