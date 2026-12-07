#![forbid(unsafe_code)]

//! Agent session adapters: capture a coding agent's own session files
//! with every snapshot, and put them back on another machine under
//! another path so the conversation can continue there. Session files
//! are copied, never edited in place, and an agent's own databases are
//! never written.

pub mod claude;
pub mod codex;
mod rewrite;

use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tidepack_chunk::chunk_reader;
use tidepack_core::{Encode, Entry, ObjectId, ObjectKind, Paths, TreeBuilder};
use tidepack_store::{Store, StoreError, WriteTxn};

pub use claude::ClaudeAdapter;
pub use codex::CodexAdapter;
pub(crate) use rewrite::{claude_format_known, codex_format_known};

#[derive(Debug, thiserror::Error)]
pub enum AgentsError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Scan(#[from] tidepack_scan::ScanError),
    #[error("{path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    #[error("bad sessions manifest: {0}")]
    BadManifest(String),
    /// Import would overwrite session files that are neither identical
    /// nor a prefix of the incoming ones. Nothing was written.
    #[error("existing session files differ from the imported ones: {}", show_paths(.paths))]
    Conflict { paths: Vec<Vec<u8>> },
}

fn show_paths(paths: &[Vec<u8>]) -> String {
    paths
        .iter()
        .take(3)
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

pub type Result<T, E = AgentsError> = std::result::Result<T, E>;

fn io_at(path: &Path) -> impl FnOnce(std::io::Error) -> AgentsError + '_ {
    move |source| AgentsError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Which agent a session belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentKind {
    Claude,
    Codex,
}

impl AgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    /// Session versions whose format has a fixture in this repository.
    pub fn known_versions(&self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["2.1.332", "2.1.337"],
            Self::Codex => &["0.172.0", "0.174.0"],
        }
    }

    pub fn version_known(&self, version: &str) -> bool {
        self.known_versions().contains(&version)
    }
}

/// An agent found on this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInstall {
    pub kind: AgentKind,
    /// The agent's home folder (`$CLAUDE_CONFIG_DIR` / `$CODEX_HOME` based).
    pub home: PathBuf,
    /// From `<agent> --version`, when the program runs.
    pub version: Option<String>,
}

/// The session files of one workspace, as found by an adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFiles {
    pub agent: AgentKind,
    /// Folder the relative paths are under: the Claude project folder, or
    /// the Codex sessions root.
    pub root: PathBuf,
    /// Files relative to `root`, `/`-separated, sorted.
    pub files: Vec<Vec<u8>>,
    /// Session ids found among those files.
    pub session_ids: Vec<String>,
}

/// One captured session file: its path inside the sessions tree
/// (`manifest.json`, `claude/…` or `codex/…`) and its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFile {
    pub path: Vec<u8>,
    pub bytes: Vec<u8>,
}

/// Options for placing captured sessions on this machine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportOpts {
    /// Back up differing existing files instead of refusing.
    pub force: bool,
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Session-tree-relative paths written (or replaced).
    pub written: Vec<Vec<u8>>,
    /// Paths already holding exactly the imported bytes.
    pub skipped: Vec<Vec<u8>>,
    /// Paths whose previous contents were backed up (`<name>.tidepack-bak-<ms>`).
    pub backed_up: Vec<Vec<u8>>,
    /// Human-readable notes (unrecognised format, untested version, …).
    pub warnings: Vec<String>,
}

/// One agent's sessions inside a snapshot, as the manifest records them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSession {
    pub id: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentManifest {
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// `"known"` when the format check passed, else `"unknown"`.
    pub format: String,
    #[serde(default)]
    pub sessions: Vec<ManifestSession>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_session_id: Option<String>,
}

/// `manifest.json` at the root of a snapshot's sessions tree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub v: u8,
    pub workspace_path: String,
    #[serde(default)]
    pub agents: Vec<AgentManifest>,
}

