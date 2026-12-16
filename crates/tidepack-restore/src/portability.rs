//! Whether a checkout's Git metadata travels inside the checkout itself.
//!
//! Classification reads the root `.git` entry only: `symlink_metadata` on
//! the live folder, or the recorded entry in a snapshot tree. A gitfile's
//! contents are never read and a symlink is never followed, so nothing in
//! an untrusted inbound tree is executed or chased outside the checkout.

use std::path::Path;

use tidepack_core::{Entry, ObjectId, Tree};
use tidepack_store::Store;

use crate::Result;

/// What the workspace root's `.git` entry makes of a checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitLayout {
    /// No `.git` entry at the root: plain files.
    NoGit,
    /// `.git` is a directory with no `commondir` inside: self-contained.
    Standalone,
    /// `.git` is a regular file (linked worktree, submodule, separate git dir).
    GitFile,
    /// `.git` is a directory that names a shared `commondir`.
    SharedCommonDir,
    /// `.git` is a symlink or another kind of entry.
    Unsupported,
}

impl GitLayout {
    /// Whether a copy of this checkout works with the original machine gone.
    pub fn is_portable(self) -> bool {
        matches!(self, Self::NoGit | Self::Standalone)
    }

    /// Stable reason code for JSON and logs, or `None` when portable.
    pub fn reason(self) -> Option<&'static str> {
        match self {
            Self::NoGit | Self::Standalone => None,
            Self::GitFile => Some("git_file"),
            Self::SharedCommonDir => Some("shared_common_dir"),
            Self::Unsupported => Some("git_unsupported"),
        }
    }
}

/// The live checkout at `root`. Never follows `.git` if it is a symlink.
pub fn live_layout(root: &Path) -> std::io::Result<GitLayout> {
    // A missing root is an error, not a plain folder.
    std::fs::symlink_metadata(root)?;
    let git = root.join(".git");
    let meta = match std::fs::symlink_metadata(&git) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(GitLayout::NoGit),
        Err(error) => return Err(error),
    };
    let kind = meta.file_type();
    if kind.is_symlink() {
        return Ok(GitLayout::Unsupported);
    }
    if meta.is_dir() {
        return match std::fs::symlink_metadata(git.join("commondir")) {
            Ok(_) => Ok(GitLayout::SharedCommonDir),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(GitLayout::Standalone),
            Err(error) => Err(error),
        };
    }
    if meta.is_file() {
        return Ok(GitLayout::GitFile);
    }
    Ok(GitLayout::Unsupported)
}

/// The checkout a snapshot would restore. Reads trees through the store,
/// so a damaged object is a `RestoreError::Store`, never `NoGit`.
pub fn snapshot_layout(store: &Store, root: ObjectId) -> Result<GitLayout> {
    let root_tree = store.get_tree(&root)?;
    let git_tree = match root_tree
        .entries()
        .iter()
        .find(|entry| entry.name() == b".git")
    {
        Some(Entry::Dir { tree, .. }) => Some(store.get_tree(tree)?),
        _ => None,
    };
    Ok(layout_from_trees(&root_tree, git_tree.as_deref()))
}

/// Classify from the root tree and, for a `.git` directory, its tree.
fn layout_from_trees(root: &Tree, git_tree: Option<&Tree>) -> GitLayout {
    match root.entries().iter().find(|entry| entry.name() == b".git") {
        None => GitLayout::NoGit,
        Some(Entry::File { .. }) => GitLayout::GitFile,
        Some(Entry::Symlink { .. }) => GitLayout::Unsupported,
        Some(Entry::Dir { .. }) => {
            let shared = git_tree.is_some_and(|tree| {
                tree.entries()
                    .iter()
                    .any(|entry| entry.name() == b"commondir")
            });
            if shared {
                GitLayout::SharedCommonDir
            } else {
                GitLayout::Standalone
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tidepack_core::{Entry, ObjectId, TreeBuilder};

    use super::*;

    fn file(name: &[u8]) -> Entry {
        Entry::File {
            name: name.to_vec(),
            perm: 0o644,
            mtime_sec: 0,
            mtime_nsec: 0,
            size: 0,
            chunks: Vec::new(),
        }
    }

    fn dir(name: &[u8], tree: ObjectId) -> Entry {
        Entry::Dir {
            name: name.to_vec(),
            perm: 0o755,
            tree,
        }
    }

    fn tree(entries: Vec<Entry>) -> tidepack_core::Tree {
        let mut builder = TreeBuilder::new();
        for entry in entries {
            builder.add(entry).unwrap();
        }
        builder.build().unwrap()
    }

    #[test]
    fn layout_table() {
        let git_id = ObjectId::from_bytes([7; 32]);
        let empty_git = tree(Vec::new());
        let shared_git = tree(vec![file(b"commondir")]);
        let rows: Vec<(Tree, Option<Tree>, GitLayout, Option<&'static str>)> = vec![
            (tree(Vec::new()), None, GitLayout::NoGit, None),
            (
                tree(vec![dir(b".git", git_id)]),
                Some(empty_git),
                GitLayout::Standalone,
                None,
            ),
            (
                tree(vec![dir(b".git", git_id)]),
                Some(shared_git),
                GitLayout::SharedCommonDir,
                Some("shared_common_dir"),
            ),
            (
                tree(vec![file(b".git")]),
                None,
                GitLayout::GitFile,
                Some("git_file"),
            ),
            (
                tree(vec![Entry::Symlink {
                    name: b".git".to_vec(),
                    target: b"elsewhere".to_vec(),
                }]),
                None,
                GitLayout::Unsupported,
                Some("git_unsupported"),
            ),
        ];
        for (root, git_tree, expected, reason) in rows {
            let layout = layout_from_trees(&root, git_tree.as_ref());
            assert_eq!(layout, expected);
            assert_eq!(layout.reason(), reason, "{layout:?}");
            assert_eq!(
                layout.is_portable(),
                reason.is_none(),
                "{layout:?} portable flag"
            );
        }
    }
}
