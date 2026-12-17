//! Private on-machine JSON records (see docs/formats/local-state.md):
//! plain versioned files under the state directory, written by temp
//! file and rename, read with the envelope checked before anything is
//! acted on.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tidepack_core::Paths;
use tidepack_store::dirs::{DIR_MODE, FILE_MODE};
use tidepack_store::{CheckoutRow, RepoId};

use crate::exit::Hinted;

const MAX_RECORD_BYTES: u64 = 1_000_000;

fn state_error(path: &Path, reason: &str) -> anyhow::Error {
    state_error_with_hint(
        path,
        reason,
        "fix or remove that file; a pairing can be made again with `tidepack pair`",
    )
}

fn state_error_with_hint(path: &Path, reason: &str, hint: &str) -> anyhow::Error {
    Hinted::error(
        format!("cannot read local state {}: {reason}", path.display()),
        hint.to_string(),
    )
}

const OPERATION_HINT: &str = "keep the damaged record as evidence; inspect it with `tidepack operation show <operation-id>` and reconcile the claim against the authority before deleting or retrying anything — deleting it can cause a second claim or release";

fn operation_error(path: &Path, reason: &str) -> anyhow::Error {
    state_error_with_hint(path, reason, OPERATION_HINT)
}

/// The repair hint for a record category. Operation records are
/// recovery evidence: guidance must never tell the user to delete
/// one, because discovery would then claim the transfer again.
fn category_hint(category: &str) -> &'static str {
    match category {
        "operations" => OPERATION_HINT,
        "pairings" => "fix or remove that file; a pairing can be made again with `tidepack pair`",
        "hook-health" => "hook health is disposable evidence and is rebuilt by later hooks",
        _ => "fix or remove that file",
    }
}

fn categorized_error(category: &str, path: &Path, reason: &str) -> anyhow::Error {
    state_error_with_hint(path, reason, category_hint(category))
}

/// An operation id is exactly 32 lowercase hex characters (16 random
/// bytes). Anything else is refused before a path is built from it.
pub fn valid_operation_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn is_lower_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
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
    /// The explicit `--remote-bin` chosen at enrollment (`None` =
    /// the default `tidepack`). Bound into the fingerprint reviewed
    /// transfers verify against, so verification and transfer must
    /// run the same executable the user enrolled with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_bin: Option<String>,
    /// Prepared wrap bound at intent: final `<id>.age` name and full
    /// content digest of the staged bytes. Absent on records written
    /// before enrollment bound the exact wrap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_digest: Option<String>,
}

