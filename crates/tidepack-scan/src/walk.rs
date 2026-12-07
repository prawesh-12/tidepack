//! The walks: ignore-file rules, forced includes, excludes, special files.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, Metadata};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use ignore::{DirEntry, WalkBuilder};

use crate::ScanError;
use crate::rules::{ExcludeReason, Matchers, ScanRules};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Symlink,
    Dir,
}

/// The stat fields the stat cache compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub size: u64,
    pub mtime_ns: i64,
    pub ctime_ns: i64,
    pub ino: u64,
    pub dev: u64,
    pub perm: u32,
}

impl FileStat {
    pub fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            size: metadata.size(),
            mtime_ns: metadata
                .mtime()
                .saturating_mul(1_000_000_000)
                .saturating_add(metadata.mtime_nsec()),
            ctime_ns: metadata
                .ctime()
                .saturating_mul(1_000_000_000)
                .saturating_add(metadata.ctime_nsec()),
            ino: metadata.ino(),
            dev: metadata.dev(),
            perm: metadata.mode() & 0o777,
        }
    }
}

/// One path in the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanEntry {
    /// Relative to the workspace root, `/`-separated, raw bytes.
    pub path: Vec<u8>,
    pub kind: EntryKind,
    pub stat: FileStat,
    pub symlink_target: Option<Vec<u8>>,
}

/// Something the user should hear about, once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanWarning {
    /// A socket, FIFO or device file, which is never captured.
    Special { path: Vec<u8>, kind: &'static str },
    /// A folder on another filesystem, not walked.
    MountPoint { path: Vec<u8> },
    /// A path the walk could not read.
    Unreadable { path: Vec<u8>, error: String },
}

/// A path left out, and why (`--show-excluded`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excluded {
    pub path: Vec<u8>,
    pub reason: ExcludeReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanResult {
    /// Sorted by path bytes; the root itself is not listed.
    pub entries: Vec<ScanEntry>,
    pub warnings: Vec<ScanWarning>,
    pub excluded: Vec<Excluded>,
    /// When this scan started: the stat cache's `cached_at_ns`.
    pub started_at_ns: i64,
}

/// Nanoseconds since the Unix epoch.
pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos() as i64)
}

#[derive(Default)]
struct Notes {
    warnings: Vec<ScanWarning>,
    excluded: Vec<Excluded>,
    forced_roots: Vec<PathBuf>,
}

/// Shared by the walk filters, which must be `Send + Sync + 'static`.
#[derive(Clone)]
struct Context {
    root: Arc<PathBuf>,
    root_dev: u64,
    matchers: Arc<Matchers>,
    skip_dirs: Arc<Vec<Vec<u8>>>,
    notes: Arc<Mutex<Notes>>,
}

impl Context {
    fn relative<'a>(&self, path: &'a Path) -> &'a [u8] {
        path.strip_prefix(self.root.as_path())
            .map_or(b"" as &[u8], |relative| relative.as_os_str().as_bytes())
    }

    fn notes(&self) -> std::sync::MutexGuard<'_, Notes> {
        self.notes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The checks every walk applies: excludes always win, and no walk
    /// crosses into another filesystem. Returns whether to keep the entry.
    fn keep(&self, entry: &DirEntry) -> bool {
        let relative = self.relative(entry.path());
        if relative.is_empty() {
            return true;
        }
        if self.skip_dirs.iter().any(|skip| skip == relative) {
            return false;
        }
        if let Some(reason) = self.matchers.excluded(relative) {
            self.notes().excluded.push(Excluded {
                path: relative.to_vec(),
                reason,
            });
            return false;
        }
        let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
        if is_dir
            && let Ok(metadata) = entry.metadata()
            && metadata.dev() != self.root_dev
        {
            let mut notes = self.notes();
            let path = relative.to_vec();
            if !notes
                .warnings
                .contains(&ScanWarning::MountPoint { path: path.clone() })
            {
                notes.warnings.push(ScanWarning::MountPoint { path });
            }
            return false;
        }
        true
    }
}

