#![expect(
    clippy::unwrap_used,
    reason = "test fixtures may panic when setup fails"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "fixtures build and break folders with std::fs on purpose"
)]

mod diff;
mod fork;
mod portability;
mod property;
mod support;

use std::fs::{self, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::{PermissionsExt, symlink};

use tidepack_core::{Entry, ObjectKind, TreeBuilder};
use tidepack_restore::{RestoreError, RestoreOptions, SafeRoot, apply_restore, plan_restore};
use tidepack_store::{CommitRequest, StoreError};
use tidepack_testkit::{NodeModel, TestEnv, TreeModel, materialize, read_tree};

use support::*;

#[test]
fn safe_root_refuses_symlink_component() {
    let env = TestEnv::new();
    let ws = env.workspace("w");
    let outside = env.workspace("outside");
    symlink(&outside, ws.join("a")).unwrap();
    fs::create_dir(ws.join("real")).unwrap();
    let root = SafeRoot::open(&ws).unwrap();

    for (name, result) in [
        ("mkdir_all", root.mkdir_all(b"a/b").map(drop)),
        ("open_dir", root.open_dir(b"a").map(drop)),
        ("open_parent", root.open_parent(b"a/b").map(drop)),
        ("remove_all", root.remove_all(b"a/b").map(drop)),
    ] {
        assert!(
            matches!(result, Err(RestoreError::Unsafe { ref path }) if path == "a"),
            "{name}: {result:?}"
        );
    }
    for bad in [
        &b"../x"[..],
        b"real/../a",
        b"/etc",
        b"real//x",
        b"real/./x",
        b"a\0b",
    ] {
        assert!(
            matches!(root.mkdir_all(bad), Err(RestoreError::BadPath { .. })),
            "{}",
            String::from_utf8_lossy(bad)
        );
    }
    // Removing the link removes the link, not what it points to.
    fs::write(outside.join("kept"), b"x").unwrap();
    root.remove_all(b"a").unwrap();
    assert!(!ws.join("a").exists());
    assert_eq!(fs::read(outside.join("kept")).unwrap(), b"x");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
}

#[test]
fn plan_lists_out_of_scope_losses() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    write(&ws, ".tidepackignore", b"cache/\n");
    write(&ws, "keep.txt", b"keep");
    write(&ws, "data", b"a file in the snapshot");
    let (target, _) = snap(&engine, &ws);

    // Since then: `old/` appeared (to be deleted) and `data` became a
    // folder (to become a file again). Both hold files no snapshot tracks.
    write(&ws, "old/notes.md", b"in scope");
    write(&ws, "old/.env", b"SECRET=1");
    write(&ws, "old/cache/blob", b"ignored");
    fs::remove_file(ws.join("data")).unwrap();
    write(&ws, "data/.env", b"SECRET=2");
    write(&ws, "data/in-scope.txt", b"in scope");

    let before = (read_tree(&ws).unwrap(), mtimes(&ws));
    let checkout = checkout(&ws);
    let plan = plan_restore(&engine, &checkout, target).unwrap();
    assert_eq!(
        plan.out_of_scope_losses(),
        [
            &b"data/.env"[..],
            b"old/.env",
            b"old/cache",
            b"old/cache/blob"
        ]
    );
    assert_eq!(
        before,
        (read_tree(&ws).unwrap(), mtimes(&ws)),
        "planning changed the folder"
    );

    let refused = apply_restore(&engine, &checkout, &plan, &RestoreOptions::default());
    assert!(
        matches!(&refused, Err(RestoreError::OutOfScopeLosses { paths }) if paths.len() == 4),
        "{refused:?}"
    );
    assert_eq!(
        before,
        (read_tree(&ws).unwrap(), mtimes(&ws)),
        "a refused restore changed the folder"
    );

    let forced = RestoreOptions {
        force: true,
        ..RestoreOptions::default()
    };
    apply_restore(&engine, &checkout, &plan, &forced).unwrap();
    assert!(!ws.join("old").exists());
    assert_eq!(
        fs::read(ws.join("data")).unwrap(),
        b"a file in the snapshot"
    );
}

