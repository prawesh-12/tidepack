//! `verify`: check that the index and the packs agree, that every ref
//! opens, and that everything reachable is present (and, with `read_data`,
//! that every byte is intact).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use tidepack_core::{Entry, ObjectId};

use crate::db::blob_id;
use crate::error::{Result, StoreError};
use crate::pack::{PackReader, verify_pack_file};
use crate::refs::open_ref_record;
use crate::store::Store;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VerifyOptions {
    /// Also re-hash every pack and open every object.
    pub read_data: bool,
}

/// One thing `verify` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Problem {
    CorruptPack {
        pack: String,
        reason: String,
    },
    CorruptObject {
        pack: Option<String>,
        id: ObjectId,
        reason: String,
    },
    /// Referenced but not in the index; `needed_by` names a snapshot.
    MissingObject {
        id: ObjectId,
        needed_by: Option<ObjectId>,
    },
    IndexMismatch {
        pack: String,
        detail: String,
    },
    TamperedRef {
        hidden: String,
        reason: String,
    },
    /// Informational: a sealed pack the index doesn't list (left by a
    /// crash before COMMIT). `gc` removes it.
    OrphanPack {
        pack: String,
    },
    /// Informational: a file left in `tmp/`.
    StaleTmp {
        path: PathBuf,
    },
}

impl Problem {
    /// Expected after a crash; not a failure.
    pub fn is_informational(&self) -> bool {
        matches!(self, Self::OrphanPack { .. } | Self::StaleTmp { .. })
    }

    /// The `--json` type name.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::CorruptPack { .. } => "corrupt_pack",
            Self::CorruptObject { .. } => "corrupt_object",
            Self::MissingObject { .. } => "missing_object",
            Self::IndexMismatch { .. } => "index_mismatch",
            Self::TamperedRef { .. } => "tampered_ref",
            Self::OrphanPack { .. } => "orphan_pack",
            Self::StaleTmp { .. } => "stale_tmp",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyReport {
    pub packs: u64,
    pub objects: u64,
    pub snapshots: u64,
    pub trees: u64,
    pub refs: u64,
    pub problems: Vec<Problem>,
}

impl VerifyReport {
    /// No problems except informational ones.
    pub fn is_ok(&self) -> bool {
        self.problems.iter().all(Problem::is_informational)
    }
}

/// Every `.pack` file under `packs/`, by id.
pub(crate) fn pack_files(packs: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut found = BTreeMap::new();
    let folders = fs::read_dir(packs)?;
    for folder in folders {
        let folder = folder?;
        if !folder.file_type()?.is_dir() {
            continue;
        }
        let shard = folder.file_name();
        for entry in fs::read_dir(folder.path())? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let path = entry.path();
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if path.extension().is_some_and(|ext| ext == "pack")
                && name.len() == 64
                && name
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                && shard == std::ffi::OsStr::new(&name[..2])
            {
                found.insert(name.to_owned(), path);
            }
        }
    }
    Ok(found)
}

/// Index rows of one pack: id -> (kind, offset, stored length).
type IndexRows = HashMap<ObjectId, (u8, u64, u32)>;