/// List the workspace at `root` under `rules`.
pub fn scan(root: &Path, rules: &ScanRules) -> Result<ScanResult, ScanError> {
    let started_at_ns = now_ns();
    let root_meta = fs::symlink_metadata(root).map_err(|source| ScanError::Root {
        path: root.display().to_string(),
        source,
    })?;
    let ctx = Context {
        root: Arc::new(root.to_path_buf()),
        root_dev: root_meta.dev(),
        matchers: Arc::new(Matchers::new(rules)?),
        skip_dirs: Arc::new(rules.skip_dirs.clone()),
        notes: Arc::default(),
    };
    let mut found = BTreeMap::new();

    // Walk 1: what git would track or leave untracked, minus excludes.
    // Forced-include folders (and `.git`) are left to walk 2, which reads
    // them without any ignore rules.
    let main = ctx.clone();
    let walk = WalkBuilder::new(root)
        .hidden(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        .ignore(false)
        .parents(false)
        .require_git(false)
        .follow_links(false)
        .same_file_system(false)
        .add_custom_ignore_filename(".tidepackignore")
        .filter_entry(move |entry| {
            if !main.keep(entry) {
                return false;
            }
            let relative = main.relative(entry.path());
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            !(is_dir && main.matchers.forced(relative))
        })
        .build();
    collect(&ctx, walk, &mut found);

    // Walk 2: find forced-include folders anywhere, ignoring .gitignore.
    let finder = ctx.clone();
    let walk = WalkBuilder::new(root)
        .standard_filters(false)
        .hidden(false)
        .follow_links(false)
        .same_file_system(false)
        .filter_entry(move |entry| {
            if !finder.keep(entry) {
                return false;
            }
            let relative = finder.relative(entry.path());
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            if is_dir && !relative.is_empty() && finder.matchers.forced(relative) {
                finder.notes().forced_roots.push(entry.path().to_path_buf());
                return false;
            }
            true
        })
        .build();
    let mut repositories = Vec::new();
    if root.ancestors().any(git_worktree) {
        repositories.push(root.to_path_buf());
    }
    for result in walk {
        match result {
            Err(error) => warn_unreadable(&ctx, &error),
            Ok(entry)
                if entry.depth() > 0
                    && entry.file_type().is_some_and(|ty| ty.is_dir())
                    && git_worktree(entry.path()) =>
            {
                repositories.push(entry.into_path())
            }
            Ok(_) => {}
        }
    }
    collect_tracked(&ctx, &repositories, &mut found)?;

    // ... then take each one whole, with every ignore rule off.
    let forced_roots = std::mem::take(&mut ctx.notes().forced_roots);
    for forced in forced_roots {
        let inner = ctx.clone();
        let walk = WalkBuilder::new(&forced)
            .standard_filters(false)
            .hidden(false)
            .follow_links(false)
            .same_file_system(false)
            .filter_entry(move |entry| inner.keep(entry))
            .build();
        add_parents(&ctx, &forced, &mut found);
        collect(&ctx, walk, &mut found);
    }

    if rules.report_ignored {
        report_ignored(&ctx, &found);
    }

    let notes = std::mem::take(&mut *ctx.notes());
    let mut warnings = notes.warnings;
    warnings.sort_by(|left, right| warning_path(left).cmp(warning_path(right)));
    let mut excluded = notes.excluded;
    excluded.sort_by(|left, right| left.path.cmp(&right.path));
    excluded.dedup_by(|left, right| left.path == right.path);
    Ok(ScanResult {
        entries: found.into_values().collect(),
        warnings,
        excluded,
        started_at_ns,
    })
}

fn git_worktree(dir: &Path) -> bool {
    let git = dir.join(".git");
    if git.is_dir() {
        return git.join("index").exists();
    }
    if !git.is_file() {
        return false;
    }
    fs::read(git)
        .ok()
        .and_then(|bytes| {
            bytes.strip_prefix(b"gitdir: ").map(|path| {
                let path = path.strip_suffix(b"\n").unwrap_or(path);
                dir.join(std::ffi::OsStr::from_bytes(
                    path.strip_suffix(b"\r").unwrap_or(path),
                ))
                .join("index")
            })
        })
        .is_some_and(|index| index.exists())
}

/// Git ignore files apply only to untracked paths. Revisit the missing index
/// entries through the normal filesystem filters, including .tidepackignore.
fn collect_tracked(
    ctx: &Context,
    repositories: &[PathBuf],
    found: &mut BTreeMap<Vec<u8>, ScanEntry>,
) -> Result<(), ScanError> {
    let mut tracked = HashSet::new();
    for dir in repositories {
        let output = std::process::Command::new("git")
            .args([
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "ls-files",
                "--cached",
                "-z",
                "--",
                ".",
            ])
            .current_dir(dir)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .output()?;
        if !output.status.success() {
            return Err(ScanError::Root {
                path: dir.display().to_string(),
                source: std::io::Error::other("git ls-files could not read the workspace index"),
            });
        }
        for name in output
            .stdout
            .split(|b| *b == 0)
            .filter(|name| !name.is_empty())
        {
            let path = dir.join(std::ffi::OsStr::from_bytes(name));
            if !found.contains_key(ctx.relative(&path)) {
                tracked.insert(path);
            }
        }
    }
    if tracked.is_empty() {
        return Ok(());
    }
    let mut ancestors = HashSet::new();
    for path in &tracked {
        ancestors.extend(
            path.ancestors()
                .skip(1)
                .take_while(|dir| dir.starts_with(ctx.root.as_path()))
                .map(Path::to_path_buf),
        );
    }
    let inner = ctx.clone();
    let tracked = Arc::new(tracked);
    let wanted = tracked.clone();
    let walk = WalkBuilder::new(ctx.root.as_path())
        .standard_filters(false)
        .add_custom_ignore_filename(".tidepackignore")
        .follow_links(false)
        .filter_entry(move |entry| {
            (ancestors.contains(entry.path()) || tracked.contains(entry.path()))
                && inner.keep(entry)
        })
        .build();
    for result in walk {
        match result {
            Ok(entry) if wanted.contains(entry.path()) => {
                let relative = ctx.relative(entry.path());
                if let Some(scanned) = scan_entry(ctx, entry.path(), relative) {
                    add_parents(ctx, entry.path(), found);
                    found.insert(relative.to_vec(), scanned);
                }
            }
            Ok(_) => {}
            Err(error) => warn_unreadable(ctx, &error),
        }
    }
    Ok(())
}

fn warning_path(warning: &ScanWarning) -> &[u8] {
    match warning {
        ScanWarning::Special { path, .. }
        | ScanWarning::MountPoint { path }
        | ScanWarning::Unreadable { path, .. } => path,
    }
}

fn collect(ctx: &Context, walk: ignore::Walk, found: &mut BTreeMap<Vec<u8>, ScanEntry>) {
    for result in walk {
        match result {
            Ok(entry) => {
                let relative = ctx.relative(entry.path());
                if relative.is_empty() || found.contains_key(relative) {
                    continue;
                }
                if let Some(scanned) = scan_entry(ctx, entry.path(), relative) {
                    found.insert(relative.to_vec(), scanned);
                }
            }
            Err(error) => warn_unreadable(ctx, &error),
        }
    }
}

/// A forced-include folder found under git-ignored parents brings those
/// parent folders with it, so the tree can hold it.
fn add_parents(ctx: &Context, forced: &Path, found: &mut BTreeMap<Vec<u8>, ScanEntry>) {
    let mut parent = forced.parent();
    while let Some(dir) = parent {
        let relative = ctx.relative(dir);
        if relative.is_empty() || found.contains_key(relative) {
            break;
        }
        if let Some(scanned) = scan_entry(ctx, dir, relative) {
            found.insert(relative.to_vec(), scanned);
        }
        parent = dir.parent();
    }
}

fn scan_entry(ctx: &Context, path: &Path, relative: &[u8]) -> Option<ScanEntry> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            ctx.notes().warnings.push(ScanWarning::Unreadable {
                path: relative.to_vec(),
                error: error.to_string(),
            });
            return None;
        }
    };
    let file_type = metadata.file_type();
    let (kind, symlink_target) = if file_type.is_symlink() {
        match fs::read_link(path) {
            Ok(target) => (EntryKind::Symlink, Some(target.into_os_string().into_vec())),
            Err(error) => {
                ctx.notes().warnings.push(ScanWarning::Unreadable {
                    path: relative.to_vec(),
                    error: error.to_string(),
                });
                return None;
            }
        }
    } else if file_type.is_dir() {
        (EntryKind::Dir, None)
    } else if file_type.is_file() {
        (EntryKind::File, None)
    } else {
        let kind = if file_type.is_fifo() {
            "FIFO"
        } else if file_type.is_socket() {
            "socket"
        } else {
            "device file"
        };
        ctx.notes().warnings.push(ScanWarning::Special {
            path: relative.to_vec(),
            kind,
        });
        return None;
    };
    Some(ScanEntry {
        path: relative.to_vec(),
        kind,
        stat: FileStat::from_metadata(&metadata),
        symlink_target,
    })
}