impl Manifest {
    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let manifest: Manifest = serde_json::from_slice(bytes)
            .map_err(|error| AgentsError::BadManifest(error.to_string()))?;
        if manifest.v != 1 {
            return Err(AgentsError::BadManifest(format!(
                "version {} is not understood",
                manifest.v
            )));
        }
        // Session ids land in printed resume commands a user may
        // copy-paste into a shell. Real ids (Claude Code, Codex) are
        // plain [A-Za-z0-9._-] tokens; reject anything else here so a
        // crafted manifest cannot smuggle shell syntax into that line.
        for agent in &manifest.agents {
            let mut ids: Vec<&str> = agent.sessions.iter().map(|s| s.id.as_str()).collect();
            if let Some(last) = &agent.last_session_id {
                ids.push(last);
            }
            for id in ids {
                if id.is_empty()
                    || id.len() > 128
                    || !id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
                {
                    return Err(AgentsError::BadManifest(format!(
                        "session id {id:?} is not a plain session token"
                    )));
                }
            }
        }
        Ok(manifest)
    }

    pub fn agent(&self, kind: AgentKind) -> Option<&AgentManifest> {
        self.agents
            .iter()
            .find(|agent| agent.agent == kind.as_str())
    }
}

/// Reading and placing one agent's session files.
pub trait SessionAdapter: Send + Sync {
    fn agent(&self) -> AgentKind;
    /// Home folder and version, when the agent or its home is present.
    fn detect(&self) -> Option<AgentInstall>;
    /// The session files belonging to `workspace`.
    fn discover(&self, workspace: &Path) -> Result<Vec<SessionFiles>>;
    /// Read each file stably, trimmed to its last complete line, at its
    /// sessions-tree path.
    fn export(&self, files: &SessionFiles) -> Result<Vec<CapturedFile>>;
    /// Place `files` (this agent's captured files) under this machine's
    /// agent home for `new_ws`, rewriting recorded working folders from
    /// `old_ws` when the format is recognised. Never loses existing
    /// session data: see [`ImportReport`].
    fn import(
        &self,
        files: &[CapturedFile],
        old_ws: &[u8],
        new_ws: &Path,
        opts: &ImportOpts,
    ) -> Result<ImportReport>;
    /// The command that continues session `session_id` in the workspace.
    fn resume_command(&self, session_id: &str) -> Vec<String>;
}

/// Both adapters for this machine's resolved agent homes.
pub fn adapters(paths: &Paths) -> Vec<Box<dyn SessionAdapter>> {
    vec![
        Box::new(ClaudeAdapter::new(paths.claude_config_dir().to_path_buf())),
        Box::new(CodexAdapter::new(paths.codex_home().to_path_buf())),
    ]
}

/// `<program> --version` (five seconds at most), first version-shaped
/// token of its first line.
pub(crate) fn program_version(program: &str) -> Option<String> {
    let mut found: Option<PathBuf> = None;
    for dir in std::env::split_paths(&std::env::var_os("PATH")?) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            found = Some(candidate);
            break;
        }
    }
    let path = found?;
    let mut child = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    loop {
        if child.try_wait().ok()?.is_some() {
            break;
        }
        if started.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    for token in text.lines().next()?.split_whitespace() {
        let token = token.trim_start_matches('v');
        if token.len() >= 5
            && token.bytes().next().is_some_and(|b| b.is_ascii_digit())
            && token.contains('.')
        {
            return Some(token.to_owned());
        }
    }
    None
}

/// Shared `detect`: present when the home folder exists or the program runs.
pub(crate) fn detect(kind: AgentKind, home: &Path, program: &str) -> Option<AgentInstall> {
    let version = program_version(program);
    if home.is_dir() || version.is_some() {
        Some(AgentInstall {
            kind,
            home: home.to_path_buf(),
            version,
        })
    } else {
        None
    }
}

