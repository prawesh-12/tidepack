//! The Claude Code adapter. Sessions live in
//! `<home>/projects/<encoded workspace path>/`, one `<session id>.jsonl`
//! per conversation plus `<session id>/` folders and `memory/`.

use std::path::{Path, PathBuf};

use super::{
    AgentInstall, AgentKind, CapturedFile, ImportOpts, ImportReport, Result, SessionAdapter,
    SessionFiles, Verdict, detect, import_into, read_session_file, rel_string, verdicts,
    walk_files,
};
use crate::rewrite::{claude_format_known, rewrite_claude};

/// Claude Code's adapter, rooted at its config home.
#[derive(Debug, Clone)]
pub struct ClaudeAdapter {
    home: PathBuf,
    program: String,
}

impl ClaudeAdapter {
    pub fn new(home: PathBuf) -> Self {
        Self::with_program(home, "claude")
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

    fn projects(&self) -> PathBuf {
        self.home.join("projects")
    }

    fn project_folder(&self, workspace: &Path) -> PathBuf {
        self.projects().join(encode_workspace_path(workspace))
    }

    fn group(&self, folder: &Path, workspace: &Path) -> Result<SessionFiles> {
        let files = walk_files(&self.home, folder)?;
        // The encoded folder name is lossy (two workspaces can share
        // it), so a primary session file belongs to this group only
        // when its own records corroborate the workspace — or carry
        // no cwd metadata at all (unknown shapes stay, opaque).
        let mut primary_stems: Vec<String> = Vec::new();
        let mut session_ids: Vec<String> = Vec::new();
        let mut kept: Vec<Vec<u8>> = Vec::new();
        for rel in &files {
            let text = rel_string(rel);
            if !text.contains('/')
                && let Some(stem) = text.strip_suffix(".jsonl")
            {
                primary_stems.push(stem.to_owned());
                let corroborated = match read_session_file(&self.home, folder, rel)? {
                    Some(bytes) => records_workspace(&bytes, workspace) || !has_any_cwd(&bytes),
                    None => true,
                };
                if corroborated {
                    session_ids.push(stem.to_owned());
                    kept.push(rel.clone());
                }
            }
        }
        for rel in &files {
            if kept.contains(rel) {
                continue;
            }
            let text = rel_string(rel);
            if !text.contains('/') {
                // Top-level primaries were decided above; other
                // top-level files (notes, indexes) stay as extras.
                if !text.ends_with(".jsonl") {
                    kept.push(rel.clone());
                }
                continue;
            }
            let first = text.split('/').next().unwrap_or_default();
            // Support files of included sessions and non-session
            // extras (memory/ and friends) stay; everything under an
            // excluded session's stem goes with its session.
            let keep = session_ids.iter().any(|id| id == first)
                || !primary_stems.iter().any(|id| id == first);
            if keep {
                kept.push(rel.clone());
            }
        }
        session_ids.sort();
        session_ids.dedup();
        kept.sort();
        Ok(SessionFiles {
            agent: AgentKind::Claude,
            root: folder.to_path_buf(),
            files: kept,
            session_ids,
        })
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
        for file in files
            .iter()
            .filter(|file| file.path.starts_with(b"claude/"))
        {
            let rel = &file.path[b"claude/".len()..];
            let bytes = if file.path.ends_with(b".jsonl") && claude_format_known(&file.bytes) {
                rewrite_claude(&file.bytes, old_ws, &new_bytes)
            } else {
                file.bytes.clone()
            };
            placed.push((rel.to_vec(), bytes));
        }
        placed
    }
}

/// The workspace path with every byte that is not ASCII alphanumeric
/// replaced by `-` (`/home/u/work` becomes `-home-u-work`).
pub fn encode_workspace_path(workspace: &Path) -> String {
    workspace
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() {
                *byte as char
            } else {
                '-'
            }
        })
        .collect()
}

