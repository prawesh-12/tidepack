use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use crate::{NodeModel, TreeModel};

/// Create `model` under `dir`, never following symlinks.
///
/// Folder permissions are applied after their children exist: a `0o555` folder
/// cannot receive files.
pub fn materialize(model: &TreeModel, dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    materialize_entries(model, dir)
}

fn materialize_entries(model: &TreeModel, dir: &Path) -> io::Result<()> {
    for (name, node) in &model.entries {
        let path = dir.join(OsStr::from_bytes(name));
        match node {
            NodeModel::File { bytes, perm } => {
                fs::write(&path, bytes).map_err(|error| at(&path, "write", error))?;
                fs::set_permissions(&path, fs::Permissions::from_mode(*perm))
                    .map_err(|error| at(&path, "chmod", error))?;
            }
            NodeModel::Symlink { target } => {
                symlink(OsStr::from_bytes(target), &path)
                    .map_err(|error| at(&path, "symlink", error))?;
            }
            NodeModel::Dir { perm, children } => {
                fs::create_dir(&path).map_err(|error| at(&path, "mkdir", error))?;
                materialize_entries(children, &path)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(*perm))
                    .map_err(|error| at(&path, "chmod", error))?;
            }
        }
    }
    Ok(())
}

fn at(path: &Path, action: &str, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{action} {}: {error}", path.display()),
    )
}

/// Read a folder into a [`TreeModel`] using `symlink_metadata`, so links are
/// reported as links and never followed.
///
/// Sockets and FIFOs are skipped.
pub fn read_tree(dir: &Path) -> io::Result<TreeModel> {
    let mut model = TreeModel::new();
    read_entries(dir, &mut model)?;
    Ok(model)
}

fn read_entries(dir: &Path, model: &mut TreeModel) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().into_vec();
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        let file_type = metadata.file_type();

        let node = if file_type.is_symlink() {
            NodeModel::Symlink {
                target: fs::read_link(&path)?.into_os_string().into_vec(),
            }
        } else if file_type.is_dir() {
            let mut children = TreeModel::new();
            read_entries(&path, &mut children)?;
            NodeModel::Dir {
                perm: metadata.permissions().mode() & 0o777,
                children,
            }
        } else if file_type.is_file() {
            NodeModel::File {
                bytes: fs::read(&path)?,
                perm: metadata.permissions().mode() & 0o777,
            }
        } else {
            // Sockets, FIFOs and device nodes are not part of a snapshot.
            continue;
        };

        model.insert(name, node);
    }
    Ok(())
}

/// One difference between two trees, with a path relative to their roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeDiff {
    Added(Vec<u8>),
    Removed(Vec<u8>),
    Changed { path: Vec<u8>, what: String },
}

impl TreeDiff {
    pub fn path(&self) -> &[u8] {
        match self {
            Self::Added(path) | Self::Removed(path) | Self::Changed { path, .. } => path,
        }
    }
}

impl std::fmt::Display for TreeDiff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Added(path) => write!(f, "added {}", display_path(path)),
            Self::Removed(path) => write!(f, "removed {}", display_path(path)),
            Self::Changed { path, what } => {
                write!(f, "changed {} ({what})", display_path(path))
            }
        }
    }
}

fn display_path(path: &[u8]) -> String {
    let mut out = String::new();
    for (index, component) in path.split(|byte| *byte == b'/').enumerate() {
        if index > 0 {
            out.push('/');
        }
        out.push_str(&String::from_utf8_lossy(component));
    }
    if out.is_empty() {
        out.push('.');
    }
    out
}

/// List every differing path, recursively. Files are compared by bytes and
/// permission bits; symlinks by target; directories by permission bits and
/// children.
pub fn diff_trees(left: &TreeModel, right: &TreeModel) -> Vec<TreeDiff> {
    let mut diffs = Vec::new();
    diff_entries(left, right, &[], &mut diffs);
    diffs
}

fn diff_entries(left: &TreeModel, right: &TreeModel, prefix: &[u8], diffs: &mut Vec<TreeDiff>) {
    for (name, left_node) in &left.entries {
        let path = joined(prefix, name);
        match right.entries.get(name) {
            None => diffs.push(TreeDiff::Removed(path)),
            Some(right_node) => diff_node(left_node, right_node, path, diffs),
        }
    }
    for name in right.entries.keys() {
        if !left.entries.contains_key(name) {
            diffs.push(TreeDiff::Added(joined(prefix, name)));
        }
    }
}

fn diff_node(left: &NodeModel, right: &NodeModel, path: Vec<u8>, diffs: &mut Vec<TreeDiff>) {
    match (left, right) {
        (
            NodeModel::File {
                bytes: left_bytes,
                perm: left_perm,
            },
            NodeModel::File {
                bytes: right_bytes,
                perm: right_perm,
            },
        ) => {
            if left_bytes != right_bytes {
                diffs.push(TreeDiff::Changed {
                    path: path.clone(),
                    what: "content".to_owned(),
                });
            }
            if left_perm != right_perm {
                diffs.push(TreeDiff::Changed {
                    path,
                    what: format!("mode {left_perm:04o} -> {right_perm:04o}"),
                });
            }
        }
        (NodeModel::Symlink { target: left }, NodeModel::Symlink { target: right }) => {
            if left != right {
                diffs.push(TreeDiff::Changed {
                    path,
                    what: "symlink target".to_owned(),
                });
            }
        }
        (
            NodeModel::Dir {
                perm: left_perm,
                children: left_children,
            },
            NodeModel::Dir {
                perm: right_perm,
                children: right_children,
            },
        ) => {
            if left_perm != right_perm {
                diffs.push(TreeDiff::Changed {
                    path: path.clone(),
                    what: format!("mode {left_perm:04o} -> {right_perm:04o}"),
                });
            }
            diff_entries(left_children, right_children, &path, diffs);
        }
        (left_node, right_node) => diffs.push(TreeDiff::Changed {
            path,
            what: format!("type {} -> {}", node_kind(left_node), node_kind(right_node)),
        }),
    }
}

fn node_kind(node: &NodeModel) -> &'static str {
    match node {
        NodeModel::File { .. } => "file",
        NodeModel::Symlink { .. } => "symlink",
        NodeModel::Dir { .. } => "dir",
    }
}

fn joined(prefix: &[u8], name: &[u8]) -> Vec<u8> {
    if prefix.is_empty() {
        return name.to_vec();
    }
    let mut path = Vec::with_capacity(prefix.len() + 1 + name.len());
    path.extend_from_slice(prefix);
    path.push(b'/');
    path.extend_from_slice(name);
    path
}

impl TreeModel {
    /// Convenience: the path of every file, relative to the model root.
    pub fn file_paths(&self) -> Vec<Vec<u8>> {
        let mut paths = Vec::new();
        collect_file_paths(self, &[], &mut paths);
        paths
    }
}

fn collect_file_paths(model: &TreeModel, prefix: &[u8], out: &mut Vec<Vec<u8>>) {
    for (name, node) in &model.entries {
        match node {
            NodeModel::File { .. } => out.push(joined(prefix, name)),
            NodeModel::Dir { children, .. } => {
                let child_prefix = joined(prefix, name);
                collect_file_paths(children, &child_prefix, out);
            }
            NodeModel::Symlink { .. } => {}
        }
    }
}
