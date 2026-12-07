//! The Claude Code adapter. Sessions live in
//! `<home>/projects/<encoded workspace path>/`, one `<session id>.jsonl`
//! per conversation plus `<session id>/` folders and `memory/`.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::{
    AgentInstall, AgentKind, CapturedFile, ImportOpts, ImportReport, Result, SessionAdapter,
    SessionFiles, detect, import_into, read_session_file, rel_string, walk_files,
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

    fn group(&self, folder: &Path) -> Result<SessionFiles> {
        let files = walk_files(folder)?;
        let mut session_ids: Vec<String> = Vec::new();
        for rel in &files {
            if !rel.contains(&b'/')
                && rel.ends_with(b".jsonl")
                && let Some(stem) = rel_string(rel).strip_suffix(".jsonl")
                && !session_ids.iter().any(|id| id == stem)
            {
                session_ids.push(stem.to_owned());
            }
        }
        session_ids.sort();
        Ok(SessionFiles {
            agent: AgentKind::Claude,
            root: folder.to_path_buf(),
            files,
            session_ids,
        })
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
    match (fs::canonicalize(recorded), fs::canonicalize(workspace)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Whether any of the first 50 lines of `file` records `workspace` as cwd.
fn records_workspace(file: &Path, workspace: &Path) -> bool {
    let Ok(bytes) = fs::read(file) else {
        return false;
    };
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

    fn detect(&self) -> Option<AgentInstall> {
        detect(AgentKind::Claude, &self.home, &self.program)
    }

    fn discover(&self, workspace: &Path) -> Result<Vec<SessionFiles>> {
        let mut groups = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let direct = self.project_folder(workspace);
        if direct.is_dir() {
            seen.insert(direct.clone());
            groups.push(self.group(&direct)?);
        }
        // Long path encodings may differ in newer versions: also find
        // project folders whose transcripts record this workspace.
        let projects = self.projects();
        if let Ok(entries) = fs::read_dir(&projects) {
            let mut folders: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok().map(|e| e.path()))
                .filter(|path| path.is_dir())
                .collect();
            folders.sort();
            for folder in folders {
                if seen.contains(&folder) {
                    continue;
                }
                let mut transcripts: Vec<PathBuf> = match fs::read_dir(&folder) {
                    Ok(entries) => entries
                        .filter_map(|entry| entry.ok().map(|e| e.path()))
                        .filter(|path| {
                            path.extension().is_some_and(|ext| ext == "jsonl") && path.is_file()
                        })
                        .collect(),
                    Err(_) => continue,
                };
                transcripts.sort();
                if transcripts
                    .iter()
                    .any(|file| records_workspace(file, workspace))
                {
                    seen.insert(folder.clone());
                    groups.push(self.group(&folder)?);
                }
            }
        }
        Ok(groups)
    }

    fn export(&self, files: &SessionFiles) -> Result<Vec<CapturedFile>> {
        let mut out = Vec::new();
        for rel in &files.files {
            if let Some(bytes) = read_session_file(&files.root, rel)? {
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
        let new_bytes: Vec<u8> = new_ws.as_os_str().as_encoded_bytes().to_vec();
        let mut placed: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(rel_files.len());
        for file in &rel_files {
            let rel = &file.path[b"claude/".len()..];
            let bytes = if known {
                rewrite_claude(&file.bytes, old_ws, &new_bytes)
            } else {
                file.bytes.clone()
            };
            placed.push((rel.to_vec(), bytes));
        }
        let target = self.project_folder(new_ws);
        let mut report = import_into(&target, &placed, opts, tidepack_store::store::now_ms())?;
        let mut all_warnings = warnings;
        all_warnings.append(&mut report.warnings);
        report.warnings = all_warnings;
        Ok(report)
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
