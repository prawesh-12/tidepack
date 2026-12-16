//! `fork`: a second working copy of a snapshot in a new folder, on its own
//! ref. Files the source folder still holds unchanged are cloned (reflink)
//! or copied from it; everything else comes from the store. Never hard
//! links: an edit in one copy must not change the other.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{Mode, OFlags};
use tidepack_core::{ObjectId, RefName};
use tidepack_engine::{Checkout, Engine};
use tidepack_scan::{FileStat, cache_reusable};
use tidepack_store::store::now_ms;
use tidepack_store::{CheckoutRow, CommitOutcome, CommitRequest, RefUpdate, StatRow, Store};

use crate::apply::{apply_plan, write_with};
use crate::plan::FileWrite;
use crate::{
    RestoreError, RestoreOptions, RestoreStats, Result, SafeRoot, io_at, plan_restore,
    snapshot_layout,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForkStats {
    pub restore: RestoreStats,
    /// Files cloned from the source folder, sharing its disk blocks.
    pub reflinked: u64,
    /// Files copied from the source folder (no reflink support here).
    pub copied: u64,
    /// Files written from the store: changed in the source since the
    /// snapshot, or not in its stat cache.
    pub from_store: u64,
}

/// Make `target` (which must not exist, nor be inside `source`'s folder) a
/// copy of `snapshot`, recorded as a checkout on `ref_name` (which must
/// not exist).
pub fn fork(
    engine: &Engine,
    source: &Checkout,
    snapshot: ObjectId,
    target: &Path,
    ref_name: &RefName,
) -> Result<ForkStats> {
    let store = engine.store();
    let target = resolve_target(&source.path, target)?;
    let store_root = store
        .dirs()
        .root()
        .canonicalize()
        .map_err(io_at(store.dirs().root().as_os_str().as_encoded_bytes()))?;
    if target.starts_with(&store_root) {
        return Err(RestoreError::BadPath {
            path: target.display().to_string(),
            reason: "fork target is inside the active store",
        });
    }
    if store.db().read_ref(ref_name, store.crypto())?.is_some() {
        return Err(RestoreError::RefExists {
            name: ref_name.as_str().to_owned(),
        });
    }
    let root = store.get_snapshot(&snapshot)?.root;
    let layout = snapshot_layout(store, root)?;
    if !layout.is_portable() {
        return Err(RestoreError::NotPortable { layout });
    }
    rustix::fs::mkdir(&target, Mode::from_raw_mode(0o755)).map_err(|errno| {
        if errno == rustix::io::Errno::EXIST {
            RestoreError::TargetExists {
                path: target.display().to_string(),
            }
        } else {
            io_at(target.as_os_str().as_encoded_bytes())(errno.into())
        }
    })?;

    let checkout = Checkout {
        path: target.clone(),
        ref_name: ref_name.clone(),
        rules: source.rules.clone(),
    };
    let plan = plan_restore(engine, &checkout, root)?;
    let from = ForkSource::new(store, source)?;
    let (restore, rows) = apply_plan(
        engine,
        &checkout,
        &plan,
        &RestoreOptions::default(),
        Some(&from),
        None,
    )?;

    let txn = store.begin_write()?;
    let outcome = txn.commit(CommitRequest {
        snapshot: None,
        ref_update: Some(RefUpdate {
            name: ref_name.clone(),
            expect_version: None,
            new_snapshot: snapshot,
            ownership: None,
        }),
        stat_cache: rows,
        checkout: Some(CheckoutRow {
            path: Engine::checkout_key(&checkout),
            ref_name: ref_name.clone(),
            created_at: now_ms(),
        }),
        ..CommitRequest::default()
    })?;
    if let CommitOutcome::RefConflict { .. } = outcome {
        return Err(RestoreError::RefExists {
            name: ref_name.as_str().to_owned(),
        });
    }
    let reflinked = from.reflinked.into_inner();
    let copied = from.copied.into_inner();
    Ok(ForkStats {
        from_store: restore.files_written.saturating_sub(reflinked + copied),
        restore,
        reflinked,
        copied,
    })
}

/// The absolute target path, refused if it is inside the source folder
/// (the scanner would capture the fork).
fn resolve_target(source: &Path, target: &Path) -> Result<PathBuf> {
    let bad = |reason: &'static str| RestoreError::BadPath {
        path: target.display().to_string(),
        reason,
    };
    let name = target
        .file_name()
        .ok_or_else(|| bad("the fork folder needs a name"))?;
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = parent.canonicalize().map_err(|error| RestoreError::Io {
        path: parent.display().to_string(),
        source: error,
    })?;
    let full = parent.join(name);
    let source = source.canonicalize().map_err(|error| RestoreError::Io {
        path: source.display().to_string(),
        source: error,
    })?;
    if full.starts_with(&source) {
        return Err(RestoreError::InsideWorkspace {
            path: full.display().to_string(),
        });
    }
    Ok(full)
}