impl PairingFile {
    #[expect(
        clippy::too_many_arguments,
        reason = "one argument per required record field"
    )]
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
            remote_bin: None,
            pending_name: None,
            pending_digest: None,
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
    hint: &'a str,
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
    if v != 1 && !((v == 2 || v == 3) && expected_kind == "operation") {
        return Err(state_error_with_hint(
            path,
            &format!("unknown version {v} (expected 1)"),
            expected.hint,
        ));
    }
    if kind != expected_kind {
        return Err(state_error_with_hint(
            path,
            &format!("wrong kind {kind:?} (expected {expected_kind:?})"),
            expected.hint,
        ));
    }
    if record_repo != repo_id.to_string() {
        return Err(state_error_with_hint(
            path,
            &format!("for repository {record_repo}, not {repo_id}"),
            expected.hint,
        ));
    }
    if record_machine != machine_id {
        return Err(state_error_with_hint(
            path,
            &format!("for machine {record_machine}, not this machine"),
            expected.hint,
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
    let Some(file) =
        read_record::<PairingFile>(paths, "pairings", repo_id, &format!("{name}.json"))?
    else {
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
            hint: "fix or remove that file; a pairing can be made again with `tidepack pair`",
        },
    )?;
    Ok(Some(file))
}

/// Every pairing record for one repository. An unreadable record
/// is an error: callers that sweep staged wraps must never delete
/// a wrap an intent they could not read may reference.
pub fn list_pairings(
    paths: &Paths,
    repo_id: &RepoId,
    machine_id: &str,
) -> Result<Vec<PairingFile>> {
    let mut names: Vec<String> = Vec::new();
    for name in list_record_names(paths, "pairings", repo_id)? {
        if let Some(stem) = name.strip_suffix(".json") {
            names.push(stem.to_owned());
        }
    }
    names.sort();
    let mut records = Vec::new();
    for name in names {
        if let Some(record) = read_pairing(paths, repo_id, machine_id, &name)? {
            records.push(record);
        }
    }
    Ok(records)
}

pub fn write_pairing_durable(
    paths: &Paths,
    repo_id: &RepoId,
    name: &str,
    file: &PairingFile,
) -> Result<()> {
    write_record(
        paths,
        "pairings",
        repo_id,
        &format!("{name}.json"),
        file,
        true,
    )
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

/// How an observed authority tuple stands against a reviewed
/// expectation: the exact successor (expected version + 1, fence + 1,
/// successor owner, record snapshot), the expectation itself
/// unchanged, or anything else. The one implementation every
/// reconciliation and claim-continuation path shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectStanding {
    Successor,
    Expected,
    Other,
}

impl ExpectRecord {
    pub fn standing(
        &self,
        record_snapshot: &str,
        successor_owner: Option<Option<&str>>,
        version: u64,
        fence: u64,
        snapshot: &str,
        owner: Option<&str>,
    ) -> ExpectStanding {
        match self {
            ExpectRecord::Absent => {
                if version == 1
                    && fence == 1
                    && snapshot == record_snapshot
                    && Some(owner) == successor_owner
                {
                    ExpectStanding::Successor
                } else {
                    ExpectStanding::Other
                }
            }
            ExpectRecord::At {
                version: expected_version,
                fence: expected_fence,
                snapshot: expected_snapshot,
                owner: expected_owner,
            } => {
                if snapshot != expected_snapshot {
                    return ExpectStanding::Other;
                }
                if version == expected_version + 1
                    && fence == expected_fence + 1
                    && Some(owner) == successor_owner
                {
                    ExpectStanding::Successor
                } else if version == *expected_version
                    && fence == *expected_fence
                    && owner == expected_owner.as_deref()
                {
                    ExpectStanding::Expected
                } else {
                    ExpectStanding::Other
                }
            }
        }
    }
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
    /// Digest of the reviewed scan/agent/route policy for guided
    /// sends (record version 2). Absent on version 1 records and on
    /// receive records, which carry no reviewed send policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_digest: Option<String>,
    /// Fingerprint of the pairing binding reviewed at prepare
    /// (send v3): whether the destination was paired, and if so the
    /// key id, recipient, endpoint and enrollment executable.
    /// Apply recomputes it from current state; a vanished or
    /// changed pairing record refuses instead of silently becoming
    /// an unpaired transfer. Absent on v1/v2 and receive records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_fingerprint: Option<String>,
    /// Destination baseline for receive records (version 2): what the
    /// folder matched when it was saved, so a later retry can verify
    /// late edits instead of re-deriving proof from moved refs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<BaselineRecord>,
    pub expected: ExpectRecord,
    pub achieved: Option<Achieved>,
    pub saved_ref: Option<String>,
    pub reason: Option<String>,
}

/// The destination baseline a receive record binds (version 2):
/// the saved snapshot the folder matched (`None` for a new/empty
/// target), the folder's directory identity, and its checkout row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineRecord {
    pub snapshot: Option<String>,
    pub root_id: Option<(u64, u64)>,
    pub row: Option<BaselineRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineRow {
    pub path_b64: String,
    pub ref_name: String,
    pub created_at: u64,
}

impl From<&CheckoutRow> for BaselineRow {
    fn from(row: &CheckoutRow) -> Self {
        use data_encoding::BASE64;
        Self {
            path_b64: BASE64.encode(&row.path),
            ref_name: row.ref_name.as_str().to_owned(),
            created_at: row.created_at,
        }
    }
}

impl BaselineRow {
    pub fn checkout_row(&self) -> Option<CheckoutRow> {
        use data_encoding::BASE64;
        Some(CheckoutRow {
            path: BASE64.decode(self.path_b64.as_bytes()).ok()?,
            ref_name: tidepack_core::RefName::parse(&self.ref_name).ok()?,
            created_at: self.created_at,
        })
    }
}

/// Every operation record for one repository, newest last by file
/// name. An unreadable record is an error naming it, never a silent
/// skip: a caller deciding "no unfinished work exists" must not base
/// that on evidence it could not read (a damaged Claimed receipt
/// would otherwise invite a second ownership claim).
pub fn list_operations(
    paths: &Paths,
    repo_id: &RepoId,
    machine_id: &str,
) -> Result<Vec<OperationFile>> {
    let mut ids: Vec<String> = Vec::new();
    for name in list_record_names(paths, "operations", repo_id)? {
        if let Some(id) = name.strip_suffix(".json")
            && valid_operation_id(id)
        {
            ids.push(id.to_owned());
        }
    }
    ids.sort();
    let mut records = Vec::new();
    for id in ids {
        match read_operation(paths, repo_id, machine_id, &id)? {
            Some(record) => records.push(record),
            None => {
                return Err(operation_error(
                    &operation_path(paths.state_dir(), repo_id, &id),
                    "the record vanished while it was being listed",
                ));
            }
        }
    }
    Ok(records)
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
    if !valid_operation_id(op_id) {
        return Err(operation_error(
            &paths.state_dir().join("operations"),
            &format!("malformed operation id {op_id:?}"),
        ));
    }
    let path = operation_path(paths.state_dir(), repo_id, op_id);
    let Some(file) =
        read_record::<OperationFile>(paths, "operations", repo_id, &format!("{op_id}.json"))?
    else {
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
            hint: OPERATION_HINT,
        },
    )?;
    if file.id != op_id {
        return Err(operation_error(
            &path,
            "its id does not match its file name",
        ));
    }
    validate_operation_file(&path, &file)?;
    Ok(Some(file))
}