/// Whether a recorded cwd and a workspace path name the same
/// folder. String equality first; otherwise both sides are
/// canonicalized, so a symlinked spelling (`/var/...` vs
/// `/private/var/...` on macOS) still matches.
pub(crate) fn same_workspace(recorded: &str, workspace: &Path) -> bool {
    if recorded == workspace.to_string_lossy() {
        return true;
    }
    match (
        std::fs::canonicalize(recorded),
        std::fs::canonicalize(workspace),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Whether any of the first 50 lines records a cwd at all.
fn has_any_cwd(bytes: &[u8]) -> bool {
    bytes.split(|byte| *byte == b'\n').take(50).any(|line| {
        serde_json::from_slice::<serde_json::Value>(line)
            .is_ok_and(|value| value.get("cwd").is_some_and(|v| v.is_string()))
    })
}

/// Whether any of the first 50 lines records `workspace` as cwd.
fn records_workspace(bytes: &[u8], workspace: &Path) -> bool {
    for line in bytes.split(|byte| *byte == b'\n').take(50) {
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(line)
            && let Some(cwd) = value.get("cwd").and_then(|v| v.as_str())
            && same_workspace(cwd, workspace)
        {
            return true;
        }
    }
    false
}

impl SessionAdapter for ClaudeAdapter {
    fn agent(&self) -> AgentKind {
        AgentKind::Claude
    }

    fn program_name(&self) -> &str {
        &self.program
    }

    fn detect(&self) -> Option<AgentInstall> {
        detect(AgentKind::Claude, &self.home, &self.program)
    }

    fn discover(&self, workspace: &Path) -> Result<Vec<SessionFiles>> {
        let mut groups = Vec::new();
        let direct = self.project_folder(workspace);
        let projects = self.projects();
        for (name, kind) in super::child_names(&self.home, &projects)? {
            if kind != rustix::fs::FileType::Directory {
                continue;
            }
            let folder = projects.join(super::os_str(&name));
            if folder == direct {
                groups.push(self.group(&folder, workspace)?);
                continue;
            }
            for (file, kind) in super::child_names(&self.home, &folder)? {
                if kind == rustix::fs::FileType::RegularFile
                    && file.ends_with(b".jsonl")
                    && let Some(bytes) = read_session_file(&self.home, &folder, &file)?
                    && records_workspace(&bytes, workspace)
                {
                    groups.push(self.group(&folder, workspace)?);
                    break;
                }
            }
        }
        Ok(groups)
    }

    fn export(&self, files: &SessionFiles) -> Result<Vec<CapturedFile>> {
        let mut out = Vec::new();
        for rel in &files.files {
            if let Some(bytes) = read_session_file(&self.home, &files.root, rel)? {
                out.push(CapturedFile {
                    path: [b"claude/".as_slice(), rel].concat(),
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
            .filter(|file| file.path.starts_with(b"claude/"))
            .collect();
        let known = rel_files
            .iter()
            .any(|file| file.path.ends_with(b".jsonl") && claude_format_known(&file.bytes));
        if install.is_none() {
            warnings.push(
                "Claude Code is not installed on this machine; its session files were imported anyway"
                    .to_owned(),
            );
        }
        if !known {
            warnings.push(
                "Claude Code session format not recognised; files copied untouched".to_owned(),
            );
        } else if let Some(version) = install.as_ref().and_then(|i| i.version.as_deref())
            && !AgentKind::Claude.version_known(version)
        {
            warnings.push(format!(
                "untested Claude Code version {version}; session paths were rewritten"
            ));
        }
        let placed = self.placed(files, old_ws, new_ws);
        let subdir = Path::new("projects").join(encode_workspace_path(new_ws));
        let mut report = import_into(
            &self.home,
            &subdir,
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
        let subdir = Path::new("projects").join(encode_workspace_path(new_ws));
        Ok(verdicts(
            &self.home,
            &subdir,
            &self.placed(files, old_ws, new_ws),
        ))
    }

    fn owns_file(&self, id: &str, rel: &[u8]) -> bool {
        let text = rel_string(rel);
        text == format!("{id}.jsonl") || text.starts_with(&format!("{id}/"))
    }

    fn session_format_known(&self, id: &str, group: &SessionFiles) -> bool {
        let rel = format!("{id}.jsonl");
        match read_session_file(&self.home, &group.root, rel.as_bytes()) {
            Ok(Some(bytes)) => claude_format_known(&bytes),
            _ => false,
        }
    }

    fn primary_format_known(&self, id: &str, files: &[&CapturedFile]) -> bool {
        let wanted = format!("claude/{id}.jsonl");
        files
            .iter()
            .any(|file| file.path == wanted.as_bytes() && claude_format_known(&file.bytes))
    }

    fn resume_command(&self, session_id: &str) -> Vec<String> {
        vec![
            self.program.clone(),
            "--resume".to_owned(),
            session_id.to_owned(),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_encode_table() {
        let rows: &[(&str, &str)] = &[
            ("/home/u/work", "-home-u-work"),
            ("/home/u/Each_day_work", "-home-u-Each-day-work"),
            (
                "/Users/Alice/My.code/shop-api",
                "-Users-Alice-My-code-shop-api",
            ),
            ("/home/u/with space", "-home-u-with-space"),
            ("/home/u/a+b=c", "-home-u-a-b-c"),
            ("/home/u/café", "-home-u-caf--"),
            ("/", "-"),
        ];
        for (path, expected) in rows {
            assert_eq!(encode_workspace_path(Path::new(path)), *expected, "{path}");
        }
        let long = format!("/{}", "a".repeat(300));
        assert_eq!(encode_workspace_path(Path::new(&long)).len(), 301);
    }
}
