use std::sync::OnceLock;

use unicode_normalization::UnicodeNormalization;

use proptest::collection::btree_map;
use proptest::prelude::*;

use crate::{NodeModel, TreeModel};

/// Knobs for [`arb_tree`]. The defaults match a real repository: mostly small
/// files, a few executable scripts, some empty folders and links.
#[derive(Debug, Clone, Copy)]
pub struct TreeGenConfig {
    pub max_depth: u32,
    pub max_entries: usize,
    /// Generate names that differ only by case, and NFC/NFD spellings of the
    /// same text. Only safe on a case-sensitive, normalisation-preserving
    /// filesystem; the default probes the temporary directory once.
    pub case_sensitive: bool,
}

impl Default for TreeGenConfig {
    fn default() -> Self {
        Self {
            max_depth: 6,
            max_entries: 12,
            case_sensitive: fs_is_case_sensitive(),
        }
    }
}

/// A strategy producing random, valid folder trees.
pub fn arb_tree(cfg: TreeGenConfig) -> impl Strategy<Value = TreeModel> {
    let sensitive = cfg.case_sensitive;
    tree_strategy(cfg, cfg.max_depth)
        .prop_map(move |mut tree| {
            if sensitive {
                add_edge_case_names(&mut tree);
            } else {
                dedupe_case_insensitive(&mut tree);
            }
            tree
        })
        // macOS limits an absolute path to 1024 bytes, including the NUL.
        // Reserve 255 bytes for the temporary root; count each separator below.
        .prop_filter("fits under a temporary workspace", |tree| {
            paths_fit(tree, 768)
        })
        .boxed()
}

fn paths_fit(tree: &TreeModel, remaining: usize) -> bool {
    tree.entries.iter().all(|(name, node)| {
        let Some(left) = remaining.checked_sub(1 + name.len()) else {
            return false;
        };
        match node {
            NodeModel::Dir { children, .. } => paths_fit(children, left),
            _ => true,
        }
    })
}

/// Drop sibling entries whose names collide under case folding or
/// Unicode normalization (recursively), and spell the survivors'
/// names in the decomposed (NFD) form such filesystems store and
/// return. Random name pools can otherwise pair e.g. a `readme`
/// directory with a `Readme` file, or an `é` directory (decomposed)
/// with an `é` file (composed), which cannot both exist on a
/// case-insensitive, normalization-insensitive filesystem (APFS
/// default) — and a composed name written there reads back
/// decomposed, so the model would not round-trip.
fn dedupe_case_insensitive(tree: &mut TreeModel) {
    let mut seen = std::collections::HashSet::new();
    let old_entries = std::mem::take(&mut tree.entries);
    for (name, mut node) in old_entries {
        let stored: String = String::from_utf8_lossy(&name).nfd().collect();
        let folded: String = stored
            .chars()
            .flat_map(|c| c.to_lowercase())
            .collect::<String>()
            .nfc()
            .collect();
        if !seen.insert(folded.into_bytes()) {
            continue;
        }
        if let NodeModel::Dir { children, .. } = &mut node {
            dedupe_case_insensitive(children);
        }
        tree.entries.insert(stored.into_bytes(), node);
    }
}

fn add_edge_case_names(tree: &mut TreeModel) {
    for name in [b"Readme".as_slice(), b"README".as_slice()] {
        tree.entries
            .entry(name.to_vec())
            .or_insert_with(|| NodeModel::File {
                bytes: b"case pair\n".to_vec(),
                perm: 0o644,
            });
    }
    for name in ["\u{e9}", "e\u{301}"] {
        tree.entries
            .entry(name.as_bytes().to_vec())
            .or_insert_with(|| NodeModel::File {
                bytes: b"unicode\n".to_vec(),
                perm: 0o644,
            });
    }
}

fn tree_strategy(cfg: TreeGenConfig, depth: u32) -> BoxedStrategy<TreeModel> {
    btree_map(
        name_strategy(),
        node_strategy(cfg, depth),
        0..=cfg.max_entries,
    )
    .prop_map(|entries| TreeModel { entries })
    .boxed()
}