/// Semantic checks beyond the envelope: a record that parses but
/// cannot mean anything (stage/direction mismatch, unknown reason,
/// malformed selection, side-ref guided send, corrupt encodings)
/// is refused by name here, at the one choke point every reader
/// (apply, show, refresh, discovery) passes through.
fn validate_operation_file(path: &Path, file: &OperationFile) -> Result<()> {
    let bad = |reason: String| operation_error(path, &reason);
    if !is_lower_hex(&file.id, 32) {
        return Err(bad(format!("bad operation id {:?}", file.id)));
    }
    if !is_lower_hex(&file.snapshot, 64) {
        return Err(bad("bad snapshot id".to_string()));
    }
    // Zero timestamps are corruption; ordering is lifecycle (an
    // expired record legitimately sits in the past) and is checked
    // at use, not here.
    if file.created_at_ms == 0 || file.expires_at_ms == 0 {
        return Err(bad("bad timestamps".to_string()));
    }
    let stage_ok = match file.direction {
        Direction::Send => matches!(
            file.stage,
            Stage::Prepared
                | Stage::Sending
                | Stage::OutcomeUnknown
                | Stage::Released
                | Stage::Aborted
                | Stage::Expired
        ),
        Direction::Receive => matches!(
            file.stage,
            Stage::Claiming
                | Stage::Claimed
                | Stage::Restored
                | Stage::Imported
                | Stage::Aborted
                | Stage::Expired
        ),
    };
    if !stage_ok {
        return Err(bad(format!(
            "{:?} stage {:?} is not a valid combination",
            file.direction, file.stage
        )));
    }
    if let Some(reason) = &file.reason
        && !matches!(
            reason.as_str(),
            "inputs_changed"
                | "expired"
                | "declined"
                | "remote_moved"
                | "scan_blocked"
                | "reply_lost"
                | "conflict"
                | "sessions_skipped"
        )
    {
        return Err(bad(format!("unknown reason {reason:?}")));
    }
    if !file.remote_url.is_empty()
        && tidepack_transport::RemoteUrl::parse(&file.remote_url).is_err()
    {
        return Err(bad("bad remote url".to_string()));
    }
    tidepack_core::RefName::parse(&file.ref_name).map_err(|_| bad("bad ref name".to_string()))?;
    if file.direction == Direction::Send && file.ref_name.contains('@') {
        return Err(bad("guided sends cannot target a side ref".to_string()));
    }
    let checkout_bytes = data_encoding::BASE64
        .decode(file.checkout.path_b64.as_bytes())
        .map_err(|_| bad("bad checkout encoding".to_string()))?;
    if checkout_bytes.is_empty() {
        return Err(bad("empty checkout path".to_string()));
    }
    if let Some(session) = &file.session {
        let kind = tidepack_agents::AgentKind::parse(&session.agent)
            .ok_or_else(|| bad("bad session agent".to_string()))?;
        if tidepack_agents::SessionChoice::new(kind, &session.id).is_none() {
            return Err(bad("bad session id".to_string()));
        }
    }
    match &file.expected {
        ExpectRecord::Absent => {}
        ExpectRecord::At {
            snapshot, owner, ..
        } => {
            if !is_lower_hex(snapshot, 64) {
                return Err(bad("bad expected snapshot".to_string()));
            }
            if let Some(owner) = owner
                && !is_lower_hex(owner, 32)
            {
                return Err(bad("bad expected owner".to_string()));
            }
        }
    }
    if file.key_ids.iter().any(|id| !is_lower_hex(id, 16)) {
        return Err(bad("bad key id".to_string()));
    }
    if let Some(digest) = &file.policy_digest
        && !is_lower_hex(digest, 64)
    {
        return Err(bad("bad policy digest".to_string()));
    }
    if let Some(fingerprint) = &file.pairing_fingerprint
        && !is_lower_hex(fingerprint, 64)
    {
        return Err(bad("bad pairing fingerprint".to_string()));
    }
    // Version 3 send records carry the reviewed pairing fingerprint;
    // receive records stay version 2 (baseline).
    if file.v == 3 && (file.direction != Direction::Send || file.pairing_fingerprint.is_none()) {
        return Err(bad(
            "version 3 requires a send pairing fingerprint".to_string()
        ));
    }
    if let Some(baseline) = &file.baseline {
        if let Some(snapshot) = &baseline.snapshot
            && !is_lower_hex(snapshot, 64)
        {
            return Err(bad("bad baseline snapshot".to_string()));
        }
        if let Some(row) = &baseline.row {
            tidepack_core::RefName::parse(&row.ref_name)
                .map_err(|_| bad("bad baseline row ref".to_string()))?;
            data_encoding::BASE64
                .decode(row.path_b64.as_bytes())
                .map_err(|_| bad("bad baseline row path".to_string()))?;
        }
    }
    Ok(())
}

