//! Building trees bottom-up from scan entries, and reading them back.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use tidepack_core::{Encode, Entry, ObjectId, ObjectKind, Tree, TreeBuilder};
use tidepack_scan::{EntryKind, ScanEntry};
use tidepack_store::WriteTxn;

use crate::{Engine, EngineError, Result};

/// Counts from one tree build.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct TreeCounts {
    pub trees: u64,
    pub new_trees: u64,
}

/// Split `a/b/c` into (`a/b`, `c`); a top-level name has parent `""`.
fn split_parent(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|byte| *byte == b'/') {
        Some(slash) => (&path[..slash], &path[slash + 1..]),
        None => (b"", path),
    }
}

fn bad(path: &[u8], reason: impl ToString) -> EngineError {
    EngineError::BadEntry {
        path: String::from_utf8_lossy(path).into_owned(),
        reason: reason.to_string(),
    }
}

/// Build and put every folder's tree, deepest first, so a tree is put only
/// after everything it points at. Returns the root tree id.
///
/// `chunks` maps each file path to its chunk list; files without one are
/// left out. `root_perm` is the workspace folder's own mode.
pub(crate) fn build_trees(
    entries: &[ScanEntry],
    chunks: &HashMap<Vec<u8>, Vec<ObjectId>>,
    root_perm: u32,
    txn: &WriteTxn,
    exists: &dyn Fn(&ObjectId) -> bool,
) -> Result<(ObjectId, TreeCounts)> {
    // Folder path -> its children, and every folder with its mode.
    let mut children: BTreeMap<&[u8], Vec<&ScanEntry>> = BTreeMap::new();
    let mut folders: Vec<(&[u8], u32)> = vec![(b"", root_perm)];
    for entry in entries {
        let (parent, _) = split_parent(&entry.path);
        children.entry(parent).or_default().push(entry);
        if entry.kind == EntryKind::Dir {
            folders.push((&entry.path, entry.stat.perm));
        }
    }
    // Deepest first; the root (depth 0, empty path) comes last.
    folders.sort_by_key(|(path, _)| {
        std::cmp::Reverse(if path.is_empty() {
            0
        } else {
            1 + path.iter().filter(|byte| **byte == b'/').count()
        })
    });

    let mut built: HashMap<&[u8], ObjectId> = HashMap::with_capacity(folders.len());
    let mut counts = TreeCounts::default();
    for (folder, _) in &folders {
        let mut builder = TreeBuilder::new();
        for child in children.get(folder).into_iter().flatten() {
            let (_, name) = split_parent(&child.path);
            let entry = match child.kind {
                EntryKind::File => {
                    let Some(list) = chunks.get(&child.path) else {
                        continue;
                    };
                    Entry::File {
                        name: name.to_vec(),
                        perm: child.stat.perm,
                        mtime_sec: child.stat.mtime_ns.div_euclid(1_000_000_000),
                        mtime_nsec: child.stat.mtime_ns.rem_euclid(1_000_000_000) as u32,
                        size: child.stat.size,
                        chunks: list.clone(),
                    }
                }
                EntryKind::Symlink => Entry::Symlink {
                    name: name.to_vec(),
                    target: child.symlink_target.clone().unwrap_or_default(),
                },
                EntryKind::Dir => {
                    let tree = *built
                        .get(child.path.as_slice())
                        .ok_or_else(|| bad(&child.path, "folder built out of order"))?;
                    Entry::Dir {
                        name: name.to_vec(),
                        perm: child.stat.perm,
                        tree,
                    }
                }
            };
            builder
                .add(entry)
                .map_err(|error| bad(&child.path, error))?;
        }
        let tree = builder.build().map_err(|error| bad(folder, error))?;
        let bytes = tree.encode();
        let id = txn.id_of(&bytes);
        counts.trees += 1;
        if !exists(&id) {
            counts.new_trees += 1;
        }
        txn.put_with_id(id, ObjectKind::Tree, &bytes)?;
        built.insert(folder, id);
    }
    let root = *built
        .get(b"".as_slice())
        .ok_or_else(|| bad(b"", "no root folder"))?;
    Ok((root, counts))
}

/// Depth-first, byte-ordered walk of a stored tree: each folder is yielded
/// before its contents.
pub struct TreeWalk<'e> {
    engine: &'e Engine,
    stack: Vec<(Vec<u8>, Arc<Tree>, usize)>,
    failed: Option<EngineError>,
}

impl Iterator for TreeWalk<'_> {
    type Item = Result<(Vec<u8>, Entry)>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(error) = self.failed.take() {
            return Some(Err(error));
        }
        loop {
            let (prefix, tree, index) = self.stack.last_mut()?;
            let Some(entry) = tree.entries().get(*index).cloned() else {
                self.stack.pop();
                continue;
            };
            *index += 1;
            let path = join(prefix, entry.name());
            if let Entry::Dir { tree, .. } = &entry {
                match self.engine.store.get_tree(tree) {
                    Ok(child) => self.stack.push((path.clone(), child, 0)),
                    Err(error) => {
                        self.stack.clear();
                        return Some(Err(error.into()));
                    }
                }
            }
            return Some(Ok((path, entry)));
        }
    }
}

fn join(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        name.to_vec()
    } else {
        [prefix, b"/", name].concat()
    }
}

impl Engine {
    /// Every entry under `root`, depth-first in byte order, with its path.
    pub fn walk_tree(&self, root: ObjectId) -> TreeWalk<'_> {
        match self.store.get_tree(&root) {
            Ok(tree) => TreeWalk {
                engine: self,
                stack: vec![(Vec::new(), tree, 0)],
                failed: None,
            },
            Err(error) => TreeWalk {
                engine: self,
                stack: Vec::new(),
                failed: Some(error.into()),
            },
        }
    }

    /// The entry at `path` (`/`-separated) under `root`, if any.
    pub fn tree_at(&self, root: ObjectId, path: &[u8]) -> Result<Option<Entry>> {
        let mut tree = self.store.get_tree(&root)?;
        let mut parts = path.split(|byte| *byte == b'/').peekable();
        while let Some(name) = parts.next() {
            let Ok(index) = tree
                .entries()
                .binary_search_by(|entry| entry.name().cmp(name))
            else {
                return Ok(None);
            };
            let entry = tree.entries()[index].clone();
            if parts.peek().is_none() {
                return Ok(Some(entry));
            }
            match entry {
                Entry::Dir { tree: child, .. } => tree = self.store.get_tree(&child)?,
                _ => return Ok(None),
            }
        }
        Ok(None)
    }
}