#[test]
fn writes_exact_bytes_modes_mtimes() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    let big: Vec<u8> = (0..800_000u32)
        .flat_map(|n| n.wrapping_mul(2_654_435_761).to_le_bytes())
        .collect();
    for (path, content, perm, sec, nsec) in [
        (
            "plain.txt",
            &b"hello\n"[..],
            0o644,
            1_600_000_000,
            123_456_789,
        ),
        (
            "bin/run.sh",
            b"#!/bin/sh\necho hi\n",
            0o755,
            1_650_000_000,
            1,
        ),
        (
            "read-only.txt",
            b"look, don't touch",
            0o444,
            1_500_000_000,
            0,
        ),
        ("private", b"mine", 0o600, 1_400_000_000, 999_999_999),
        ("before-1970.txt", b"old", 0o640, -86_400, 500),
        ("empty", b"", 0o644, 1_000_000_000, 0),
        ("big.bin", &big, 0o644, 1_700_000_000, 42),
        (
            "locked/inside.txt",
            b"in a read-only folder",
            0o644,
            1_600_000_001,
            7,
        ),
    ] {
        let file = write(&ws, path, content);
        set_mtime(&file, time(sec, nsec));
        fs::set_permissions(&file, fs::Permissions::from_mode(perm)).unwrap();
    }
    fs::create_dir_all(ws.join("empty-dir/nested")).unwrap();
    symlink("plain.txt", ws.join("link")).unwrap();
    symlink("../nowhere", ws.join("bin/dangling")).unwrap();
    fs::set_permissions(ws.join("locked"), fs::Permissions::from_mode(0o555)).unwrap();
    let expected = (read_tree(&ws).unwrap(), mtimes(&ws));
    let (target, _) = snap(&engine, &ws);

    wipe(&ws);
    let stats = restore(&engine, &ws, target, RestoreOptions::default()).unwrap();

    assert_eq!((read_tree(&ws).unwrap(), mtimes(&ws)), expected);
    assert_eq!(stats.files_written, 8);
    assert!(temp_files(&ws).is_empty());
    make_writable(&ws);
}

#[test]
fn short_read_never_renamed() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    write(&ws, "a.txt", b"the version in the snapshot");
    let (target, _) = snap(&engine, &ws);
    write(&ws, "a.txt", b"a local edit");

    let a_txt = engine
        .walk_tree(target)
        .find_map(|item| {
            item.ok()
                .filter(|(path, _)| path == b"a.txt")
                .map(|(_, entry)| entry)
        })
        .expect("a.txt in tree");
    let Some(Entry::File { chunks, .. }) = Some(a_txt) else {
        panic!("a.txt missing from the snapshot");
    };
    let location = engine.store().db().lookup(&chunks[0]).unwrap().unwrap();
    let mut pack = OpenOptions::new()
        .read(true)
        .write(true)
        .open(engine.store().dirs().pack_path(&location.pack_id))
        .unwrap();
    pack.seek(SeekFrom::Start(
        location.pack_offset + u64::from(location.stored_len) / 2,
    ))
    .unwrap();
    pack.write_all(&[0x5a]).unwrap();
    drop(pack);

    let result = restore(&engine, &ws, target, RestoreOptions::default());
    assert!(
        matches!(result, Err(RestoreError::Store(StoreError::Corrupt { .. }))),
        "{result:?}"
    );
    assert_eq!(fs::read(ws.join("a.txt")).unwrap(), b"a local edit");
    assert_eq!(temp_files(&ws), Vec::<std::path::PathBuf>::new());
}

#[test]
fn type_changes_apply_cleanly() {
    let file = |bytes: &[u8]| NodeModel::File {
        bytes: bytes.to_vec(),
        perm: 0o644,
    };
    let dir = |perm, entries: Vec<(&str, NodeModel)>| NodeModel::Dir {
        perm,
        children: TreeModel {
            entries: entries
                .into_iter()
                .map(|(name, node)| (name.as_bytes().to_vec(), node))
                .collect(),
        },
    };
    let link = |target: &str| NodeModel::Symlink {
        target: target.as_bytes().to_vec(),
    };
    // (path, in the folder now, in the snapshot): the restore turns each
    // path from the first into the second.
    let rows = [
        (
            "file_to_dir",
            file(b"was a file"),
            dir(0o755, vec![("inner", file(b"x"))]),
        ),
        (
            "symlink_to_dir",
            link("sub"),
            dir(0o755, vec![("inner", file(b"y"))]),
        ),
        (
            "dir_to_file",
            dir(0o555, vec![("deep", dir(0o500, vec![("f", file(b"z"))]))]),
            file(b"now a file"),
        ),
        (
            "dir_to_symlink",
            dir(0o755, vec![("inner", file(b"w"))]),
            link("sub"),
        ),
        ("file_to_symlink", file(b"plain"), link("/")),
        ("symlink_to_file", link("sub"), file(b"plain")),
    ];
    let sub = dir(0o755, vec![("untouched", file(b"sub"))]);
    let mut snapshot = TreeModel::new();
    let mut now = TreeModel::new();
    snapshot.insert("sub", sub.clone());
    now.insert("sub", sub);
    for (name, before, after) in rows {
        now.insert(name, before);
        snapshot.insert(name, after);
    }

    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    materialize(&snapshot, &ws).unwrap();
    let (target, _) = snap(&engine, &ws);
    wipe(&ws);
    materialize(&now, &ws).unwrap();

    restore(&engine, &ws, target, RestoreOptions::default()).unwrap();
    assert_eq!(read_tree(&ws).unwrap(), snapshot);
    make_writable(&ws);
}