pub fn write_operation_durable(
    paths: &Paths,
    repo_id: &RepoId,
    op_id: &str,
    file: &OperationFile,
) -> Result<()> {
    if let Some(existing) =
        read_record::<OperationFile>(paths, "operations", repo_id, &format!("{op_id}.json"))?
    {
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
    write_record(
        paths,
        "operations",
        repo_id,
        &format!("{op_id}.json"),
        file,
        true,
    )
}

/// Serialise apply and recovery for one repository. Lock order:
/// this lock first, then any store lock; never held across a prompt
/// by callers that prompt before locking the store.
pub fn operation_lock(paths: &Paths, repo_id: &RepoId) -> Result<tidepack_store::StoreLock> {
    let dir = paths
        .state_dir()
        .join("operations")
        .join(repo_id.to_string());
    let _fd = open_record_dir(paths, "operations", repo_id, true)?;
    tidepack_store::StoreLock::acquire(&dir.join(".lock"), tidepack_store::lock::LOCK_TIMEOUT)
        .context("cannot lock operations for this repository")
}

/// Held by a resume for its whole run. Does not wait: a resume that is
/// still working may need the folder for minutes.
pub fn resume_lock(paths: &Paths, repo_id: &RepoId) -> Result<tidepack_store::StoreLock> {
    let dir = paths
        .state_dir()
        .join("operations")
        .join(repo_id.to_string());
    let _fd = open_record_dir(paths, "operations", repo_id, true)?;
    tidepack_store::StoreLock::acquire(&dir.join(".resume.lock"), Duration::ZERO).map_err(|error| {
        match error {
            tidepack_store::StoreError::StoreBusy { .. } => Hinted::busy(
                "another resume of this workspace is running on this machine",
                "wait for it to finish, then run `tidepack resume` again",
            ),
            other => anyhow::Error::new(other).context("cannot lock resumes for this repository"),
        }
    })
}

/// Serialise pairing enrollment for one repository. Lock order:
/// this lock first, then the store lock; never held across the SSH
/// lookup or the consent prompt.
pub fn pairing_lock(paths: &Paths, repo_id: &RepoId) -> Result<tidepack_store::StoreLock> {
    let dir = paths.state_dir().join("pairings").join(repo_id.to_string());
    let _fd = open_record_dir(paths, "pairings", repo_id, true)?;
    tidepack_store::StoreLock::acquire(&dir.join(".lock"), tidepack_store::lock::LOCK_TIMEOUT)
        .context("cannot lock pairings for this repository")
}

/// Drop terminal records older than 30 days for one repository.
pub fn prune_operations(paths: &Paths, repo_id: &RepoId, now_ms: u64) {
    // Best-effort maintenance: an unreadable listing prunes nothing
    // (strict discovery paths propagate the error instead).
    let Ok(names) = list_record_names(paths, "operations", repo_id) else {
        return;
    };
    for name in names {
        if !name.ends_with(".json") {
            continue;
        }
        let Ok(Some(value)) = read_record::<serde_json::Value>(paths, "operations", repo_id, &name)
        else {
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
            remove_record(paths, "operations", repo_id, &name);
        }
    }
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
    let Some(file) =
        read_record::<HookHealthFile>(paths, "hook-health", repo_id, &format!("{agent}.json"))?
    else {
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
            hint: "fix or remove that file; hook health is disposable evidence and is rebuilt by later hooks",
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
    let mut file = match read_hook_health(paths, repo_id, machine_id, agent) {
        Ok(Some(existing)) => existing,
        Ok(None) => HookHealthFile {
            v: 1,
            kind: "hook_health".to_string(),
            repo_id: repo_id.to_string(),
            machine_id: machine_id.to_string(),
            entries: Vec::new(),
        },
        Err(error) => {
            // Disposable evidence that no longer parses is quarantined
            // (renamed aside, content never logged) and rebuilt fresh.
            // Anything else — a symlink, a foreign version, another
            // machine's record — is never replaced blindly.
            if !health_is_unparseable(paths, repo_id, agent) {
                return Err(error);
            }
            quarantine_hook_health(paths, repo_id, agent)?;
            HookHealthFile {
                v: 1,
                kind: "hook_health".to_string(),
                repo_id: repo_id.to_string(),
                machine_id: machine_id.to_string(),
                entries: Vec::new(),
            }
        }
    };
    file.entries.retain(|old| old.path_b64 != entry.path_b64);
    file.entries.push(entry);
    // Evict by insertion order, not timestamp: a backward clock must
    // never evict the newest write for a checkout.
    while file.entries.len() > 16 {
        file.entries.remove(0);
    }
    write_record(
        paths,
        "hook-health",
        repo_id,
        &format!("{agent}.json"),
        &file,
        false,
    )
}

/// One checkout's undo position: the snapshot `undo` last restored the
/// folder to, and the head that restore left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoEntry {
    pub path_b64: String,
    pub at: String,
    pub head: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UndoFile {
    pub v: u32,
    pub kind: String,
    pub repo_id: String,
    pub machine_id: String,
    pub entries: Vec<UndoEntry>,
}

const UNDO_NAME: &str = "undo.json";

fn read_undo_file(paths: &Paths, repo_id: &RepoId, machine_id: &str) -> Result<Option<UndoFile>> {
    let Some(file) = read_record::<UndoFile>(paths, "undo", repo_id, UNDO_NAME)? else {
        return Ok(None);
    };
    check_envelope(
        &record_display_path(paths, "undo", repo_id, UNDO_NAME),
        file.v,
        &file.kind,
        &file.repo_id,
        &file.machine_id,
        &EnvelopeExpect {
            kind: "undo",
            repo_id,
            machine_id,
            hint: "remove that file; it only records how far `tidepack undo` has gone",
        },
    )?;
    Ok(Some(file))
}

/// The undo position recorded for one checkout. Best effort: a missing
/// or unreadable record is `None`, and `undo` then goes back from the
/// head instead.
pub fn read_undo_point(
    paths: &Paths,
    repo_id: &RepoId,
    machine_id: &str,
    path_b64: &str,
) -> Option<UndoEntry> {
    read_undo_file(paths, repo_id, machine_id)
        .ok()
        .flatten()?
        .entries
        .into_iter()
        .find(|entry| entry.path_b64 == path_b64)
}

/// Record one checkout's undo position: replace its entry, keep at most
/// the newest 16, write without fsync. A record that does not read back
/// cleanly is replaced, since it holds nothing but this position.
pub fn record_undo_point(
    paths: &Paths,
    repo_id: &RepoId,
    machine_id: &str,
    entry: UndoEntry,
) -> Result<()> {
    let mut file = read_undo_file(paths, repo_id, machine_id)
        .ok()
        .flatten()
        .unwrap_or_else(|| UndoFile {
            v: 1,
            kind: "undo".to_string(),
            repo_id: repo_id.to_string(),
            machine_id: machine_id.to_string(),
            entries: Vec::new(),
        });
    file.entries.retain(|old| old.path_b64 != entry.path_b64);
    file.entries.push(entry);
    while file.entries.len() > 16 {
        file.entries.remove(0);
    }
    write_record(paths, "undo", repo_id, UNDO_NAME, &file, false)
}

/// Directory flags for every private-state traversal: no following
/// symlinks at any component below the state root.
const STATE_DIR_FLAGS: rustix::fs::OFlags = rustix::fs::OFlags::RDONLY
    .union(rustix::fs::OFlags::DIRECTORY)
    .union(rustix::fs::OFlags::NOFOLLOW)
    .union(rustix::fs::OFlags::CLOEXEC);

fn record_display_path(paths: &Paths, category: &str, repo_id: &RepoId, name: &str) -> PathBuf {
    paths
        .state_dir()
        .join(category)
        .join(repo_id.to_string())
        .join(name)
}

fn tighten_dir(fd: &OwnedFd) -> Result<()> {
    let stat = rustix::fs::fstat(fd).map_err(|error| anyhow::Error::new(io_error(error)))?;
    if stat.st_mode as u32 & 0o777 != 0o700 {
        rustix::fs::fchmod(fd, rustix::fs::Mode::from_raw_mode(0o700))
            .map_err(|error| anyhow::Error::new(io_error(error)))?;
    }
    Ok(())
}

fn io_error(error: rustix::io::Errno) -> std::io::Error {
    error.into()
}

/// Open (creating if needed) the private state root 0700, verified on
/// its own descriptor. Ancestors above the root are never touched.
fn open_state_root(paths: &Paths) -> Result<OwnedFd> {
    let root = paths.state_dir();
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(state_error(root, "it is a symlink"));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(state_error(root, "it is not a directory"));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(DIR_MODE)
                .create(root)
                .with_context(|| format!("cannot create {}", root.display()))?;
            if let Some(parent) = root.parent()
                && let Ok(dir) = File::open(parent)
            {
                let _ = dir.sync_all();
            }
        }
        Err(error) => return Err(state_error(root, &error.to_string())),
    }
    let fd = rustix::fs::open(root, STATE_DIR_FLAGS, rustix::fs::Mode::empty())
        .map_err(|error| state_error(root, &io_error(error).to_string()))?;
    tighten_dir(&fd)?;
    Ok(fd)
}

