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

struct EnvelopeExpect<'a> {
    kind: &'a str,
    repo_id: &'a RepoId,
    machine_id: &'a str,
}

fn check_envelope(
    path: &Path,
    v: u32,
    kind: &str,
    record_repo: &str,
    record_machine: &str,
    expected: &EnvelopeExpect<'_>,
) -> Result<()> {
    let expected_kind = expected.kind;
    let repo_id = expected.repo_id;
    let machine_id = expected.machine_id;
    if v != 1 {
        return Err(state_error(
            path,
            &format!("unknown version {v} (expected 1)"),
        ));
    }
    if kind != expected_kind {
        return Err(state_error(
            path,
            &format!("wrong kind {kind:?} (expected {expected_kind:?})"),
        ));
    }
    if record_repo != repo_id.to_string() {
        return Err(state_error(
            path,
            &format!("for repository {record_repo}, not {repo_id}"),
        ));
    }
    if record_machine != machine_id {
        return Err(state_error(
            path,
            &format!("for machine {record_machine}, not this machine"),
        ));
    }
    Ok(())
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
    check_envelope(
        &path,
        file.v,
        &file.kind,
        &file.repo_id,
        &file.machine_id,
        &EnvelopeExpect {
            kind: "pairing",
            repo_id,
            machine_id,
        },
    )?;
    Ok(Some(file))
}

