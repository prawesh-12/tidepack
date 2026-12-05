//! Random trees: restore brings every one back exactly, and never writes
//! outside the workspace.

use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use proptest::prelude::*;
use proptest::test_runner::{Config, TestRunner};
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use tidepack_core::Entry;
use tidepack_engine::Engine;
use tidepack_restore::{RestoreOptions, apply_restore, plan_restore};
use tidepack_testkit::{
    NodeModel, TestEnv, TreeGenConfig, TreeModel, arb_tree, materialize, mutate, read_tree,
};

use crate::support::*;

/// Hands each case a store and an empty folder. A new store is made every
/// `STORE_CASES` cases, so slow mode doesn't fill the temp folder.
struct Cases {
    current: RefCell<Option<(Engine, TestEnv)>>,
    count: RefCell<u64>,
}

const STORE_CASES: u64 = 500;

impl Cases {
    fn new() -> Self {
        Self {
            current: RefCell::new(None),
            count: RefCell::new(0),
        }
    }

    fn next(&self) -> (Engine, PathBuf) {
        let mut count = self.count.borrow_mut();
        let mut current = self.current.borrow_mut();
        if count.is_multiple_of(STORE_CASES) {
            // The old store and its folders go with their TestEnv.
            *current = None;
            let env = TestEnv::new();
            *current = Some((engine(&env), env));
        }
        *count += 1;
        let (engine, env) = current.as_ref().unwrap();
        (engine.clone(), env.workspace(&format!("case-{count}")))
    }
}

fn cases(normal: u32, slow: u32) -> Config {
    let slow_mode = std::env::var_os("TIDEPACK_SLOW_TESTS").is_some_and(|value| value == "1");
    Config {
        cases: if slow_mode { slow } else { normal },
        failure_persistence: None,
        ..Config::default()
    }
}

#[test]
fn snap_restore_property() {
    let fixtures = Cases::new();
    let mut runner = TestRunner::new(cases(256, 5_000));
    runner
        .run(
            &(arb_tree(TreeGenConfig::default()), any::<u64>()),
            |(model, seed)| {
                let (engine, ws) = fixtures.next();
                materialize(&model, &ws).unwrap();
                let (recorded, _) = snap(&engine, &ws);

                let mut rng = ChaCha8Rng::seed_from_u64(seed);
                let edits = rng.random_range(1..=8);
                mutate(&ws, &mut rng, edits).unwrap();
                restore(&engine, &ws, recorded, RestoreOptions::default()).unwrap();

                prop_assert_eq!(read_tree(&ws).unwrap(), model);
                // The tree id covers what the model can't: file mtimes.
                let (again, _) = snap(&engine, &ws);
                prop_assert_eq!(again, recorded);
                make_writable(&ws);
                // Thousands of cases in slow mode would fill the temp folder.
                fs::remove_dir_all(&ws).unwrap();
                Ok(())
            },
        )
        .unwrap();
}

#[test]
fn restore_never_writes_outside_root() {
    let fixtures = Cases::new();
    let mut sentinel = TreeModel::new();
    sentinel.insert(
        "secret",
        NodeModel::File {
            bytes: b"do not touch".to_vec(),
            perm: 0o644,
        },
    );
    sentinel.insert(
        "inner",
        NodeModel::Dir {
            perm: 0o755,
            children: TreeModel::new(),
        },
    );

    let mut runner = TestRunner::new(cases(64, 1_000));
    runner
        .run(
            &(arb_tree(TreeGenConfig::default()), any::<u64>()),
            |(model, seed)| {
                // Random trees link to `../outside`, which is this folder.
                let (engine, case_dir) = fixtures.next();
                let outside = case_dir.join("outside");
                materialize(&sentinel, &outside).unwrap();
                let ws = case_dir.join("w");
                materialize(&model, &ws).unwrap();
                let (recorded, _) = snap(&engine, &ws);

                let mut rng = ChaCha8Rng::seed_from_u64(seed);
                let edits = rng.random_range(0..=6);
                mutate(&ws, &mut rng, edits).unwrap();
                let checkout = checkout(&ws);
                let plan = plan_restore(&engine, &checkout, recorded).unwrap();

                // Between plan and apply, swap folders the restore will use for
                // symlinks to the outside folder.
                let folders: Vec<Vec<u8>> = engine
                    .walk_tree(recorded)
                    .map(Result::unwrap)
                    .filter(|(_, entry)| matches!(entry, Entry::Dir { .. }))
                    .map(|(path, _)| path)
                    .collect();
                for _ in 0..rng.random_range(0..=2) {
                    if folders.is_empty() {
                        break;
                    }
                    let pick = &folders[rng.random_range(0..folders.len())];
                    let path = ws.join(std::str::from_utf8(pick).unwrap());
                    if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir()) {
                        make_writable(&path);
                        fs::remove_dir_all(&path).unwrap();
                        symlink(&outside, &path).unwrap();
                    }
                }
                let forced = RestoreOptions {
                    force: true,
                    ..RestoreOptions::default()
                };
                // It may fail; it must not escape.
                let _ = apply_restore(&engine, &checkout, &plan, &forced);

                prop_assert_eq!(read_tree(&outside).unwrap(), sentinel.clone());
                make_writable(&ws);
                fs::remove_dir_all(&case_dir).unwrap();
                Ok(())
            },
        )
        .unwrap();
}