/// Open `<state>/<category>/<repo>` descriptor-relatively: every
/// component no-follow, created 0700 (and fsynced into its parent)
/// when missing and `create`, mode-tightened when pre-existing.
/// `None` when absent and not creating.
fn open_record_dir(
    paths: &Paths,
    category: &str,
    repo_id: &RepoId,
    create: bool,
) -> Result<Option<OwnedFd>> {
    let root = open_state_root(paths)?;
    let display = paths.state_dir().join(category).join(repo_id.to_string());
    let mut current = root;
    for component in [category.to_owned(), repo_id.to_string()] {
        let flags = STATE_DIR_FLAGS;
        let next = match rustix::fs::openat(&current, &component, flags, rustix::fs::Mode::empty())
        {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) if create => {
                match rustix::fs::mkdirat(
                    &current,
                    &component,
                    rustix::fs::Mode::from_raw_mode(0o700),
                ) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                    Err(error) => {
                        return Err(categorized_error(
                            category,
                            &display,
                            &io_error(error).to_string(),
                        ));
                    }
                }
                rustix::fs::fsync(&current).map_err(|error| {
                    categorized_error(category, &display, &io_error(error).to_string())
                })?;
                rustix::fs::openat(&current, &component, flags, rustix::fs::Mode::empty()).map_err(
                    |error| categorized_error(category, &display, &io_error(error).to_string()),
                )?
            }
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => {
                return Err(categorized_error(
                    category,
                    &display,
                    &io_error(error).to_string(),
                ));
            }
        };
        tighten_dir(&next)
            .map_err(|_| categorized_error(category, &display, "it is not a private directory"))?;
        current = next;
    }
    Ok(Some(current))
}