#[test]
fn restore_keeps_out_of_scope_files() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    write(&ws, ".tidepackignore", b"dist/\n");
    write(&ws, "src/a.rs", b"fn a() {}\n");
    write(&ws, ".env", b"TOKEN=abc");
    write(&ws, "dist/bundle.js", b"built");
    write(&ws, "src/.env.local", b"LOCAL=1");
    let (target, _) = snap(&engine, &ws);

    write(&ws, "src/a.rs", b"fn a() { changed() }\n");
    write(&ws, "src/b.rs", b"fn b() {}\n");
    write(&ws, "dist/chunk.js", b"also built");
    restore(&engine, &ws, target, RestoreOptions::default()).unwrap();

    assert_eq!(fs::read(ws.join("src/a.rs")).unwrap(), b"fn a() {}\n");
    assert!(!ws.join("src/b.rs").exists());
    for (path, content) in [
        (".env", &b"TOKEN=abc"[..]),
        ("dist/bundle.js", b"built"),
        ("dist/chunk.js", b"also built"),
        ("src/.env.local", b"LOCAL=1"),
    ] {
        assert_eq!(fs::read(ws.join(path)).unwrap(), content, "{path}");
    }
}

/// A restore killed mid-write leaves its temp files; the next restore
/// removes exactly those and nothing that only looks like them.
#[test]
fn restore_removes_stale_temps() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    write(&ws, "src/a.rs", b"fn a() {}\n");
    let (target, _) = snap(&engine, &ws);

    let stale = [
        ".a.rs.tidepack-tmp-0badc0de",
        "src/.a.rs.tidepack-tmp-12345678",
    ];
    let lookalikes = [
        ".b.rs.tidepack-tmp-0BADC0DE",
        ".a.rs.tidepack-tmp-123",
        "a.rs.tidepack-tmp-0badc0de",
        "..tidepack-tmp-0badc0de",
    ];
    for path in stale.iter().chain(&lookalikes) {
        write(&ws, path, b"half");
    }
    fs::create_dir(ws.join(".dir.tidepack-tmp-0badc0de")).unwrap();
    restore(&engine, &ws, target, RestoreOptions::default()).unwrap();

    for path in stale {
        assert!(!ws.join(path).exists(), "{path} left behind");
    }
    for path in lookalikes {
        assert_eq!(fs::read(ws.join(path)).unwrap(), b"half", "{path}");
    }
    assert!(ws.join(".dir.tidepack-tmp-0badc0de").is_dir());
    assert_eq!(fs::read(ws.join("src/a.rs")).unwrap(), b"fn a() {}\n");
}

#[test]
fn snap_after_restore_reads_nothing() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    for n in 0..20 {
        write(&ws, &format!("src/f{n}.rs"), format!("// {n}\n").as_bytes());
    }
    age_files(&ws);
    let (target, _) = snap(&engine, &ws);

    write(&ws, "src/f1.rs", b"// edited\n");
    write(&ws, "src/f2.rs", b"// edited too\n");
    fs::set_permissions(ws.join("src/f3.rs"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(ws.join("src/f4.rs")).unwrap();
    write(&ws, "src/new.rs", b"// new\n");
    let stats = restore(&engine, &ws, target, RestoreOptions::default()).unwrap();
    assert_eq!(stats.files_written + stats.files_fixed, 4);

    let (root, after) = snap(&engine, &ws);
    assert_eq!(root, target);
    assert_eq!(after.files_read, 0);
}

#[test]
fn case_collision_refused() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    // A tree made on a case-sensitive machine.
    let txn = engine.store().begin_write().unwrap();
    let chunk = txn.put(ObjectKind::Chunk, b"x").unwrap();
    let mut builder = TreeBuilder::new();
    for name in ["README", "Readme"] {
        builder
            .add(Entry::File {
                name: name.as_bytes().to_vec(),
                perm: 0o644,
                mtime_sec: 1_700_000_000,
                mtime_nsec: 0,
                size: 1,
                chunks: vec![chunk],
            })
            .unwrap();
    }
    let target = txn
        .put(
            ObjectKind::Tree,
            &tidepack_core::Encode::encode(&builder.build().unwrap()),
        )
        .unwrap();
    txn.commit(CommitRequest {
        snapshot: None,
        ref_update: None,
        stat_cache: Vec::new(),
        checkout: None,
        ..CommitRequest::default()
    })
    .unwrap();

    let checkout = checkout(&ws);
    let plan = plan_restore(&engine, &checkout, target).unwrap();
    assert_eq!(
        plan.case_pairs(),
        [(b"README".to_vec(), b"Readme".to_vec())]
    );
    let result = apply_restore(&engine, &checkout, &plan, &RestoreOptions::default());
    if env.case_sensitive() {
        result.unwrap();
        assert_eq!(fs::read_dir(&ws).unwrap().count(), 2);
    } else {
        assert!(
            matches!(result, Err(RestoreError::CaseCollision { .. })),
            "{result:?}"
        );
        assert_eq!(fs::read_dir(&ws).unwrap().count(), 0);
    }
}

