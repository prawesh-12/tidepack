use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;

use proptest::prelude::*;
use rand::SeedableRng;
use rand_chacha::ChaCha8Rng;
use tempfile::tempdir;
use tidepack_testkit::{
    NodeModel, TreeDiff, TreeGenConfig, TreeModel, arb_tree, diff_trees, materialize, mutate,
    read_tree,
};

fn file(bytes: &[u8], perm: u32) -> NodeModel {
    NodeModel::File {
        bytes: bytes.to_vec(),
        perm,
    }
}

fn dir(perm: u32, children: TreeModel) -> NodeModel {
    NodeModel::Dir { perm, children }
}

#[test]
fn materialize_sets_modes_and_symlinks() {
    let mut sub = TreeModel::new();
    sub.insert("nested", file(b"nested", 0o644));
    let mut model = TreeModel::new();
    model.insert("run.sh", file(b"#!/bin/sh\n", 0o755));
    model.insert("plain", file(b"plain", 0o644));
    model.insert(
        "link",
        NodeModel::Symlink {
            target: b"plain".to_vec(),
        },
    );
    model.insert("sub", dir(0o755, sub));
    model.insert("empty", dir(0o750, TreeModel::new()));

    let root = tempdir().unwrap();
    materialize(&model, root.path()).unwrap();

    let run = fs::metadata(root.path().join("run.sh")).unwrap();
    assert_eq!(run.permissions().mode() & 0o777, 0o755);
    let plain = fs::metadata(root.path().join("plain")).unwrap();
    assert_eq!(plain.permissions().mode() & 0o777, 0o644);
    let sub = fs::metadata(root.path().join("sub")).unwrap();
    assert_eq!(sub.permissions().mode() & 0o777, 0o755);
    let empty = fs::metadata(root.path().join("empty")).unwrap();
    assert_eq!(empty.permissions().mode() & 0o777, 0o750);

    let link = fs::symlink_metadata(root.path().join("link")).unwrap();
    assert!(link.file_type().is_symlink());
    assert_eq!(
        fs::read_link(root.path().join("link"))
            .unwrap()
            .as_os_str()
            .as_bytes(),
        b"plain"
    );
}

#[test]
fn read_tree_never_follows_symlinks() {
    let root = tempdir().unwrap();
    fs::write(root.path().join("real"), b"bytes").unwrap();
    fs::set_permissions(root.path().join("real"), fs::Permissions::from_mode(0o644)).unwrap();
    std::os::unix::fs::symlink("/", root.path().join("root-link")).unwrap();
    std::os::unix::fs::symlink("../..", root.path().join("up-link")).unwrap();

    let model = read_tree(root.path()).unwrap();

    assert_eq!(
        model.get(b"root-link"),
        Some(&NodeModel::Symlink {
            target: b"/".to_vec()
        })
    );
    assert_eq!(
        model.get(b"up-link"),
        Some(&NodeModel::Symlink {
            target: b"../..".to_vec()
        })
    );
    assert_eq!(model.get(b"real"), Some(&file(b"bytes", 0o644)));
}

#[test]
fn diff_reports_each_kind_of_change() {
    let mut left_dir = TreeModel::new();
    left_dir.insert("child", file(b"a", 0o644));
    let mut right_dir = TreeModel::new();
    right_dir.insert("child", file(b"b", 0o644));

    let mut left = TreeModel::new();
    left.insert("same", file(b"same", 0o644));
    left.insert("removed", file(b"gone", 0o644));
    left.insert("content", file(b"one", 0o644));
    left.insert("mode", file(b"mode", 0o644));
    left.insert("kind", file(b"file", 0o644));
    left.insert("dir", dir(0o755, left_dir));

    let mut right = TreeModel::new();
    right.insert("same", file(b"same", 0o644));
    right.insert("added", file(b"new", 0o644));
    right.insert("content", file(b"two", 0o644));
    right.insert("mode", file(b"mode", 0o755));
    right.insert("kind", dir(0o755, TreeModel::new()));
    right.insert("dir", dir(0o755, right_dir));

    let diffs = diff_trees(&left, &right);
    let described: Vec<String> = diffs.iter().map(ToString::to_string).collect();
    let has = |path: &str, needle: &str| {
        described
            .iter()
            .any(|line| line.contains(path) && line.contains(needle))
    };

    assert!(has("added", "added"), "{described:#?}");
    assert!(has("removed", "removed"), "{described:#?}");
    assert!(has("content", "content"), "{described:#?}");
    assert!(has("mode", "mode 0644 -> 0755"), "{described:#?}");
    assert!(has("kind", "type file -> dir"), "{described:#?}");
    assert!(has("dir/child", "content"), "{described:#?}");
    assert_eq!(diffs.len(), 6, "{described:#?}");
    assert!(
        diffs
            .iter()
            .any(|diff| matches!(diff, TreeDiff::Added(path) if path == b"added"))
    );
}

proptest! {
    #[test]
    fn arb_tree_roundtrips(model in arb_tree(TreeGenConfig::default())) {
        let root = tempdir().unwrap();
        if let Err(error) = materialize(&model, root.path()) {
            panic!("materialize failed: {error}\nmodel: {model:#?}");
        }
        let read = read_tree(root.path()).unwrap();
        prop_assert_eq!(read, model);
    }

    /// The insensitive spelling rules (case folding, NFC/NFD) must
    /// hold on any host: force them and round-trip anyway, as macOS
    /// CI does for real.
    #[test]
    fn arb_tree_insensitive_roundtrips(
        model in arb_tree(TreeGenConfig { case_sensitive: false, ..TreeGenConfig::default() })
    ) {
        let root = tempdir().unwrap();
        if let Err(error) = materialize(&model, root.path()) {
            panic!("materialize failed: {error}\nmodel: {model:#?}");
        }
        let read = read_tree(root.path()).unwrap();
        prop_assert_eq!(read, model);
    }
}

fn mutation_fixture() -> TreeModel {
    let mut nested = TreeModel::new();
    nested.insert("nested.txt", file(b"nested contents", 0o644));
    let mut model = TreeModel::new();
    model.insert("a.txt", file(b"hello world", 0o644));
    model.insert("run.sh", file(b"#!/bin/sh\necho hi\n", 0o755));
    model.insert("empty", file(b"", 0o644));
    model.insert("sub", dir(0o755, nested));
    model.insert(
        "link",
        NodeModel::Symlink {
            target: b"a.txt".to_vec(),
        },
    );
    model
}

#[test]
fn mutate_changes_something() {
    let original = mutation_fixture();
    for seed in 0..100 {
        let root = tempdir().unwrap();
        materialize(&original, root.path()).unwrap();
        let mut rng = ChaCha8Rng::seed_from_u64(seed);
        mutate(root.path(), &mut rng, 3).unwrap();
        let after = read_tree(root.path()).unwrap();
        assert_ne!(after, original, "seed {seed} produced no change");
    }
}

#[test]
fn mutate_is_deterministic_per_seed() {
    let original = mutation_fixture();
    for seed in 0..20 {
        let left = tempdir().unwrap();
        let right = tempdir().unwrap();
        materialize(&original, left.path()).unwrap();
        materialize(&original, right.path()).unwrap();
        mutate(left.path(), &mut ChaCha8Rng::seed_from_u64(seed), 8).unwrap();
        mutate(right.path(), &mut ChaCha8Rng::seed_from_u64(seed), 8).unwrap();
        assert_eq!(
            read_tree(left.path()).unwrap(),
            read_tree(right.path()).unwrap(),
            "seed {seed} diverged"
        );
    }
}