fn check_record_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(Hinted::error(
            format!("bad local state record name {name:?}"),
            "record names are single generated file names",
        ));
    }
    Ok(())
}

/// Whether the health file exists as a regular file but does not
/// parse as JSON at all — the one safely identifiable corruption a
/// disposable record may be quarantined for.
fn health_is_unparseable(paths: &Paths, repo_id: &RepoId, agent: &str) -> bool {
    let Ok(Some(dir)) = open_record_dir(paths, "hook-health", repo_id, false) else {
        return false;
    };
    let name = format!("{agent}.json");
    let Ok(mut file) = tidepack_scan::beneath::regular(&dir, OsStr::new(&name)) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.read_to_end(&mut bytes).is_err() {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(&bytes).is_err()
}

fn quarantine_hook_health(paths: &Paths, repo_id: &RepoId, agent: &str) -> Result<()> {
    let Some(dir) = open_record_dir(paths, "hook-health", repo_id, false)? else {
        return Ok(());
    };
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let from = format!("{agent}.json");
    let to = format!("{agent}.json.corrupt-{stamp}");
    rustix::fs::renameat(&dir, &from, &dir, &to).map_err(|error| {
        state_error(
            &record_display_path(paths, "hook-health", repo_id, &from),
            &io_error(error).to_string(),
        )
    })?;
    let _ = rustix::fs::fsync(&dir);
    tracing::warn!(agent, repo = %repo_id, "quarantined unreadable hook health record");
    Ok(())
}

fn read_record<T: DeserializeOwned>(
    paths: &Paths,
    category: &str,
    repo_id: &RepoId,
    name: &str,
) -> Result<Option<T>> {
    check_record_name(name)?;
    let display = record_display_path(paths, category, repo_id, name);
    let Some(dir) = open_record_dir(paths, category, repo_id, false)? else {
        return Ok(None);
    };
    let file = match tidepack_scan::beneath::regular(&dir, OsStr::new(name)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) if error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => {
            return Err(categorized_error(category, &display, "it is a symlink"));
        }
        Err(error) => return Err(categorized_error(category, &display, &error.to_string())),
    };
    if file
        .metadata()
        .is_ok_and(|meta| meta.permissions().mode() & 0o077 != 0)
    {
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| categorized_error(category, &display, &error.to_string()))?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(categorized_error(category, &display, "file is too large"));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|error| categorized_error(category, &display, &error.to_string()))
}