#[test]
fn metadata_fixup_replaces_a_file_changed_since_planning() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("fixup");
    let file = write(&ws, "note", b"wanted");
    age_files(&ws);
    let (target, _) = snap(&engine, &ws);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    snap(&engine, &ws);
    let checkout = checkout(&ws);
    let plan = plan_restore(&engine, &checkout, target).unwrap();
    assert_eq!(plan.bytes_to_write(), 0);
    fs::remove_file(&file).unwrap();
    fs::write(&file, b"edited").unwrap();
    let options = RestoreOptions {
        durable: true,
        ..Default::default()
    };
    apply_restore(&engine, &checkout, &plan, &options).unwrap();
    assert_eq!(fs::read(file).unwrap(), b"wanted");
}

#[test]
fn guarded_restore_preserves_change_after_planning() {
    use tidepack_core::RefName;
    use tidepack_engine::Engine;
    use tidepack_restore::{apply_restore_guarded, verify_baseline};

    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    write(&ws, "keep.txt", b"keep\n");
    write(&ws, "a.txt", b"baseline\n");
    snap(&engine, &ws);
    let main_ref = RefName::parse("main").unwrap();
    let head_id = |engine: &Engine| {
        engine
            .store()
            .db()
            .read_ref(&main_ref, engine.store().crypto())
            .unwrap()
            .unwrap()
            .snapshot
    };
    let baseline = head_id(&engine);
    write(&ws, "a.txt", b"target\n");
    let (target, _) = snap(&engine, &ws);

    // The editor changes the file after planning. Publication exchanges
    // the finished file with it, verifies the displaced entry against
    // the baseline, and keeps the surprise instead of deleting it.
    let first = checkout(&ws);
    let plan = plan_restore(&engine, &first, target).unwrap();
    write(&ws, "a.txt", b"edited\n");
    let result = apply_restore_guarded(
        &engine,
        &first,
        &plan,
        &RestoreOptions::default(),
        Some(baseline),
        None,
    );
    let Err(RestoreError::Preserved { path, recovery }) = result else {
        panic!("expected Preserved, got {result:?}");
    };
    assert_eq!(path, "a.txt");
    assert_eq!(fs::read(ws.join("a.txt")).unwrap(), b"target\n");
    assert_eq!(fs::read(ws.join(&recovery)).unwrap(), b"edited\n");
    assert_eq!(fs::read(ws.join("keep.txt")).unwrap(), b"keep\n");

    // Baseline verification chunks afresh: a same-length edit with the
    // mtime restored still differs from the baseline.
    let ws2 = env.workspace("w2");
    let file2 = write(&ws2, "a.txt", b"baseline\n");
    snap(&engine, &ws2);
    let baseline2 = head_id(&engine);
    let mtime2 = fs::metadata(&file2).unwrap().modified().unwrap();
    fs::write(&file2, b"tampered\n").unwrap();
    set_mtime(&file2, mtime2);
    let second = checkout(&ws2);
    let unmatched = verify_baseline(&engine, &second, Some(baseline2), None);
    assert!(
        matches!(&unmatched, Err(RestoreError::DestinationChanged { paths }) if paths == &[b"a.txt".to_vec()]),
        "{unmatched:?}"
    );
    assert_eq!(fs::read(&file2).unwrap(), b"tampered\n");
}
