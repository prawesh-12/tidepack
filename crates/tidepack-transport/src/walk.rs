//! Snapshot ancestry and the trees-first walk that finds what a remote
//! lacks, using only this machine's index of the remote (no round trips).

use std::collections::{HashMap, HashSet};

use tidepack_core::{Entry, ObjectId};
use tidepack_store::Store;

use crate::error::{Result, SyncError};

/// First-parent chains are followed at most this far.
pub const MAX_CHAIN: usize = 100_000;

/// Whether `ancestor` is `head` or on its first-parent chain, by this
/// store's snapshot rows. An unknown `ancestor` is not one.
pub fn is_ancestor(store: &Store, ancestor: ObjectId, head: ObjectId) -> Result<bool> {
    let mut current = Some(head);
    for _ in 0..MAX_CHAIN {
        let Some(id) = current else {
            return Ok(false);
        };
        if id == ancestor {
            return Ok(true);
        }
        current = store
            .db()
            .snapshot_row(&id)?
            .and_then(|row| row.first_parent);
    }
    Err(SyncError::ChainTooLong(MAX_CHAIN))
}

/// The snapshots from `head` back to (not including) the first one that
/// `stop` accepts, oldest first.
pub fn chain_until(
    store: &Store,
    head: ObjectId,
    mut stop: impl FnMut(ObjectId) -> Result<bool>,
) -> Result<Vec<ObjectId>> {
    let mut chain = Vec::new();
    let mut current = Some(head);
    while let Some(id) = current {
        if stop(id)? {
            break;
        }
        if chain.len() >= MAX_CHAIN {
            return Err(SyncError::ChainTooLong(MAX_CHAIN));
        }
        let Some(row) = store.db().snapshot_row(&id)? else {
            break;
        };
        chain.push(id);
        current = row.first_parent;
    }
    chain.reverse();
    Ok(chain)
}

/// What a remote lacks under some trees.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Missing {
    /// Missing trees, every tree after all of its missing children.
    pub trees: Vec<ObjectId>,
    /// Missing chunks, in the order the walk met them.
    pub chunks: Vec<ObjectId>,
    /// Trees decoded by the walk: only missing ones are.
    pub trees_visited: usize,
}

/// Walk down from `roots`, level by level. A tree the remote has (by
/// `remote_name`'s index) is not descended into: by the closure rule,
/// everything under it is there too.
pub fn missing_on_remote(store: &Store, remote_name: &str, roots: &[ObjectId]) -> Result<Missing> {
    let mut children: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut chunks = Vec::new();
    let mut seen_chunks: HashSet<ObjectId> = HashSet::new();
    let mut missing_roots = Vec::new();

    let mut frontier: Vec<ObjectId> = roots
        .iter()
        .copied()
        .filter(|id| seen.insert(*id))
        .collect();
    let mut first_level = true;
    while !frontier.is_empty() {
        let present = store.remote_lookup_many(remote_name, &frontier)?;
        let mut next = Vec::new();
        for (id, location) in frontier.iter().zip(present) {
            if location.is_some() {
                continue;
            }
            if first_level {
                missing_roots.push(*id);
            }
            let tree = store.get_tree(id)?;
            let mut dirs = Vec::new();
            for entry in tree.entries() {
                match entry {
                    Entry::Dir { tree, .. } => {
                        dirs.push(*tree);
                        if seen.insert(*tree) {
                            next.push(*tree);
                        }
                    }
                    Entry::File { chunks: ids, .. } => {
                        chunks.extend(ids.iter().copied().filter(|id| seen_chunks.insert(*id)));
                    }
                    Entry::Symlink { .. } => {}
                }
            }
            children.insert(*id, dirs);
        }
        frontier = next;
        first_level = false;
    }

    let present = store.remote_lookup_many(remote_name, &chunks)?;
    let chunks = chunks
        .into_iter()
        .zip(present)
        .filter_map(|(id, location)| location.is_none().then_some(id))
        .collect();
    let trees_visited = children.len();
    Ok(Missing {
        trees: children_first(&missing_roots, &children),
        chunks,
        trees_visited,
    })
}