fn write_record<T: Serialize>(
    paths: &Paths,
    category: &str,
    repo_id: &RepoId,
    name: &str,
    value: &T,
    durable: bool,
) -> Result<()> {
    check_record_name(name)?;
    let display = record_display_path(paths, category, repo_id, name);
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(categorized_error(category, &display, "file is too large"));
    }
    let Some(dir) = open_record_dir(paths, category, repo_id, true)? else {
        return Err(categorized_error(
            category,
            &display,
            "record directory vanished",
        ));
    };
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    for attempt in 0..8u32 {
        let temp = format!(".tmp-{}-{stamp}-{attempt}", std::process::id());
        let opened = rustix::fs::openat(
            &dir,
            &temp,
            rustix::fs::OFlags::WRONLY
                .union(rustix::fs::OFlags::CREATE)
                .union(rustix::fs::OFlags::EXCL)
                .union(rustix::fs::OFlags::NOFOLLOW)
                .union(rustix::fs::OFlags::CLOEXEC),
            rustix::fs::Mode::from_raw_mode(FILE_MODE as _),
        );
        let mut file = match opened {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::EXIST) => continue,
            Err(error) => {
                return Err(categorized_error(
                    category,
                    &display,
                    &io_error(error).to_string(),
                ));
            }
        };
        let outcome = (|| -> Result<()> {
            file.write_all(&bytes)?;
            if durable {
                file.sync_all()?;
            }
            drop(file);
            rustix::fs::renameat(&dir, &temp, &dir, name).map_err(|error| {
                categorized_error(category, &display, &io_error(error).to_string())
            })?;
            if durable {
                rustix::fs::fsync(&dir).map_err(|error| {
                    categorized_error(category, &display, &io_error(error).to_string())
                })?;
            }
            Ok(())
        })();
        if outcome.is_err() {
            let _ = rustix::fs::unlinkat(&dir, &temp, rustix::fs::AtFlags::empty());
        }
        return outcome;
    }
    Err(state_error(
        &display,
        "cannot create a temporary state file uniquely",
    ))
}

