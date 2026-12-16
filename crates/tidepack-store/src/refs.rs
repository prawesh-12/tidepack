//! Refs: a hidden name (keyed hash) plus a sealed `RefRecord`, so a store's
//! `refs` table, local or remote, never shows a ref's real name.

use serde::{Deserialize, Serialize};
use tidepack_core::{ObjectId, RefName};

use crate::crypto::{RepoCrypto, open_record, seal_record};
use crate::error::{Result, StoreError};
use crate::keys::RepoKeys;

/// Record type 1 (see `docs/formats/encryption.md`).
pub const REF_RECORD_TYPE: u8 = 1;
const REF_RECORD_VERSION: u8 = 1;
/// Default ownership lease: seven days.
pub const DEFAULT_LEASE_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// `blake3::keyed_hash(name_key, name)`.
pub fn hidden_ref_name(keys: &RepoKeys, name: &RefName) -> [u8; 32] {
    *blake3::keyed_hash(keys.name_key(), name.as_str().as_bytes()).as_bytes()
}

/// The opened, checked state of one ref.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefState {
    pub name: RefName,
    pub snapshot: ObjectId,
    pub version: u64,
    pub fence: u64,
    pub owner: Option<String>,
    pub owner_name: Option<String>,
    pub lease_ms: u64,
}

/// Who owns a ref and under which fence: the numbers a handoff moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ownership {
    pub fence: u64,
    /// The owning machine's random id; `None` = nobody owns it.
    pub owner: Option<String>,
    pub owner_name: Option<String>,
    pub lease_ms: u64,
}

impl RefState {
    pub fn ownership(&self) -> Ownership {
        Ownership {
            fence: self.fence,
            owner: self.owner.clone(),
            owner_name: self.owner_name.clone(),
            lease_ms: self.lease_ms,
        }
    }

    /// What this local ref's ownership becomes after syncing with a remote
    /// whose copy is `remote`, or `None` when nothing changes.
    ///
    /// This store may itself be another machine's remote, and a fence counts
    /// for one remote only. So `remote`'s fence never lowers this one, and a
    /// new owner always raises it. A remote where the ref was never handed
    /// off (fence 0) says nothing about who owns it.
    pub fn adopt_ownership(&self, remote: &Self) -> Option<Ownership> {
        if remote.fence == 0 {
            return None;
        }
        let least = if remote.owner == self.owner {
            self.fence
        } else {
            self.fence + 1
        };
        let adopted = Ownership {
            fence: remote.fence.max(least),
            ..remote.ownership()
        };
        (adopted != self.ownership()).then_some(adopted)
    }

    /// Whether a snapshot taken by `machine` belongs on this ref: the ref
    /// was never handed off, or `machine` owns it.
    pub fn writable_by(&self, machine: &str) -> bool {
        self.fence == 0 || self.owner.as_deref() == Some(machine)
    }
}

/// The JSON body of a sealed ref record. Field order is the wire order.
#[derive(Serialize, Deserialize)]
struct RefRecord {
    v: u8,
    repo_id: String,
    name: String,
    snapshot: String,
    version: u64,
    fence: u64,
    owner: Option<String>,
    owner_name: Option<String>,
    lease_ms: u64,
}

/// The AAD context for a ref record: its hidden name in hex.
fn context(hidden: &[u8; 32]) -> Vec<u8> {
    hex::encode(hidden).into_bytes()
}

/// Seal `state` as a ref record bound to its hidden name.
pub fn seal_ref_record(crypto: &RepoCrypto, state: &RefState) -> Result<Vec<u8>> {
    let hidden = hidden_ref_name(&crypto.keys, &state.name);
    let record = RefRecord {
        v: REF_RECORD_VERSION,
        repo_id: crypto.repo_id.to_string(),
        name: state.name.as_str().to_owned(),
        snapshot: state.snapshot.to_string(),
        version: state.version,
        fence: state.fence,
        owner: state.owner.clone(),
        owner_name: state.owner_name.clone(),
        lease_ms: state.lease_ms,
    };
    let body = serde_json::to_vec(&record)
        .map_err(|error| StoreError::corrupt(None, None, format!("ref record: {error}")))?;
    Ok(seal_record(
        &crypto.keys,
        crypto.repo_id,
        REF_RECORD_TYPE,
        &context(&hidden),
        &body,
    )?)
}

/// Open a sealed ref record and check it against the plaintext numbers
/// and owner stored beside it and, when given, the name that was asked for.
pub fn open_ref_record(
    crypto: &RepoCrypto,
    hidden: &[u8; 32],
    expect_name: Option<&RefName>,
    version: u64,
    fence: u64,
    owner: Option<&str>,
    sealed: &[u8],
) -> Result<RefState> {
    let tampered = |reason: &str| StoreError::corrupt(None, None, format!("ref record {reason}"));
    let state = open_ref_record_body(crypto, hidden, sealed)?;
    if expect_name.is_some_and(|n| *n != state.name) {
        return Err(tampered("belongs to another ref"));
    }
    if state.version != version || state.fence != fence {
        return Err(tampered("numbers do not match its row"));
    }
    if state.owner.as_deref() != owner {
        return Err(tampered("owner does not match its row"));
    }
    Ok(state)
}

/// Open a sealed ref record with no plaintext row beside it, as object
/// storage keeps one: the record's own numbers are the state. The hidden
/// name, repository and format version are still checked, so a record
/// sealed for another ref or repository is refused.
pub fn open_ref_record_body(
    crypto: &RepoCrypto,
    hidden: &[u8; 32],
    sealed: &[u8],
) -> Result<RefState> {
    let tampered = |reason: &str| StoreError::corrupt(None, None, format!("ref record {reason}"));
    let body = open_record(
        &crypto.keys,
        crypto.repo_id,
        REF_RECORD_TYPE,
        &context(hidden),
        sealed,
    )
    .map_err(|_| tampered("does not open"))?;
    let record: RefRecord =
        serde_json::from_slice(&body).map_err(|_| tampered("is not valid JSON"))?;
    if record.v != REF_RECORD_VERSION || record.repo_id != crypto.repo_id.to_string() {
        return Err(tampered("has the wrong version or repository"));
    }
    let name = RefName::parse(&record.name).map_err(|_| tampered("names an invalid ref"))?;
    if hidden_ref_name(&crypto.keys, &name) != *hidden {
        return Err(tampered("belongs to another ref"));
    }
    let snapshot = record
        .snapshot
        .parse()
        .map_err(|_| tampered("has a bad snapshot id"))?;
    Ok(RefState {
        name,
        snapshot,
        version: record.version,
        fence: record.fence,
        owner: record.owner,
        owner_name: record.owner_name,
        lease_ms: record.lease_ms,
    })
}