fn node_strategy(cfg: TreeGenConfig, depth: u32) -> BoxedStrategy<NodeModel> {
    let file = file_strategy();
    let link = symlink_target_strategy().prop_map(|target| NodeModel::Symlink { target });

    if depth == 0 {
        prop_oneof![8 => file, 1 => link].boxed()
    } else {
        let dir = tree_strategy(cfg, depth - 1).prop_map(|children| NodeModel::Dir {
            perm: 0o755,
            children,
        });
        prop_oneof![8 => file, 1 => link, 1 => dir].boxed()
    }
}

fn file_strategy() -> impl Strategy<Value = NodeModel> {
    (
        prop_oneof![
            70 => 0usize..=4 * 1024,
            25 => 4 * 1024usize..=256 * 1024,
            5 => 1024 * 1024usize..=3 * 1024 * 1024,
        ],
        0u8..3,
        any::<u64>(),
        prop_oneof![8 => Just(0o644u32), 2 => Just(0o755u32)],
    )
        .prop_map(|(size, mode, seed, perm)| NodeModel::File {
            bytes: content_for(mode, size, seed),
            perm,
        })
}

/// Content is generated from a seed rather than a giant random vector, so
/// proptest can shrink the shape without paying for megabytes of random bytes.
fn content_for(mode: u8, size: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 24) as u8
    };

    match mode {
        0 => {
            let mut bytes = vec![0u8; size];
            for byte in &mut bytes {
                *byte = next();
            }
            bytes
        }
        1 => {
            let block: Vec<u8> = (0..64).map(|_| next()).collect();
            let mut bytes = Vec::with_capacity(size);
            while bytes.len() < size {
                let take = (size - bytes.len()).min(block.len());
                bytes.extend_from_slice(&block[..take]);
                // Vary the repeated block a little so dedupe has near misses.
                if !bytes.is_empty() {
                    let last = bytes.len() - 1;
                    bytes[last] ^= (state >> 8) as u8;
                }
            }
            bytes
        }
        _ => {
            const LINES: [&[u8]; 5] = [
                b"fn main() {\n",
                b"    let value = 42;\n",
                b"    println!(\"{value}\");\n",
                b"}\n",
                b"# shared line\n",
            ];
            let mut bytes = Vec::with_capacity(size);
            while bytes.len() < size {
                let line = LINES[(state >> 16) as usize % LINES.len()];
                let take = (size - bytes.len()).min(line.len());
                bytes.extend_from_slice(&line[..take]);
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            }
            bytes
        }
    }
}

fn name_strategy() -> BoxedStrategy<Vec<u8>> {
    let random = proptest::collection::vec(
        proptest::sample::select("abcXYZ0123._ -".chars().collect::<Vec<_>>()),
        1..=64,
    )
    .prop_map(|chars| chars.into_iter().collect::<String>().into_bytes())
    .prop_filter("a path component", |name| {
        name.as_slice() != b"." && name.as_slice() != b".."
    });

    prop_oneof![
        Just(b"file".to_vec()),
        Just(b"README".to_vec()),
        Just(b"Readme".to_vec()),
        Just(b"space name".to_vec()),
        Just(b"-leading".to_vec()),
        Just(b".hidden".to_vec()),
        Just("\u{e9}".as_bytes().to_vec()),
        Just("e\u{301}".as_bytes().to_vec()),
        Just("\u{1f680}".as_bytes().to_vec()),
        Just(vec![b'x'; 255]),
        random,
    ]
    .boxed()
}

fn symlink_target_strategy() -> BoxedStrategy<Vec<u8>> {
    prop_oneof![
        Just(b"target".to_vec()),
        Just(b"../outside".to_vec()),
        Just(b"../../etc/passwd".to_vec()),
        Just(b"/".to_vec()),
        Just(b"missing".to_vec()),
        name_strategy().prop_map(|name| [b"relative/".as_slice(), name.as_slice()].concat()),
    ]
    .boxed()
}

fn fs_is_case_sensitive() -> bool {
    static CASE_SENSITIVE: OnceLock<bool> = OnceLock::new();
    *CASE_SENSITIVE.get_or_init(probe_case_sensitive)
}

#[expect(
    clippy::expect_used,
    reason = "the test harness must fail loudly if it cannot probe its temporary directory"
)]
fn probe_case_sensitive() -> bool {
    let dir = tempfile::tempdir().expect("temporary directory for case probe");
    std::fs::write(dir.path().join("a"), b"a").expect("write case probe");
    // If "A" resolves to the same file, the filesystem folds case.
    !dir.path().join("A").exists()
}
