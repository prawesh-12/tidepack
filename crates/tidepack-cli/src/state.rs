//! Private on-machine JSON records (see docs/formats/local-state.md):
//! plain versioned files under the state directory, written by temp
//! file and rename, read with the envelope checked before anything is
//! acted on.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tidepack_core::Paths;
use tidepack_store::RepoId;
use tidepack_store::dirs::{DIR_MODE, FILE_MODE, fsync_dir};

use crate::exit::Hinted;

const MAX_RECORD_BYTES: u64 = 1_000_000;

fn state_error(path: &Path, reason: &str) -> anyhow::Error {
    Hinted::error(
        format!("cannot read local state {}: {reason}", path.display()),
        "fix or remove that file; a pairing can be made again with `tidepack pair`",
    )
}

/// The one pairing record shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairingFile {
    pub v: u32,
    pub kind: String,
    pub repo_id: String,
    pub machine_id: String,
    pub name: String,
    pub url: String,
    pub recipient: String,
    pub key_id: String,
    pub stage: String,
    pub verified_at_ms: u64,
    pub keys_before: Vec<String>,
}

impl PairingFile {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo_id: &RepoId,
        machine_id: &str,
        name: &str,
        url: &str,
        recipient: &str,
        stage: &str,
        key_id: &str,
        verified_at_ms: u64,
        keys_before: Vec<String>,
    ) -> Self {
        Self {
            v: 1,
            kind: "pairing".to_string(),
            repo_id: repo_id.to_string(),
            machine_id: machine_id.to_string(),
            name: name.to_string(),
            url: url.to_string(),
            recipient: recipient.to_string(),
            key_id: key_id.to_string(),
            stage: stage.to_string(),
            verified_at_ms,
            keys_before,
        }
    }
}

pub fn pairing_path(state_dir: &Path, repo_id: &RepoId, name: &str) -> PathBuf {
    state_dir
        .join("pairings")
        .join(repo_id.to_string())
        .join(format!("{name}.json"))
}

pub fn read_pairing(
    paths: &Paths,
    repo_id: &RepoId,
    machine_id: &str,
    name: &str,
) -> Result<Option<PairingFile>> {
    let path = pairing_path(paths.state_dir(), repo_id, name);
    let Some(file) = read_json::<PairingFile>(&path)? else {
        return Ok(None);
    };
    if file.v != 1 {
        return Err(state_error(
            &path,
            &format!("unknown version {} (expected 1)", file.v),
        ));
    }
    if file.kind != "pairing" {
        return Err(state_error(
            &path,
            &format!("wrong kind {:?} (expected \"pairing\")", file.kind),
        ));
    }
    if file.repo_id != repo_id.to_string() {
        return Err(state_error(
            &path,
            &format!("for repository {}, not {repo_id}", file.repo_id),
        ));
    }
    if file.machine_id != machine_id {
        return Err(state_error(
            &path,
            &format!("for machine {}, not this machine", file.machine_id),
        ));
    }
    Ok(Some(file))
}

pub fn write_pairing_durable(path: &Path, file: &PairingFile) -> Result<()> {
    write_json(path, file, true)
}

/// Temp file plus rename without fsync, for records a later hook
/// observation may overwrite freely.
#[expect(
    dead_code,
    reason = "hook-health writes use the fast path when they land"
)]
pub fn write_fast<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_json(path, value, false)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(state_error(path, &error.to_string())),
    };
    if meta.file_type().is_symlink() {
        return Err(state_error(path, "it is a symlink"));
    }
    if !meta.is_file() {
        return Err(state_error(path, "it is not a regular file"));
    }
    let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("cannot read {}", path.display()))?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(state_error(path, "file is too large"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| state_error(path, &error.to_string()))
}