/// Read `root/relative` stably (the agent may still be appending),
/// trimmed to the last complete line. `None` when the file vanished or
/// kept changing through every attempt.
pub(crate) fn read_session_file(root: &Path, relative: &[u8]) -> Result<Option<Vec<u8>>> {
    let path = root.join(os_str(relative));
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => metadata,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AgentsError::Io {
                path: path.display().to_string(),
                source: error,
            });
        }
    };
    let walked = tidepack_scan::FileStat::from_metadata(&metadata);
    let outcome = tidepack_scan::read_stable(root, relative, &walked, |file, _| {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok::<_, std::io::Error>(bytes)
    })
    .map_err(|source| AgentsError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let bytes = match outcome {
        tidepack_scan::ReadOutcome::Read { value, .. } => value,
        tidepack_scan::ReadOutcome::Unstable | tidepack_scan::ReadOutcome::Vanished => {
            return Ok(None);
        }
    };
    Ok(Some(trim_to_last_line(&bytes)))
}

/// Bytes up to and including the last newline (a half-written final line
/// is left for the next snapshot).
pub(crate) fn trim_to_last_line(bytes: &[u8]) -> Vec<u8> {
    match bytes.iter().rposition(|byte| *byte == b'\n') {
        Some(at) => bytes[..=at].to_vec(),
        None => Vec::new(),
    }
}

pub(crate) fn os_str(bytes: &[u8]) -> &std::ffi::OsStr {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(bytes)
}

