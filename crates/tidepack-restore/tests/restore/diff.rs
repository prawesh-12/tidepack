//! Diff between two trees and between a tree and a folder.

use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Arc;

use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use tidepack_core::{Entry, ObjectId, Tree};
use tidepack_restore::{Change, DiffOptions, TreeSource, diff_trees, diff_with_folder};
use tidepack_store::{Store, StoreError};
use tidepack_testkit::{NodeModel, TestEnv, TreeModel, materialize, mutate};

use crate::support::*;

fn changes(list: &[(&str, Change)]) -> Vec<(Vec<u8>, Change)> {
    list.iter()
        .map(|(path, change)| (path.as_bytes().to_vec(), *change))
        .collect()
}

#[test]
fn diff_trees_table() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    let old = time(1_600_000_000, 0);
    for (path, content) in [
        ("keep.txt", &b"same"[..]),
        ("mod.txt", b"one"),
        ("perm.sh", b"echo"),
        ("retype", b"a file"),
        ("gone.txt", b"bye"),
        ("dir/inner.txt", b"inner"),
        ("touched.txt", b"same bytes"),
    ] {
        set_mtime(&write(&ws, path, content), old);
    }
    symlink("a", ws.join("link")).unwrap();
    let (a, _) = snap(&engine, &ws);

    write(&ws, "mod.txt", b"two");
    fs::set_permissions(ws.join("perm.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(ws.join("retype")).unwrap();
    write(&ws, "retype/child", b"now a folder");
    fs::remove_file(ws.join("gone.txt")).unwrap();
    write(&ws, "new.txt", b"hello");
    write(&ws, "newdir/x", b"x");
    fs::remove_file(ws.join("link")).unwrap();
    symlink("b", ws.join("link")).unwrap();
    fs::set_permissions(ws.join("dir"), fs::Permissions::from_mode(0o700)).unwrap();
    set_mtime(&ws.join("touched.txt"), time(1_650_000_000, 0));
    let (b, _) = snap(&engine, &ws);

    let expected = changes(&[
        ("dir", Change::PermChanged),
        ("gone.txt", Change::Deleted),
        ("link", Change::SymlinkChanged),
        ("mod.txt", Change::Modified),
        ("new.txt", Change::Added),
        ("newdir", Change::Added),
        ("newdir/x", Change::Added),
        ("perm.sh", Change::PermChanged),
        ("retype", Change::TypeChanged),
    ]);
    let store = engine.store().as_ref();
    assert_eq!(
        diff_trees(store, a, b, DiffOptions::default()).unwrap(),
        expected
    );

    let with_mtime = diff_trees(store, a, b, DiffOptions { mtime: true }).unwrap();
    let mut expected_mtime = expected.clone();
    expected_mtime.push((b"touched.txt".to_vec(), Change::Modified));
    assert_eq!(with_mtime, expected_mtime);

    // The other way round, additions are deletions.
    let back = diff_trees(store, b, a, DiffOptions::default()).unwrap();
    assert!(back.contains(&(b"gone.txt".to_vec(), Change::Added)));
    assert!(back.contains(&(b"newdir/x".to_vec(), Change::Deleted)));
    assert!(
        diff_trees(store, a, a, DiffOptions::default())
            .unwrap()
            .is_empty()
    );
}

/// Records every tree diff asks for.
struct Counting<'s> {
    store: &'s Store,
    asked: RefCell<Vec<ObjectId>>,
}

impl TreeSource for Counting<'_> {
    fn tree(&self, id: &ObjectId) -> Result<Arc<Tree>, StoreError> {
        self.asked.borrow_mut().push(*id);
        self.store.get_tree(id)
    }
}

#[test]
fn diff_skips_equal_subtrees() {
    let env = TestEnv::new();
    let engine = engine(&env);
    let ws = env.workspace("w");
    for n in 0..5 {
        write(&ws, &format!("shared/level/{n}/file.txt"), b"shared");
    }
    write(&ws, "top.txt", b"one");
    let (a, _) = snap(&engine, &ws);
    write(&ws, "top.txt", b"two");
    let (b, _) = snap(&engine, &ws);

    let counting = Counting {
        store: engine.store(),
        asked: RefCell::new(Vec::new()),
    };
    let found = diff_trees(&counting, a, b, DiffOptions::default()).unwrap();
    assert_eq!(found, changes(&[("top.txt", Change::Modified)]));
    assert!(counting.asked.borrow().contains(&a));
    assert!(counting.asked.borrow().contains(&b));
    let shared_entry = engine
        .walk_tree(a)
        .find_map(|item| {
            item.ok()
                .filter(|(path, _)| path == b"shared")
                .map(|(_, entry)| entry)
        })
        .expect("shared missing");
    let Entry::Dir { tree: shared, .. } = shared_entry else {
        panic!("shared is a dir");
    };
    assert!(!counting.asked.borrow().contains(&shared));
}

#[test]
fn diff_with_folder_matches_snap() {
    let file = |bytes: &[u8], perm| NodeModel::File {
        bytes: bytes.to_vec(),
        perm,
    };
    let mut src = TreeModel::new();
    for n in 0..8 {
        src.insert(
            format!("m{n}.rs"),
            file(format!("mod {n};\n").as_bytes(), 0o644),
        );
    }
    let mut model = TreeModel::new();
    model.insert(
        "src",
        NodeModel::Dir {
            perm: 0o755,
            children: src,
        },
    );
    model.insert("run.sh", file(b"#!/bin/sh\n", 0o755));
    model.insert("big.bin", file(&vec![7u8; 1_500_000], 0o644));
    model.insert(
        "docs",
        NodeModel::Dir {
            perm: 0o755,
            children: TreeModel::new(),
        },
    );
    model.insert(
        "link",
        NodeModel::Symlink {
            target: b"src".to_vec(),
        },
    );

    let env = TestEnv::new();
    let engine = engine(&env);
    for seed in 0..8u64 {
        let ws = env.workspace(&format!("seed-{seed}"));
        materialize(&model, &ws).unwrap();
        let (recorded, _) = snap(&engine, &ws);
        mutate(&ws, &mut ChaCha8Rng::seed_from_u64(seed), 4).unwrap();

        let from_folder =
            diff_with_folder(&engine, recorded, &checkout(&ws), DiffOptions::default()).unwrap();
        let (now, _) = snap(&engine, &ws);
        let from_trees = diff_trees(
            engine.store().as_ref(),
            recorded,
            now,
            DiffOptions::default(),
        )
        .unwrap();
        assert_eq!(from_folder, from_trees, "seed {seed}");
        assert!(!from_trees.is_empty(), "seed {seed} changed nothing");
        make_writable(&ws);
    }
}