pub fn write_pairing_durable(path: &Path, file: &PairingFile) -> Result<()> {
    write_json(path, file, true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Send,
    Receive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Stage {
    Prepared,
    Sending,
    OutcomeUnknown,
    Released,
    Claiming,
    Claimed,
    Restored,
    Imported,
    Aborted,
    Expired,
}

impl Stage {
    fn can_move_to(self, next: Stage) -> bool {
        use Stage::*;
        self == next
            || matches!(
                (self, next),
                (Prepared, Sending | Expired | Aborted)
                    | (Sending, Released | OutcomeUnknown | Aborted)
                    | (OutcomeUnknown, Released | Aborted)
                    | (Claiming, Claimed | Aborted)
                    | (Claimed, Restored | Aborted)
                    | (Restored, Imported | Aborted)
            )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ExpectRecord {
    Absent,
    At {
        version: u64,
        fence: u64,
        snapshot: String,
        owner: Option<String>,
    },
}

impl ExpectRecord {
    pub fn from_transport(expect: &tidepack_transport::RemoteExpect) -> Self {
        match expect {
            tidepack_transport::RemoteExpect::Absent => Self::Absent,
            tidepack_transport::RemoteExpect::At {
                version,
                fence,
                snapshot,
                owner,
            } => Self::At {
                version: *version,
                fence: *fence,
                snapshot: snapshot.to_string(),
                owner: owner.clone(),
            },
        }
    }

    pub fn to_transport(&self) -> Result<tidepack_transport::RemoteExpect> {
        Ok(match self {
            Self::Absent => tidepack_transport::RemoteExpect::Absent,
            Self::At {
                version,
                fence,
                snapshot,
                owner,
            } => tidepack_transport::RemoteExpect::At {
                version: *version,
                fence: *fence,
                snapshot: snapshot
                    .parse()
                    .context("operation record holds a bad snapshot id")?,
                owner: owner.clone(),
            },
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub agent: String,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Achieved {
    pub version: u64,
    pub fence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutPath {
    pub path: String,
    pub path_b64: String,
}

impl CheckoutPath {
    pub fn from_bytes(bytes: &[u8]) -> Self {
        use data_encoding::BASE64;
        Self {
            path: crate::output::path(bytes),
            path_b64: BASE64.encode(bytes),
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        use data_encoding::BASE64;
        BASE64.decode(self.path_b64.as_bytes()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationFile {
    pub v: u32,
    pub kind: String,
    pub repo_id: String,
    pub machine_id: String,
    pub id: String,
    pub direction: Direction,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub stage: Stage,
    pub ref_name: String,
    pub snapshot: String,
    pub checkout: CheckoutPath,
    pub session: Option<SessionRecord>,
    pub remote_name: String,
    pub remote_url: String,
    pub key_ids: Vec<String>,
    pub expected: ExpectRecord,
    pub achieved: Option<Achieved>,
    pub saved_ref: Option<String>,
    pub reason: Option<String>,
}

pub fn operation_path(state_dir: &Path, repo_id: &RepoId, op_id: &str) -> PathBuf {
    state_dir
        .join("operations")
        .join(repo_id.to_string())
        .join(format!("{op_id}.json"))
}

pub fn new_operation_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
    Ok(hex::encode(bytes))
}

pub fn read_operation(
    paths: &Paths,
    repo_id: &RepoId,
    machine_id: &str,
    op_id: &str,
) -> Result<Option<OperationFile>> {
    let path = operation_path(paths.state_dir(), repo_id, op_id);
    let Some(file) = read_json::<OperationFile>(&path)? else {
        return Ok(None);
    };
    check_envelope(
        &path,
        file.v,
        &file.kind,
        &file.repo_id,
        &file.machine_id,
        &EnvelopeExpect {
            kind: "operation",
            repo_id,
            machine_id,
        },
    )?;
    if file.id != op_id {
        return Err(state_error(&path, "its id does not match its file name"));
    }
    Ok(Some(file))
}

pub fn write_operation_durable(path: &Path, file: &OperationFile) -> Result<()> {
    if let Some(existing) = read_json::<OperationFile>(path)? {
        let allowed = existing.stage.can_move_to(file.stage);
        debug_assert!(allowed, "illegal operation stage transition");
        if !allowed {
            return Err(Hinted::error(
                format!(
                    "operation {} cannot move from {:?} to {:?}",
                    file.id, existing.stage, file.stage
                ),
                "inspect it with `tidepack operation show`; nothing was changed",
            ));
        }
    } else if !matches!(file.stage, Stage::Prepared | Stage::Claiming) {
        return Err(Hinted::error(
            format!("operation {} cannot start at {:?}", file.id, file.stage),
            "inspect it with `tidepack operation show`; nothing was changed",
        ));
    }
    write_json(path, file, true)
}

/// Serialise apply and recovery for one repository. Lock order:
/// this lock first, then any store lock; never held across a prompt
/// by callers that prompt before locking the store.
pub fn operation_lock(paths: &Paths, repo_id: &RepoId) -> Result<tidepack_store::StoreLock> {
    let dir = paths
        .state_dir()
        .join("operations")
        .join(repo_id.to_string());
    ensure_dir(&dir)?;
    tidepack_store::StoreLock::acquire(&dir.join(".lock"), tidepack_store::lock::LOCK_TIMEOUT)
        .context("cannot lock operations for this repository")
}

/// Drop terminal records older than 30 days for one repository.
pub fn prune_operations(paths: &Paths, repo_id: &RepoId, now_ms: u64) {
    let dir = paths
        .state_dir()
        .join("operations")
        .join(repo_id.to_string());
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let stage = value
            .get("stage")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let created = value
            .get("created_at_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or_default();
        let terminal = matches!(stage, "Released" | "Imported" | "Aborted" | "Expired");
        if terminal && now_ms.saturating_sub(created) > 30 * 24 * 60 * 60 * 1000 {
            let _ = fs::remove_file(path);
        }
    }
}

/// Temp file plus rename without fsync, for records a later hook
/// observation may overwrite freely.
pub fn write_fast<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_json(path, value, false)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookEntry {
    pub path_b64: String,
    pub at_ms: u64,
    pub elapsed_ms: u64,
    pub outcome: String,
    pub reason: Option<String>,
    pub snapshot: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookHealthFile {
    pub v: u32,
    pub kind: String,
    pub repo_id: String,
    pub machine_id: String,
    pub entries: Vec<HookEntry>,
}

pub fn hook_health_path(state_dir: &Path, repo_id: &RepoId, agent: &str) -> PathBuf {
    state_dir
        .join("hook-health")
        .join(repo_id.to_string())
        .join(format!("{agent}.json"))
}

pub fn read_hook_health(
    paths: &Paths,
    repo_id: &RepoId,
    machine_id: &str,
    agent: &str,
) -> Result<Option<HookHealthFile>> {
    let path = hook_health_path(paths.state_dir(), repo_id, agent);
    let Some(file) = read_json::<HookHealthFile>(&path)? else {
        return Ok(None);
    };
    check_envelope(
        &path,
        file.v,
        &file.kind,
        &file.repo_id,
        &file.machine_id,
        &EnvelopeExpect {
            kind: "hook_health",
            repo_id,
            machine_id,
        },
    )?;
    Ok(Some(file))
}

/// Record one hook observation: replace this checkout's entry, keep
/// at most the newest 16, write without fsync. Racing hooks may lose
/// one observation; callers ignore failures.
pub fn record_hook_observation(
    paths: &Paths,
    repo_id: &RepoId,
    machine_id: &str,
    agent: &str,
    entry: HookEntry,
) -> Result<()> {
    let path = hook_health_path(paths.state_dir(), repo_id, agent);
    let mut file = match read_hook_health(paths, repo_id, machine_id, agent)? {
        Some(existing) => existing,
        None => HookHealthFile {
            v: 1,
            kind: "hook_health".to_string(),
            repo_id: repo_id.to_string(),
            machine_id: machine_id.to_string(),
            entries: Vec::new(),
        },
    };
    file.entries.retain(|old| old.path_b64 != entry.path_b64);
    file.entries.push(entry);
    file.entries.sort_by_key(|entry| entry.at_ms);
    while file.entries.len() > 16 {
        file.entries.remove(0);
    }
    write_fast(&path, &file)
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

fn ensure_dir(dir: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(DIR_MODE)
        .create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;
    if fs::symlink_metadata(dir)?.file_type().is_symlink() {
        return Err(state_error(dir, "it is a symlink"));
    }
    Ok(())
}

fn write_json<T: Serialize>(path: &Path, value: &T, durable: bool) -> Result<()> {
    let dir = path.parent().ok_or_else(|| {
        Hinted::error(
            format!("local state path {} has no folder", path.display()),
            "check the state directory setting",
        )
    })?;
    ensure_dir(dir)?;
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

        // Hook health: newest entry per checkout replaces the old one,
        // other checkouts coexist, and the file is private.
        let entry = |path_b64: &str, at_ms: u64, outcome: &str| HookEntry {
            path_b64: path_b64.to_string(),
            at_ms,
            elapsed_ms: 12,
            outcome: outcome.to_string(),
            reason: None,
            snapshot: None,
        };
        record_hook_observation(
            &env.paths(),
            &repo,
            "machine-a",
            "claude",
            entry("L3dvcmtzcGFjZXMvYS9icg==", 100, "snapshot"),
        )
        .unwrap();
        record_hook_observation(
            &env.paths(),
            &repo,
            "machine-a",
            "claude",
            entry("L3dvcmtzcGFjZXMvYi9icg==", 200, "skipped"),
        )
        .unwrap();
        record_hook_observation(
            &env.paths(),
            &repo,
            "machine-a",
            "claude",
            entry("L3dvcmtzcGFjZXMvYS9icg==", 300, "no_changes"),
        )
        .unwrap();
        let health = read_hook_health(&env.paths(), &repo, "machine-a", "claude")
            .unwrap()
            .unwrap();
        assert_eq!(health.entries.len(), 2);
        assert_eq!(health.entries[0].outcome, "skipped");
        assert_eq!(health.entries[1].outcome, "no_changes");
        assert_eq!(health.entries[1].at_ms, 300);
        let health_path = hook_health_path(env.paths().state_dir(), &repo, "claude");
        let mode = fs::metadata(&health_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // Another machine's health file is not this machine's evidence.
        assert!(read_hook_health(&env.paths(), &repo, "machine-b", "claude").is_err());
    }
}