fn warn_unreadable(ctx: &Context, error: &ignore::Error) {
    let path = io_path(error).map_or_else(Vec::new, |path| ctx.relative(path).to_vec());
    ctx.notes().warnings.push(ScanWarning::Unreadable {
        path,
        error: error.to_string(),
    });
}

fn io_path(error: &ignore::Error) -> Option<&Path> {
    match error {
        ignore::Error::WithPath { path, .. } => Some(path),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => {
            io_path(err)
        }
        _ => None,
    }
}

/// List paths that only ignore files left out (no descent into them).
fn report_ignored(ctx: &Context, found: &BTreeMap<Vec<u8>, ScanEntry>) {
    let kept: Arc<HashSet<Vec<u8>>> = Arc::new(found.keys().cloned().collect());
    let inner = ctx.clone();
    let walk = WalkBuilder::new(ctx.root.as_path())
        .standard_filters(false)
        .hidden(false)
        .follow_links(false)
        .same_file_system(false)
        .filter_entry(move |entry| {
            let relative = inner.relative(entry.path());
            if relative.is_empty() {
                return true;
            }
            if inner.matchers.excluded(relative).is_some() {
                return false;
            }
            if kept.contains(relative) {
                return true;
            }
            if fs::symlink_metadata(entry.path()).is_ok_and(|meta| {
                let kind = meta.file_type();
                kind.is_dir() || kind.is_file() || kind.is_symlink()
            }) {
                inner.notes().excluded.push(Excluded {
                    path: relative.to_vec(),
                    reason: ExcludeReason::IgnoreFile,
                });
            }
            false
        })
        .build();
    for _ in walk {}
}