fn list_record_names(paths: &Paths, category: &str, repo_id: &RepoId) -> Result<Vec<String>> {
    let Some(dir) = open_record_dir(paths, category, repo_id, false)? else {
        return Ok(Vec::new());
    };
    let display = record_display_path(paths, category, repo_id, "");
    let entries = rustix::fs::Dir::read_from(&dir)
        .map_err(|error| categorized_error(category, &display, &io_error(error).to_string()))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|error| categorized_error(category, &display, &io_error(error).to_string()))?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

fn remove_record(paths: &Paths, category: &str, repo_id: &RepoId, name: &str) {
    if check_record_name(name).is_err() {
        return;
    }
    if let Ok(Some(dir)) = open_record_dir(paths, category, repo_id, false) {
        let _ = rustix::fs::unlinkat(&dir, name, rustix::fs::AtFlags::empty());
    }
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
        write_pairing_durable(&env.paths(), &repo, "devbox", &file).unwrap();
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

    #[test]
    fn state_dirs_refuse_symlink_components() {
        let env = TestEnv::new();
        let (repo, file) = sample(&env);
        let outside = env.workspace("outside");
        let pairings = env.paths().state_dir().join("pairings");
        fs::create_dir_all(&pairings).unwrap();
        symlink(&outside, pairings.join(repo.to_string())).unwrap();

        // A symlinked repo directory is refused everywhere, and the
        // outside target stays untouched.
        let written = write_pairing_durable(&env.paths(), &repo, "devbox", &file);
        assert!(written.is_err(), "{written:?}");
        assert!(!outside.join("devbox.json").exists());
        assert!(read_pairing(&env.paths(), &repo, "machine-a", "devbox").is_err());
    }

    #[test]
    fn state_io_tightens_loose_modes() {
        let env = TestEnv::new();
        let (repo, file) = sample(&env);
        let dir = env
            .paths()
            .state_dir()
            .join("pairings")
            .join(repo.to_string());
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        write_pairing_durable(&env.paths(), &repo, "devbox", &file).unwrap();
        let path = dir.join("devbox.json");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        // Reading tightens the file; writing tightens the directory.
        let back = read_pairing(&env.paths(), &repo, "machine-a", "devbox")
            .unwrap()
            .unwrap();
        assert_eq!(back, file);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );

        // A symlinked record file is refused, never followed.
        let target = env.root().join("target.json");
        fs::write(&target, "{}\n").unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        assert!(read_pairing(&env.paths(), &repo, "machine-a", "devbox").is_err());
    }

    #[test]
    fn hook_health_keeps_newest_write_with_backward_clock() {
        let env = TestEnv::new();
        let (repo, _file) = sample(&env);
        let entry = |path: &str, at_ms: u64, outcome: &str| HookEntry {
            path_b64: path.to_string(),
            at_ms,
            elapsed_ms: 3,
            outcome: outcome.to_string(),
            reason: None,
            snapshot: None,
        };
        for index in 0..16 {
            record_hook_observation(
                &env.paths(),
                &repo,
                "machine-a",
                "claude",
                entry(&format!("path-{index}"), 1_000 + index as u64, "snapshot"),
            )
            .unwrap();
        }
        // The clock goes backwards: the newest write for path-0 carries
        // the smallest timestamp and must survive the 16-entry cap.
        record_hook_observation(
            &env.paths(),
            &repo,
            "machine-a",
            "claude",
            entry("path-0", 1, "skipped"),
        )
        .unwrap();
        let health = read_hook_health(&env.paths(), &repo, "machine-a", "claude")
            .unwrap()
            .unwrap();
        assert_eq!(health.entries.len(), 16);
        let rewritten = health
            .entries
            .iter()
            .find(|entry| entry.path_b64 == "path-0")
            .expect("newest write for path-0 was evicted");
        assert_eq!(rewritten.at_ms, 1);
        assert_eq!(rewritten.outcome, "skipped");
    }
}