fn write_json<T: Serialize>(path: &Path, value: &T, durable: bool) -> Result<()> {
    let dir = path.parent().ok_or_else(|| {
        Hinted::error(
            format!("local state path {} has no folder", path.display()),
            "check the state directory setting",
        )
    })?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(DIR_MODE)
        .create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;
    if fs::symlink_metadata(dir)?.file_type().is_symlink() {
        return Err(state_error(path, "its folder is a symlink"));
    }
    let bytes = serde_json::to_vec(value)?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let mut temp = None;
    let mut last_error = None;
    for attempt in 0..8u32 {
        let candidate = dir.join(format!(".tmp-{}-{stamp}-{attempt}", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(&candidate)
        {
            Ok(file) => {
                temp = Some((candidate, file));
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
            }
            Err(error) => return Err(error.into()),
        }
    }
    let (temp, mut file) = temp.ok_or_else(|| {
        last_error
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow::anyhow!("cannot create a temporary state file"))
    })?;
    let written = (|| -> Result<()> {
        file.write_all(&bytes)?;
        if durable {
            file.sync_all()?;
        }
        drop(file);
        fs::rename(&temp, path)?;
        if durable {
            fsync_dir(dir)?;
        }
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use tidepack_testkit::TestEnv;

    use super::*;

    fn sample(env: &TestEnv) -> (RepoId, PairingFile) {
        let repo = RepoId::from_bytes([3; 16]);
        let file = PairingFile::new(
            &repo,
            "machine-a",
            "devbox",
            "ssh://devbox",
            "age1pq1sample",
            "complete",
            "3e5a0c71b29d4f68",
            42,
            vec!["aaaa".to_string()],
        );
        let _ = env;
        (repo, file)
    }

    #[test]
    fn local_state_envelope() {
        let env = TestEnv::new();
        let (repo, file) = sample(&env);
        let path = pairing_path(env.paths().state_dir(), &repo, "devbox");

        // Missing is None, and a written record round trips with modes.
        assert!(
            read_pairing(&env.paths(), &repo, "machine-a", "devbox")
                .unwrap()
                .is_none()
        );
        write_pairing_durable(&path, &file).unwrap();
        let back = read_pairing(&env.paths(), &repo, "machine-a", "devbox")
            .unwrap()
            .unwrap();
        assert_eq!(back, file);
        let dir_mode = fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);

        // Envelope mismatches are refused, naming the file.
        let raw = fs::read_to_string(&path).unwrap();
        let rows: Vec<(String, &str)> = {
            let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
            let mut cases = Vec::new();
            let mut v2 = value.clone();
            v2["v"] = serde_json::json!(2);
            cases.push((v2.to_string(), "version"));
            let mut wrong_kind = value.clone();
            wrong_kind["kind"] = serde_json::json!("operation");
            cases.push((wrong_kind.to_string(), "kind"));
            let mut wrong_repo = value.clone();
            wrong_repo["repo_id"] = serde_json::json!("0".repeat(32));
            cases.push((wrong_repo.to_string(), "repository"));
            let mut wrong_machine = value.clone();
            wrong_machine["machine_id"] = serde_json::json!("machine-b");
            cases.push((wrong_machine.to_string(), "machine"));
            cases
        };
        for (contents, needle) in rows {
            fs::write(&path, contents).unwrap();
            let error = read_pairing(&env.paths(), &repo, "machine-a", "devbox").unwrap_err();
            let shown = format!("{error}");
            assert!(shown.contains("pairings"), "{shown}");
            assert!(shown.contains(needle), "{needle}: {shown}");
        }

        // Truncated JSON is refused the same way.
        fs::write(&path, "{").unwrap();
        let error = read_pairing(&env.paths(), &repo, "machine-a", "devbox").unwrap_err();
        assert!(format!("{error}").contains("pairings"), "{error}");

        // A symlink in place of the file is refused; its target is untouched.
        let target = env.root().join("elsewhere.json");
        fs::write(&target, &raw).unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        let error = read_pairing(&env.paths(), &repo, "machine-a", "devbox").unwrap_err();
        assert!(format!("{error}").contains("symlink"), "{error}");
        assert_eq!(fs::read_to_string(&target).unwrap(), raw);
    }
}