/// The source folder and its stat cache, for files it still holds as the
/// snapshot recorded them.
pub(crate) struct ForkSource<'s> {
    root: SafeRoot,
    rows: HashMap<Vec<u8>, StatRow>,
    store: &'s Store,
    reflinked: AtomicU64,
    copied: AtomicU64,
}

impl<'s> ForkSource<'s> {
    fn new(store: &'s Store, source: &Checkout) -> Result<Self> {
        Ok(Self {
            root: SafeRoot::open(&source.path)?,
            rows: store.db().stat_cache_for(&Engine::checkout_key(source))?,
            store,
            reflinked: AtomicU64::new(0),
            copied: AtomicU64::new(0),
        })
    }

    /// Write `file` from the source folder if it still matches; `None`
    /// when it doesn't, so the caller writes it from the store.
    pub(crate) fn write(
        &self,
        root: &SafeRoot,
        file: &FileWrite,
        durable: bool,
    ) -> Result<Option<(FileStat, i64)>> {
        let Some(row) = self.rows.get(&file.path) else {
            return Ok(None);
        };
        if row.chunks != file.chunks {
            return Ok(None);
        }
        let Some(mut from) = self.open_unchanged(&file.path, row) else {
            return Ok(None);
        };
        let written = write_with(root, file, durable, |out| {
            let cloned = clone(out, &from);
            if !cloned {
                io::copy(&mut from, out).map_err(io_at(&file.path))?;
            }
            // The source may have changed while it was read: then the
            // snapshot's bytes come from the store after all.
            let still = from
                .metadata()
                .is_ok_and(|metadata| cache_reusable(row, &FileStat::from_metadata(&metadata)));
            if still {
                let counter = if cloned {
                    &self.reflinked
                } else {
                    &self.copied
                };
                counter.fetch_add(1, Ordering::Relaxed);
                return out.metadata().map(|m| m.len()).map_err(io_at(&file.path));
            }
            out.set_len(0).map_err(io_at(&file.path))?;
            out.seek(SeekFrom::Start(0)).map_err(io_at(&file.path))?;
            let mut got = 0u64;
            for id in &file.chunks {
                let bytes = self.store.get(id)?;
                out.write_all(&bytes).map_err(io_at(&file.path))?;
                got += bytes.len() as u64;
            }
            Ok(got)
        })?;
        Ok(Some(written))
    }

    /// The source file, opened without following symlinks, if its stat
    /// still matches the cache row (the snap's racy-timestamp rule).
    fn open_unchanged(&self, path: &[u8], row: &StatRow) -> Option<File> {
        let (parent, name) = self.root.open_parent(path).ok()?;
        let fd = rustix::fs::openat(
            &parent,
            &name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
        let file = File::from(fd);
        let metadata = file.metadata().ok()?;
        (metadata.is_file() && cache_reusable(row, &FileStat::from_metadata(&metadata)))
            .then_some(file)
    }
}

/// Share `from`'s blocks with `out` (FICLONE), where the filesystem can.
#[cfg(target_os = "linux")]
fn clone(out: &File, from: &File) -> bool {
    rustix::fs::ioctl_ficlone(out, from).is_ok()
}

#[cfg(not(target_os = "linux"))]
fn clone(_out: &File, _from: &File) -> bool {
    false
}