pub(crate) fn rel_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Every file under `root`, recursively, as sorted relative paths.
/// Symlinks are not followed.
pub(crate) fn walk_files(root: &Path) -> Result<Vec<Vec<u8>>> {
    fn walk(dir: &Path, prefix: &[u8], out: &mut Vec<Vec<u8>>) -> Result<()> {
        let entries = fs::read_dir(dir).map_err(|source| AgentsError::Io {
            path: dir.display().to_string(),
            source,
        })?;
        let mut found: Vec<_> =
            entries
                .collect::<Result<_, _>>()
                .map_err(|source| AgentsError::Io {
                    path: dir.display().to_string(),
                    source,
                })?;
        found.sort_by_key(|entry| entry.file_name());
        for entry in found {
            let name = entry.file_name();
            use std::os::unix::ffi::OsStrExt;
            let name = name.as_os_str().as_bytes();
            let rel = if prefix.is_empty() {
                name.to_vec()
            } else {
                [prefix, b"/", name].concat()
            };
            let path = entry.path();
            let kind = entry.file_type().map_err(|source| AgentsError::Io {
                path: path.display().to_string(),
                source,
            })?;
            if kind.is_dir() {
                walk(&path, &rel, out)?;
            } else if kind.is_file() {
                out.push(rel);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    if root.is_dir() {
        walk(root, b"", &mut out)?;
    }
    out.sort();
    Ok(out)
}

/// Place `files` (relative path, bytes) under `target_root`, writing
/// each through a temp file plus rename. Conflicts are checked for every
/// file before anything is written.
pub(crate) fn import_into(
    target_root: &Path,
    files: &[(Vec<u8>, Vec<u8>)],
    opts: &ImportOpts,
    now_ms: u64,
) -> Result<ImportReport> {
    let mut report = ImportReport::default();
    let mut conflicts: Vec<Vec<u8>> = Vec::new();
    for (rel, bytes) in files {
        let target = target_root.join(os_str(rel));
        match fs::read(&target) {
            Ok(existing) if existing == *bytes => report.skipped.push(rel.clone()),
            Ok(existing) if bytes.starts_with(&existing) => {}
            Ok(_) => conflicts.push(rel.clone()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_at(&target)(error)),
        }
    }
    if !conflicts.is_empty() && !opts.force {
        return Err(AgentsError::Conflict { paths: conflicts });
    }
    let conflict_set: std::collections::HashSet<&[u8]> =
        conflicts.iter().map(Vec::as_slice).collect();
    for (rel, bytes) in files {
        if report.skipped.contains(rel) {
            continue;
        }
        let target = target_root.join(os_str(rel));
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(io_at(parent))?;
        }
        if conflict_set.contains(rel.as_slice()) {
            let backup = backup_path(&target, now_ms);
            fs::rename(&target, &backup).map_err(io_at(&target))?;
            report.backed_up.push(rel.clone());
        }
        write_temp_rename(&target, bytes)?;
        report.written.push(rel.clone());
    }
    Ok(report)
}

fn backup_path(target: &Path, now_ms: u64) -> PathBuf {
    let mut name = target
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(format!(".tidepack-bak-{now_ms}"));
    target.with_file_name(name)
}

/// Write `bytes` beside `target` under a temp name, then rename over it.
fn write_temp_rename(target: &Path, bytes: &[u8]) -> Result<()> {
    let parent = target.parent().unwrap_or(Path::new("."));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for _ in 0..16 {
        let mut random = [0u8; 4];
        getrandom::fill(&mut random).map_err(|error| AgentsError::Io {
            path: target.display().to_string(),
            source: std::io::Error::other(error.to_string()),
        })?;
        let temp = parent.join(format!(".{name}.tidepack-import-{}", hex::encode(random)));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(mut file) => {
                use std::io::Write;
                file.write_all(bytes).map_err(io_at(&temp))?;
                file.sync_all().map_err(io_at(&temp))?;
                drop(file);
                fs::rename(&temp, target).map_err(io_at(target))?;
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_at(&temp)(error)),
        }
    }
    Err(AgentsError::Io {
        path: target.display().to_string(),
        source: std::io::Error::other("could not find a free temp name"),
    })
}

/// Whether `files` under this agent prefix look like a known format.
pub(crate) fn format_known(kind: AgentKind, files: &[CapturedFile]) -> bool {
    files.iter().any(|file| {
        let is_session = match kind {
            AgentKind::Claude => file.path.ends_with(b".jsonl"),
            AgentKind::Codex => file.path.ends_with(b".jsonl"),
        };
        is_session
            && match kind {
                AgentKind::Claude => claude_format_known(&file.bytes),
                AgentKind::Codex => codex_format_known(&file.bytes),
            }
    })
}

/// Discover and export every enabled adapter's captured files for
/// `workspace` (manifest included, sorted), or `None` when nothing
/// was captured. No store transaction is opened: callers begin one
/// only when this returns `Some`, so an empty capture never commits
/// (nor takes the store lock).
/// `hints` gives a preferred last session per agent (from a hook's
/// `session_id`); without one, the most recently modified session wins.
pub fn capture_files(
    adapters: &[&dyn SessionAdapter],
    workspace: &Path,
    hints: &[(AgentKind, String)],
) -> Result<Option<Vec<CapturedFile>>> {
    let mut captured: Vec<CapturedFile> = Vec::new();
    let mut manifest = Manifest {
        v: 1,
        workspace_path: workspace.to_string_lossy().into_owned(),
        agents: Vec::new(),
    };
    for adapter in adapters {
        let kind = adapter.agent();
        let install = adapter.detect();
        let groups = adapter.discover(workspace)?;
        let mut exported: Vec<CapturedFile> = Vec::new();
        for group in &groups {
            exported.extend(adapter.export(group)?);
        }
        if exported.is_empty() {
            continue;
        }
        let known = format_known(kind, &exported);
        let hint = hints
            .iter()
            .find(|(hint_kind, _)| *hint_kind == kind)
            .map(|(_, id)| id.clone());
        let entry = agent_manifest(kind, install.as_ref(), &groups, &exported, hint, known);
        manifest.agents.push(entry);
        captured.extend(exported);
    }
    if captured.is_empty() {
        return Ok(None);
    }
    captured.push(CapturedFile {
        path: b"manifest.json".to_vec(),
        bytes: manifest.to_bytes(),
    });
    captured.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(Some(captured))
}

/// Chunk, seal and tree `files` (from `capture_files`) into the
/// store under `txn`; returns the sessions tree id.
pub fn put_captured(store: &Store, txn: &WriteTxn, files: &[CapturedFile]) -> Result<ObjectId> {
    put_tree(store, txn, files)
}

fn agent_manifest(
    kind: AgentKind,
    install: Option<&AgentInstall>,
    groups: &[SessionFiles],
    exported: &[CapturedFile],
    hint: Option<String>,
    known: bool,
) -> AgentManifest {
    let prefix: &[u8] = match kind {
        AgentKind::Claude => b"claude/",
        AgentKind::Codex => b"codex/",
    };
    let rels: Vec<&[u8]> = exported
        .iter()
        .filter_map(|file| file.path.strip_prefix(prefix))
        .collect();
    let mut sessions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut extra: Vec<String> = Vec::new();
    match kind {
        AgentKind::Claude => {
            let ids: std::collections::HashSet<&str> = groups
                .iter()
                .flat_map(|g| g.session_ids.iter().map(String::as_str))
                .collect();
            for rel in &rels {
                let text = rel_string(rel);
                let first = text.split('/').next().unwrap_or_default();
                if text.starts_with("memory/") {
                    extra.push(text);
                } else if text.contains('/') {
                    if ids.contains(first) {
                        sessions.entry(first.to_owned()).or_default().push(text);
                    } else {
                        extra.push(text);
                    }
                } else if let Some(stem) = text.strip_suffix(".jsonl") {
                    if ids.contains(stem) {
                        sessions.entry(stem.to_owned()).or_default().push(text);
                    } else {
                        extra.push(text);
                    }
                } else {
                    extra.push(text);
                }
            }
        }
        AgentKind::Codex => {
            for (group, rel) in groups.iter().zip(&rels) {
                let id = group
                    .session_ids
                    .first()
                    .cloned()
                    .unwrap_or_else(|| codex_id_from_name(rel_string(rel).as_str()));
                sessions.entry(id).or_default().push(rel_string(rel));
            }
            if sessions.is_empty() {
                for rel in &rels {
                    sessions
                        .entry(codex_id_from_name(rel_string(rel).as_str()))
                        .or_default()
                        .push(rel_string(rel));
                }
            }
        }
    }
    for files in sessions.values_mut() {
        files.sort();
    }
    extra.sort();
    let last = hint.filter(|id| sessions.contains_key(id)).or_else(|| {
        // The session whose files were modified most recently.
        let mut best: Option<(u64, String)> = None;
        for group in groups {
            for rel in &group.files {
                let Some(modified) = modified_ms(&group.root.join(os_str(rel))) else {
                    continue;
                };
                let text = rel_string(rel);
                let id = match kind {
                    AgentKind::Claude => {
                        let first = text.split('/').next().unwrap_or_default().to_owned();
                        let stem = first.strip_suffix(".jsonl").unwrap_or(&first).to_owned();
                        if sessions.contains_key(&stem) {
                            stem
                        } else if sessions.contains_key(&first) {
                            first
                        } else {
                            continue;
                        }
                    }
                    AgentKind::Codex => {
                        let Some(id) = group.session_ids.first() else {
                            continue;
                        };
                        id.clone()
                    }
                };
                if best.as_ref().is_none_or(|(at, _)| modified >= *at) {
                    best = Some((modified, id));
                }
            }
        }
        best.map(|(_, id)| id)
    });
    AgentManifest {
        agent: kind.as_str().to_owned(),
        version: install.and_then(|i| i.version.clone()),
        format: if known { "known" } else { "unknown" }.to_owned(),
        sessions: sessions
            .into_iter()
            .map(|(id, files)| ManifestSession { id, files })
            .collect(),
        extra,
        last_session_id: last,
    }
}

fn modified_ms(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

/// Session id from a rollout file name (`rollout-<stamp>-<uuid>.jsonl`).
fn codex_id_from_name(name: &str) -> String {
    let stem = name.strip_suffix(".jsonl").unwrap_or(name);
    // The 36-byte tail slice must land on a char boundary: a crafted
    // multi-byte name would otherwise panic mid-hook (the hook must
    // never fail the agent's turn).
    if let Some(tail) = stem.len().checked_sub(36).and_then(|at| stem.get(at..)) {
        tail.to_owned()
    } else {
        stem.rsplit('-').next().unwrap_or(stem).to_owned()
    }
}

/// Chunk and put every captured file, then build their tree bottom-up.
fn put_tree(store: &Store, txn: &WriteTxn, files: &[CapturedFile]) -> Result<ObjectId> {
    let params = &store.config().chunk;
    let crypto = store.crypto();
    struct Ready {
        parts: Vec<Vec<u8>>,
        chunks: Vec<ObjectId>,
        size: u64,
    }
    let mut ready: Vec<Ready> = Vec::with_capacity(files.len());
    for file in files {
        let mut chunks = Vec::new();
        let iter = chunk_reader(
            Cursor::new(&file.bytes),
            file.bytes.len() as u64,
            params,
            crypto.keys.chunk_keys(),
            crypto.keys.id_key(),
        );
        for chunk in iter {
            let chunk = chunk.map_err(|source| AgentsError::Io {
                path: "sessions tree".to_owned(),
                source,
            })?;
            if !store.has(&chunk.id)? {
                txn.put_with_id(chunk.id, ObjectKind::Chunk, &chunk.data)?;
            }
            chunks.push(chunk.id);
        }
        ready.push(Ready {
            parts: file
                .path
                .split(|byte| *byte == b'/')
                .map(|p| p.to_vec())
                .collect(),
            chunks,
            size: file.bytes.len() as u64,
        });
    }
    fn build(txn: &WriteTxn, files: &[Ready], prefix: &[Vec<u8>]) -> Result<ObjectId> {
        let mut builder = TreeBuilder::new();
        let mut dirs: BTreeMap<Vec<u8>, Vec<usize>> = BTreeMap::new();
        for (index, file) in files.iter().enumerate() {
            if file.parts.len() <= prefix.len() || !file.parts.starts_with(prefix) {
                continue;
            }
            let name = &file.parts[prefix.len()];
            if file.parts.len() == prefix.len() + 1 {
                builder
                    .add(Entry::File {
                        name: name.clone(),
                        perm: 0o644,
                        mtime_sec: 0,
                        mtime_nsec: 0,
                        size: file.size,
                        chunks: file.chunks.clone(),
                    })
                    .map_err(|error| AgentsError::BadManifest(error.to_string()))?;
            } else {
                dirs.entry(name.clone()).or_default().push(index);
            }
        }
        for (name, inside) in dirs {
            let mut deeper = prefix.to_vec();
            deeper.push(name.clone());
            let subset: Vec<Ready> = inside
                .iter()
                .map(|index| Ready {
                    parts: files[*index].parts.clone(),
                    chunks: files[*index].chunks.clone(),
                    size: files[*index].size,
                })
                .collect();
            let tree = build(txn, &subset, &deeper)?;
            builder
                .add(Entry::Dir {
                    name,
                    perm: 0o755,
                    tree,
                })
                .map_err(|error| AgentsError::BadManifest(error.to_string()))?;
        }
        let bytes = builder
            .build()
            .map_err(|error| AgentsError::BadManifest(error.to_string()))?
            .encode();
        let id = txn.id_of(&bytes);
        txn.put_with_id(id, ObjectKind::Tree, &bytes)?;
        Ok(id)
    }
    build(txn, &ready, &[])
}

#[cfg(test)]
mod tests {
    use super::codex_id_from_name;

    #[test]
    fn codex_id_from_name_never_panics_on_multibyte_names() {
        // Genuine rollout names are ASCII; a crafted multi-byte name
        // must fall back instead of slicing mid-character (the hook
        // path must never panic).
        let crafted = format!("xxéa{}.jsonl", "a".repeat(34));
        let _ = codex_id_from_name(&crafted);
        let crafted = format!("{}é{}.jsonl", "x".repeat(2), "a".repeat(35));
        let _ = codex_id_from_name(&crafted);

        let uuid = "01234567-89ab-cdef-0123-456789abcdef";
        assert_eq!(uuid.len(), 36);
        let genuine = format!("rollout-2026-01-01T00-00-00-{uuid}.jsonl");
        assert_eq!(codex_id_from_name(&genuine), uuid);
    }
}
