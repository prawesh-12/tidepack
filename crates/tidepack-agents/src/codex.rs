//! The Codex adapter. Sessions are rollout files under
//! `<home>/sessions/YYYY/MM/DD/`. Codex's own SQLite databases are never
//! read for import decisions and never written.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{
    AgentInstall, AgentKind, CapturedFile, ImportOpts, ImportReport, Result, SessionAdapter,
    SessionFiles, Verdict, detect, import_into, os_str, read_session_file, rel_string, verdicts,
    walk_files,
};
use crate::codex_id_from_name;
use crate::rewrite::{codex_format_known, rewrite_codex};

/// Codex's adapter, rooted at its home (`$CODEX_HOME`).
#[derive(Debug, Clone)]
pub struct CodexAdapter {
    home: PathBuf,
    program: String,
}

impl CodexAdapter {
    pub fn new(home: PathBuf) -> Self {
        Self::with_program(home, "codex")
    }

    pub fn with_program(home: PathBuf, program: impl Into<String>) -> Self {
        Self {
            home,
            program: program.into(),
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    fn sessions_root(&self) -> PathBuf {
        self.home.join("sessions")
    }

    /// The `(relative path, rewritten bytes)` pairs `import` would place.
    fn placed(
        &self,
        files: &[CapturedFile],
        old_ws: &[u8],
        new_ws: &Path,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let new_bytes: Vec<u8> = new_ws.as_os_str().as_encoded_bytes().to_vec();
        let mut placed = Vec::new();
        for file in files.iter().filter(|file| file.path.starts_with(b"codex/")) {
            let rel = &file.path[b"codex/".len()..];
            let bytes = if file.path.ends_with(b".jsonl") && codex_format_known(&file.bytes) {
                rewrite_codex(&file.bytes, old_ws, &new_bytes)
            } else {
                file.bytes.clone()
            };
            placed.push((rel.to_vec(), bytes));
        }
        placed
    }
}

/// The `payload.cwd` of a rollout's first (`session_meta`) line.
fn session_meta_cwd(bytes: &[u8]) -> Option<(String, String)> {
    let first = bytes.split(|byte| *byte == b'\n').next()?;
    let value: serde_json::Value = serde_json::from_slice(first).ok()?;
    if value.get("type").and_then(|v| v.as_str()) != Some("session_meta") {
        return None;
    }
    let payload = value.get("payload")?;
    let cwd = payload.get("cwd")?.as_str()?.to_owned();
    let id = payload
        .get("id")
        .and_then(|v| v.as_str())
        .or_else(|| payload.get("session_id").and_then(|v| v.as_str()))
        .unwrap_or_default()
        .to_owned();
    Some((id, cwd))
}

impl SessionAdapter for CodexAdapter {
    fn agent(&self) -> AgentKind {
        AgentKind::Codex
    }

    fn program_name(&self) -> &str {
        &self.program
    }

    fn detect(&self) -> Option<AgentInstall> {
        detect(AgentKind::Codex, &self.home, &self.program)
    }

    fn discover(&self, workspace: &Path) -> Result<Vec<SessionFiles>> {
        let root = self.sessions_root();
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        let wanted = workspace.to_string_lossy().into_owned();
        let cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs(90 * 24 * 60 * 60))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut rels: Vec<Vec<u8>> = walk_files(&self.home, &root)?
            .into_iter()
            .filter(|rel| rel.ends_with(b".jsonl") && rel_string(rel).contains("rollout-"))
            .collect();
        // Newest folder first: date paths sort chronologically as text.
        rels.sort_by(|left, right| right.cmp(left));
        let mut groups = Vec::new();
        for rel in rels {
            let path = root.join(os_str(&rel));
            if let Ok(metadata) = fs::metadata(&path)
                && let Ok(modified) = metadata.modified()
                && modified < cutoff
            {
                continue;
            }
            let Some(bytes) = read_session_file(&self.home, &root, &rel)? else {
                continue;
            };
            let Some((id, cwd)) = session_meta_cwd(&bytes) else {
                continue;
            };
            // Exact or under the workspace, by string or after
            // canonicalizing both sides (symlinked spellings such
            // as macOS /var vs /private/var must still match).
            let string_match = cwd == wanted
                || cwd
                    .strip_prefix(wanted.as_str())
                    .is_some_and(|rest| rest.starts_with('/'));
            let canonical_match = fs::canonicalize(&cwd).ok().is_some_and(|cwd_canonical| {
                fs::canonicalize(workspace).is_ok_and(|ws| cwd_canonical.starts_with(ws))
            });
            if !string_match && !canonical_match {
                continue;
            }
            groups.push(SessionFiles {
                agent: AgentKind::Codex,
                root: root.clone(),
                session_ids: vec![if id.is_empty() {
                    codex_id_from_name(&rel_string(&rel))
                } else {
                    id
                }],
                files: vec![rel],
            });
        }
        Ok(groups)
    }

    fn export(&self, files: &SessionFiles) -> Result<Vec<CapturedFile>> {
        let mut out = Vec::new();
        for rel in &files.files {
            if let Some(bytes) = read_session_file(&self.home, &files.root, rel)? {
                out.push(CapturedFile {
                    path: [b"codex/".as_slice(), rel].concat(),
                    bytes,
                });
            }
        }
        Ok(out)
    }

    fn import(
        &self,
        files: &[CapturedFile],
        old_ws: &[u8],
        new_ws: &Path,
        opts: &ImportOpts,
    ) -> Result<ImportReport> {
        let install = self.detect();
        let mut warnings: Vec<String> = Vec::new();
        let rel_files: Vec<&CapturedFile> = files
            .iter()
            .filter(|file| file.path.starts_with(b"codex/"))
            .collect();
        let known = rel_files.iter().any(|file| codex_format_known(&file.bytes));
        if install.is_none() {
            warnings.push(
                "Codex is not installed on this machine; its session files were imported anyway"
                    .to_owned(),
            );
        }
        if !known {
            warnings.push("Codex session format not recognised; files copied untouched".to_owned());
        } else if let Some(version) = install.as_ref().and_then(|i| i.version.as_deref())
            && !AgentKind::Codex.version_known(version)
        {
            warnings.push(format!(
                "untested Codex version {version}; session paths were rewritten"
            ));
        }
        let placed = self.placed(files, old_ws, new_ws);
        let mut report = import_into(
            &self.home,
            Path::new("sessions"),
            &placed,
            opts,
            tidepack_store::store::now_ms(),
        )?;
        let mut all_warnings = warnings;
        all_warnings.append(&mut report.warnings);
        report.warnings = all_warnings;
        Ok(report)
    }

    fn preflight(
        &self,
        files: &[CapturedFile],
        old_ws: &[u8],
        new_ws: &Path,
    ) -> Result<Vec<(Vec<u8>, Verdict)>> {
        Ok(verdicts(
            &self.home,
            Path::new("sessions"),
            &self.placed(files, old_ws, new_ws),
        ))
    }

    fn owns_file(&self, id: &str, rel: &[u8]) -> bool {
        rel.ends_with(format!("-{id}.jsonl").as_bytes())
    }

    fn session_format_known(&self, id: &str, group: &SessionFiles) -> bool {
        let Some(rel) = group.files.iter().find(|rel| self.owns_file(id, rel)) else {
            return false;
        };
        match read_session_file(&self.home, &group.root, rel) {
            Ok(Some(bytes)) => codex_format_known(&bytes),
            _ => false,
        }
    }

    fn primary_format_known(&self, id: &str, files: &[&CapturedFile]) -> bool {
        let suffix = format!("-{id}.jsonl");
        files
            .iter()
            .any(|file| file.path.ends_with(suffix.as_bytes()) && codex_format_known(&file.bytes))
    }

    fn resume_command(&self, session_id: &str) -> Vec<String> {
        vec![
            self.program.clone(),
            "resume".to_owned(),
            session_id.to_owned(),
        ]
    }
}