/// Check the store. Problems are collected, not returned as errors; an
/// error means verify itself could not run.
pub fn verify(store: &Store, options: VerifyOptions) -> Result<VerifyReport> {
    let mut report = VerifyReport::default();
    let crypto = store.crypto().clone();
    let dirs = store.dirs();
    let on_disk = pack_files(&dirs.packs())?;

    // Index rows, grouped by pack.
    let (indexed, mut objects_by_pack, all_ids) = {
        let db = store.db();
        let conn = db.conn();
        let mut indexed: HashSet<String> = HashSet::new();
        let mut statement = conn.prepare("SELECT pack_id FROM packs")?;
        for row in statement.query_map([], |row| row.get::<_, Vec<u8>>(0))? {
            indexed.insert(hex::encode(row?));
        }
        let mut by_pack: HashMap<String, IndexRows> = HashMap::new();
        let mut all_ids = HashSet::new();
        let mut statement =
            conn.prepare("SELECT id, pack_id, kind, pack_offset, stored_len FROM objects")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, u8>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, u32>(4)?,
            ))
        })?;
        for row in rows {
            let (id, pack, kind, offset, len) = row?;
            let id = blob_id(&id)?;
            all_ids.insert(id);
            by_pack
                .entry(hex::encode(pack))
                .or_default()
                .insert(id, (kind, offset as u64, len));
        }
        (indexed, by_pack, all_ids)
    };
    report.objects = all_ids.len() as u64;

    // Packs: each opens, and its footer matches the index both ways.
    for (name, path) in &on_disk {
        report.packs += 1;
        if !indexed.contains(name) {
            let problem = match store.db().meta_get(&format!("quarantined_pack:{name}"))? {
                Some(reason) => Problem::CorruptPack {
                    pack: name.clone(),
                    reason: String::from_utf8_lossy(&reason).into_owned(),
                },
                None => Problem::OrphanPack { pack: name.clone() },
            };
            report.problems.push(problem);
            continue;
        }
        let reader = match PackReader::open(path, crypto.clone()) {
            Ok(reader) => reader,
            Err(error) => {
                report.problems.push(Problem::CorruptPack {
                    pack: name.clone(),
                    reason: reason(&error),
                });
                continue;
            }
        };
        let mut rows = objects_by_pack.remove(name).unwrap_or_default();
        for entry in reader.entries() {
            match rows.remove(&entry.id) {
                Some((kind, offset, len))
                    if kind == entry.kind as u8
                        && offset == entry.offset
                        && len == entry.stored_len => {}
                Some(_) => report.problems.push(Problem::IndexMismatch {
                    pack: name.clone(),
                    detail: format!("object {} is indexed at another place", entry.id),
                }),
                // Indexed in another pack: the first location wins.
                None if all_ids.contains(&entry.id) => {}
                None => report.problems.push(Problem::IndexMismatch {
                    pack: name.clone(),
                    detail: format!("object {} is in the pack but not in the index", entry.id),
                }),
            }
        }
        for id in rows.keys() {
            report.problems.push(Problem::IndexMismatch {
                pack: name.clone(),
                detail: format!("object {id} is indexed in this pack but not in its footer"),
            });
        }
        if options.read_data {
            match verify_pack_file(path, crypto.clone()) {
                Ok(pack) => {
                    if !pack.name_matches {
                        report.problems.push(Problem::CorruptPack {
                            pack: name.clone(),
                            reason: "content does not match its name".to_owned(),
                        });
                    }
                    for (id, why) in pack.bad_entries {
                        report.problems.push(Problem::CorruptObject {
                            pack: Some(name.clone()),
                            id,
                            reason: why,
                        });
                    }
                }
                Err(error) => report.problems.push(Problem::CorruptPack {
                    pack: name.clone(),
                    reason: reason(&error),
                }),
            }
        }
    }
    for name in &indexed {
        if !on_disk.contains_key(name) {
            report.problems.push(Problem::IndexMismatch {
                pack: name.clone(),
                detail: "the index lists this pack but the file is missing".to_owned(),
            });
        }
    }
    let mut leftover: Vec<_> = objects_by_pack
        .into_keys()
        .filter(|pack| !indexed.contains(pack))
        .collect();
    leftover.sort();
    for pack in leftover {
        report.problems.push(Problem::IndexMismatch {
            pack,
            detail: "objects are indexed in a pack the index doesn't list".to_owned(),
        });
    }

    // Refs: every sealed record opens and matches its row.
    let mut starts: Vec<ObjectId> = Vec::new();
    {
        let db = store.db();
        let mut statement = db
            .conn()
            .prepare("SELECT hidden, version, fence, owner, sealed FROM refs")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Vec<u8>>(4)?,
            ))
        })?;
        for row in rows {
            let (hidden, version, fence, owner, sealed) = row?;
            report.refs += 1;
            let Ok(hidden_bytes) = <[u8; 32]>::try_from(hidden.as_slice()) else {
                report.problems.push(Problem::TamperedRef {
                    hidden: hex::encode(&hidden),
                    reason: "hidden name has the wrong length".to_owned(),
                });
                continue;
            };
            match open_ref_record(
                &crypto,
                &hidden_bytes,
                None,
                version as u64,
                fence as u64,
                owner.as_deref(),
                &sealed,
            ) {
                Ok(state) => starts.push(state.snapshot),
                Err(error) => report.problems.push(Problem::TamperedRef {
                    hidden: hex::encode(hidden),
                    reason: reason(&error),
                }),
            }
        }
        let mut statement = db.conn().prepare("SELECT id FROM snapshots")?;
        for row in statement.query_map([], |row| row.get::<_, Vec<u8>>(0))? {
            starts.push(blob_id(&row?)?);
        }
    }

    // Snapshots decode, and every tree they reach decodes and points only
    // at indexed objects.
    let mut seen_snapshots = HashSet::new();
    let mut seen_trees = HashSet::new();
    for snapshot_id in starts {
        if !seen_snapshots.insert(snapshot_id) {
            continue;
        }
        report.snapshots += 1;
        let snapshot = match store.get_snapshot(&snapshot_id) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                report
                    .problems
                    .push(object_problem(snapshot_id, None, &error));
                continue;
            }
        };
        let mut stack: Vec<ObjectId> = vec![snapshot.root];
        stack.extend(snapshot.sessions);
        while let Some(tree_id) = stack.pop() {
            if !seen_trees.insert(tree_id) {
                continue;
            }
            report.trees += 1;
            let tree = match store.get_tree(&tree_id) {
                Ok(tree) => tree,
                Err(error) => {
                    report
                        .problems
                        .push(object_problem(tree_id, Some(snapshot_id), &error));
                    continue;
                }
            };
            for entry in tree.entries() {
                match entry {
                    Entry::Dir { tree, .. } => stack.push(*tree),
                    Entry::File { chunks, .. } => {
                        for chunk in chunks {
                            if !all_ids.contains(chunk) {
                                report.problems.push(Problem::MissingObject {
                                    id: *chunk,
                                    needed_by: Some(snapshot_id),
                                });
                            }
                        }
                    }
                    Entry::Symlink { .. } => {}
                }
            }
        }
    }

    // Leftovers in tmp/.
    if let Ok(entries) = fs::read_dir(dirs.tmp()) {
        let mut stale: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        stale.sort();
        report
            .problems
            .extend(stale.into_iter().map(|path| Problem::StaleTmp { path }));
    }
    Ok(report)
}

fn reason(error: &StoreError) -> String {
    match error {
        StoreError::Corrupt { reason, .. } => reason.clone(),
        other => other.to_string(),
    }
}

fn object_problem(id: ObjectId, needed_by: Option<ObjectId>, error: &StoreError) -> Problem {
    match error {
        StoreError::NotFound(_) => Problem::MissingObject { id, needed_by },
        StoreError::Corrupt { pack, reason, .. } => Problem::CorruptObject {
            pack: pack.clone(),
            id,
            reason: reason.clone(),
        },
        other => Problem::CorruptObject {
            pack: None,
            id,
            reason: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests;
