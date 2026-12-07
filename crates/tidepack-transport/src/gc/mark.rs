//! Read-only retention planning. Footers locate remote metadata without
//! importing a snapshot, recording rollback history or moving a local ref.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use tidepack_core::{Decode, Entry, ObjectId, ObjectKind, Snapshot, Tree};
use tidepack_store::gc::{RetentionPolicy, retention_keep};
use tidepack_store::{PackEntry, PackId, SnapshotRow, Store, StoreError, open_verified};

use crate::error::{Result, SyncError};
use crate::remote::Remote;
use crate::walk::MAX_CHAIN;

struct Inventory<'a> {
    store: &'a Store,
    remote: &'a dyn Remote,
    entries: HashMap<(ObjectId, ObjectKind), (PackId, &'a PackEntry)>,
    trees: HashMap<ObjectId, Arc<Tree>>,
}

impl Inventory<'_> {
    fn locate(&self, id: ObjectId, kind: ObjectKind) -> Result<(PackId, &PackEntry)> {
        self.entries
            .get(&(id, kind))
            .copied()
            .ok_or(SyncError::RemoteIncomplete { id })
    }

    async fn metadata(&self, id: ObjectId, kind: ObjectKind) -> Result<Vec<u8>> {
        let (pack, entry) = self.locate(id, kind)?;
        let replies = self
            .remote
            .get_ranges(pack, &[(entry.offset, entry.stored_len)])
            .await?;
        let [stored] = replies.as_slice() else {
            return Err(SyncError::corrupt(
                "metadata read returned the wrong range count",
            ));
        };
        if stored.len() != entry.stored_len as usize {
            return Err(SyncError::corrupt(
                "metadata read returned the wrong range length",
            ));
        }
        open_verified(self.store.crypto(), id, kind, stored)
            .map_err(|reason| SyncError::corrupt(format!("object {id}: {reason}")))
    }

    async fn tree(&mut self, id: ObjectId) -> Result<Arc<Tree>> {
        if let Some(tree) = self.trees.get(&id) {
            return Ok(tree.clone());
        }
        match self.store.get_tree(&id) {
            Ok(tree) => Ok(tree),
            Err(StoreError::NotFound(_)) => {
                let bytes = self.metadata(id, ObjectKind::Tree).await?;
                let tree = Arc::new(
                    Tree::decode(&bytes)
                        .map_err(|e| SyncError::corrupt(format!("tree {id}: {e}")))?,
                );
                self.trees.insert(id, tree.clone());
                Ok(tree)
            }
            Err(e) => Err(e.into()),
        }
    }

    // A mixed pack can still hold an ancestor whose descendants were pruned
    // by earlier GC. Stage its marks until its entire closure is accounted for.
    async fn mark_snapshot(
        &mut self,
        snapshot: &Snapshot,
        complete: &mut HashSet<(ObjectId, ObjectKind)>,
        require_physical: bool,
    ) -> Result<()> {
        let mut found = HashSet::new();
        let mut stack = vec![snapshot.root];
        stack.extend(snapshot.sessions);
        while let Some(id) = stack.pop() {
            if complete.contains(&(id, ObjectKind::Tree)) || !found.insert((id, ObjectKind::Tree)) {
                continue;
            }
            if require_physical {
                self.locate(id, ObjectKind::Tree)?;
            }
            let tree = self.tree(id).await?;
            for entry in tree.entries() {
                match entry {
                    Entry::Dir { tree, .. } => stack.push(*tree),
                    Entry::File { chunks, .. } => {
                        for &chunk in chunks {
                            if require_physical {
                                self.locate(chunk, ObjectKind::Chunk)?;
                            }
                            found.insert((chunk, ObjectKind::Chunk));
                        }
                    }
                    Entry::Symlink { .. } => {}
                }
            }
        }
        complete.extend(found);
        Ok(())
    }
}

pub(super) async fn candidates(
    store: &Store,
    remote: &dyn Remote,
    heads: &HashSet<ObjectId>,
    entries: &HashMap<PackId, Vec<PackEntry>>,
    policy: &RetentionPolicy,
) -> Result<Vec<PackId>> {
    let locations = entries
        .iter()
        .flat_map(|(&pack, rows)| {
            rows.iter()
                .map(move |entry| ((entry.id, entry.kind), (pack, entry)))
        })
        .collect();
    let mut inventory = Inventory {
        store,
        remote,
        entries: locations,
        trees: HashMap::new(),
    };
    let mut rows: HashMap<_, _> = store
        .db()
        .snapshot_rows_all()?
        .into_iter()
        .filter(|row| {
            inventory
                .entries
                .contains_key(&(row.id, ObjectKind::Snapshot))
        })
        .map(|row| (row.id, row))
        .collect();
    let mut remote_snapshots = HashMap::new();
    let mut complete = HashSet::new();
    for &head in heads {
        inventory.locate(head, ObjectKind::Snapshot)?;
        let mut next = Some(head);
        let mut length = 0;
        while let Some(id) = next {
            if rows.contains_key(&id)
                || !inventory.entries.contains_key(&(id, ObjectKind::Snapshot))
            {
                break;
            }
            if length >= MAX_CHAIN {
                return Err(SyncError::ChainTooLong(MAX_CHAIN));
            }
            length += 1;
            let bytes = inventory.metadata(id, ObjectKind::Snapshot).await?;
            let snapshot = Snapshot::decode(&bytes)
                .map_err(|e| SyncError::corrupt(format!("snapshot {id}: {e}")))?;
            match inventory
                .mark_snapshot(&snapshot, &mut complete, true)
                .await
            {
                Err(SyncError::RemoteIncomplete { .. }) if id != head => break,
                result => result?,
            }
            next = snapshot.parents.first().copied();
            rows.insert(
                id,
                SnapshotRow {
                    id,
                    root: snapshot.root,
                    first_parent: next,
                    log_parent: next,
                    created_at_ms: snapshot.created_at_ms,
                    machine_name: snapshot.machine_name.clone(),
                    message: snapshot.message.clone(),
                    method: snapshot.method,
                },
            );
            remote_snapshots.insert(id, snapshot);
        }
    }
    let remote_kept = store.db().remote_ref_snapshots()?.into_iter().collect();
    let rows: Vec<_> = rows.into_values().collect();
    let keep = retention_keep(
        &rows,
        heads,
        &remote_kept,
        policy,
        tidepack_store::store::now_ms(),
    );
    let known: HashSet<_> = rows.iter().map(|row| row.id).collect();
    let mut live = HashSet::new();
    for id in keep {
        let snapshot = match remote_snapshots.remove(&id) {
            Some(snapshot) => snapshot,
            None => store.get_snapshot(&id)?,
        };
        inventory.mark_snapshot(&snapshot, &mut live, false).await?;
        live.insert((id, ObjectKind::Snapshot));
    }
    let mut dead: Vec<_> = entries
        .iter()
        .filter(|(_, pack)| {
            pack.iter().all(|e| {
                !live.contains(&(e.id, e.kind))
                    && (e.kind != ObjectKind::Snapshot || known.contains(&e.id))
            })
        })
        .map(|(&pack, _)| pack)
        .collect();
    dead.sort_unstable();
    Ok(dead)
}