/// Like [`missing_on_remote`], but descends into every tree regardless
/// of mirror presence and checks objects one by one. The closure rule
/// (a present tree implies present children) is exactly what a gc
/// deletion breaks: the tree pack can survive while a data pack under
/// it is gone, so the pruned walk sees nothing missing. The deep walk
/// is the verify-before-commit check for that case. It decodes every
/// local tree, so callers use it only after a pack actually vanished.
pub fn missing_deep(store: &Store, remote_name: &str, roots: &[ObjectId]) -> Result<Missing> {
    missing_from_live_base(
        store,
        remote_name,
        &roots.iter().map(|id| (*id, None)).collect::<Vec<_>>(),
        &store.remote_packs(remote_name)?.into_keys().collect(),
    )
}

/// Only a tree reachable from the current remote head proves its closure.
/// An unreferenced tree pack can outlive a child pack after collection.
pub(crate) fn missing_from_live_base(
    store: &Store,
    remote_name: &str,
    roots: &[(ObjectId, Option<ObjectId>)],
    eligible: &HashSet<tidepack_store::PackId>,
) -> Result<Missing> {
    let mut children = HashMap::new();
    let mut chunks = Vec::new();
    let mut seen_chunks = HashSet::new();
    let mut stack = roots.to_vec();
    while let Some((id, base)) = stack.pop() {
        if Some(id) == base || children.contains_key(&id) {
            continue;
        }
        let tree = store.get_tree(&id)?;
        let base = base.map(|id| store.get_tree(&id)).transpose()?;
        let mut dirs = Vec::new();
        for entry in tree.entries() {
            match entry {
                Entry::Dir { name, tree, .. } => {
                    let prior = base.as_ref().and_then(|base| {
                        let at = base
                            .entries()
                            .binary_search_by(|e| e.name().cmp(name))
                            .ok()?;
                        match base.entries()[at] {
                            Entry::Dir { tree, .. } => Some(tree),
                            _ => None,
                        }
                    });
                    dirs.push(*tree);
                    stack.push((*tree, prior));
                }
                Entry::File { chunks: ids, .. } => {
                    chunks.extend(ids.iter().copied().filter(|id| seen_chunks.insert(*id)))
                }
                Entry::Symlink { .. } => {}
            }
        }
        children.insert(id, dirs);
    }
    let all_trees: Vec<_> = children.keys().copied().collect();
    let present_trees = store.remote_lookup_many(remote_name, &all_trees)?;
    let missing_trees: HashSet<ObjectId> = all_trees
        .iter()
        .zip(present_trees)
        .filter_map(|(id, location)| {
            location
                .is_none_or(|loc| !eligible.contains(&loc.pack_id))
                .then_some(*id)
        })
        .collect();
    let present_chunks = store.remote_lookup_many(remote_name, &chunks)?;
    let chunks = chunks
        .into_iter()
        .zip(present_chunks)
        .filter_map(|(id, location)| {
            location
                .is_none_or(|loc| !eligible.contains(&loc.pack_id))
                .then_some(id)
        })
        .collect();
    let roots: Vec<_> = roots.iter().map(|(id, _)| *id).collect();
    let mut trees = children_first(&roots, &children);
    trees.retain(|id| missing_trees.contains(id));
    Ok(Missing {
        trees,
        chunks,
        trees_visited: children.len(),
    })
}

/// Post-order over the missing trees: each tree after its missing
/// children. Trees not in `children` are present and left out.
fn children_first(
    roots: &[ObjectId],
    children: &HashMap<ObjectId, Vec<ObjectId>>,
) -> Vec<ObjectId> {
    let mut order = Vec::with_capacity(children.len());
    let mut done: HashSet<ObjectId> = HashSet::new();
    let mut stack: Vec<(ObjectId, bool)> = roots.iter().rev().map(|id| (*id, false)).collect();
    while let Some((id, expanded)) = stack.pop() {
        if done.contains(&id) {
            continue;
        }
        if expanded {
            done.insert(id);
            order.push(id);
            continue;
        }
        let Some(kids) = children.get(&id) else {
            continue;
        };
        stack.push((id, true));
        stack.extend(
            kids.iter()
                .rev()
                .filter(|kid| children.contains_key(kid) && !done.contains(kid))
                .map(|kid| (*kid, false)),
        );
    }
    order
}
