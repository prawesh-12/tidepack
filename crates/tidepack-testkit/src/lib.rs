#![forbid(unsafe_code)]

//! Test helpers shared by every Tidepack crate: a filesystem-independent tree
//! model, a random-tree proptest strategy, tree comparison and an isolated
//! environment for tests that touch a store.

pub mod mutate;
pub mod strategy;
pub mod testenv;
pub mod tree;

use std::collections::BTreeMap;
use std::fmt;

pub use mutate::mutate;
pub use strategy::{TreeGenConfig, arb_tree};
pub use testenv::{TestEnv, tidepack_binary};
pub use tree::{TreeDiff, diff_trees, materialize, read_tree};

/// A folder described independently of any filesystem.
///
/// Keys are single path components as raw bytes; `BTreeMap` gives byte order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TreeModel {
    pub entries: BTreeMap<Vec<u8>, NodeModel>,
}

impl TreeModel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, name: impl Into<Vec<u8>>, node: NodeModel) {
        self.entries.insert(name.into(), node);
    }

    pub fn get(&self, name: &[u8]) -> Option<&NodeModel> {
        self.entries.get(name)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum NodeModel {
    File { bytes: Vec<u8>, perm: u32 },
    Symlink { target: Vec<u8> },
    Dir { perm: u32, children: TreeModel },
}

impl fmt::Debug for NodeModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::File { bytes, perm } => f
                .debug_struct("File")
                .field("byte_len", &bytes.len())
                .field("perm", perm)
                .finish(),
            Self::Symlink { target } => f.debug_struct("Symlink").field("target", target).finish(),
            Self::Dir { perm, children } => f
                .debug_struct("Dir")
                .field("perm", perm)
                .field("children", children)
                .finish(),
        }
    }
}
