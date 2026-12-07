//! Wire messages: one JSON header per request and reply, with any bulk
//! bytes in a body after it (see `frame`). The table in
//! `docs/formats/wire-protocol.md` is the contract.

use std::fmt;

use data_encoding::BASE64;
use serde::{Deserialize, Serialize};
use tidepack_store::storage::{MAX_IDS, MAX_SMALL_BLOB};
use tidepack_store::{HiddenRef, OwnerChange, PackId, PackInfo, RemoteRef, StoreError};

use crate::error::{Result, SyncError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Hello {
        protocol: u32,
        tool_version: String,
        repo_id: String,
    },
    /// Body: `u32 len + sealed config`, then each key file as `u32 len + bytes`.
    InitRepo {
        repo_id: String,
    },
    SealedConfig {},
    KeyFiles {},
    /// Body: the key file.
    PutKeyFile {},
    ListPacks {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    /// Body: `count × 32` bytes of pack ids.
    HasPacks {
        count: u32,
    },
    /// Body: the pack file.
    PutPack {
        pack_id: String,
    },
    /// Body: `count × 32` bytes of pack ids.
    GetFooters {
        count: u32,
    },
    GetRanges {
        pack_id: String,
        ranges: Vec<(u64, u32)>,
    },
    ReadRef {
        hidden: String,
    },
    ListRefs {},
    /// Body: the sealed ref record.
    CasRef {
        hidden: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect_version: Option<u64>,
        machine: String,
        fence: u64,
        expect_new_fence: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_change: Option<OwnerChangeJson>,
        #[serde(default, skip_serializing_if = "is_false")]
        force: bool,
    },
    LeaseAcquire {
        ttl_ms: u64,
    },
    LeaseRenew {
        lease_id: String,
        ttl_ms: u64,
    },
    LeaseRelease {
        lease_id: String,
    },
    /// Body: none. Fields: pack ids whose existing gc marks to read.
    GcMarks {
        pack_ids: Vec<String>,
    },
    /// Body: none. Fields: pack ids to mark for gc.
    GcMark {
        pack_ids: Vec<String>,
    },
    /// Body: none. Fields: pack ids to sweep if their grace has passed.
    GcSweep {
        pack_ids: Vec<String>,
        grace_ms: u64,
    },
    /// Delete the whole repository this session hello'd (after a sweep
    /// emptied it). Refused on a read-only remote.
    GcDeleteRepo {},
    CleanupReady {},
    GcSweepChecked {
        pack_ids: Vec<String>,
        grace_ms: u64,
        refs: String,
    },
    GcDeleteChecked {
        packs: String,
        grace_ms: u64,
        refs: String,
    },
    Bye {},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    HelloOk {
        protocol: u32,
        /// The serving tidepack's version, for messages.
        tool_version: String,
        exists: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        machine_id: Option<String>,
    },
    /// Fields depend on the request; bulk replies carry a body.
    Ok(OkReply),
    CasOk {
        version: u64,
        fence: u64,
    },
    CasConflict {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current: Option<RemoteRefJson>,
    },
    /// The request's fence is below the ref's.
    CasFenced {
        current: RemoteRefJson,
    },
    Lease {
        lease_id: String,
        expires_ms: u64,
    },
    Err {
        code: ErrorCode,
        message: String,
    },
}

fn is_false(value: &bool) -> bool {
    !value
}

/// An owner change on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum OwnerChangeJson {
    Release,
    Claim { lease_ms: u64 },
    Renew { lease_ms: u64 },
}

impl From<OwnerChange> for OwnerChangeJson {
    fn from(change: OwnerChange) -> Self {
        match change {
            OwnerChange::Release => Self::Release,
            OwnerChange::Claim { lease_ms } => Self::Claim { lease_ms },
            OwnerChange::Renew { lease_ms } => Self::Renew { lease_ms },
        }
    }
}

impl From<OwnerChangeJson> for OwnerChange {
    fn from(change: OwnerChangeJson) -> Self {
        match change {
            OwnerChangeJson::Release => Self::Release,
            OwnerChangeJson::Claim { lease_ms } => Self::Claim { lease_ms },
            OwnerChangeJson::Renew { lease_ms } => Self::Renew { lease_ms },
        }
    }
}

/// The fields of an `ok` reply; each request fills the ones it needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OkReply {
    /// `list_packs`: `[id_hex, size, is_tree]` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packs: Option<Vec<(String, u64, bool)>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub more: Option<bool>,
    /// `read_ref`: absent when the ref doesn't exist.
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub found: Option<RemoteRefJson>,
    /// `list_refs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refs: Option<Vec<RemoteRefJson>>,
    /// `gc_mark`: `[pack_id_hex, marked_ms]` rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gc_marks: Option<Vec<(String, u64)>>,
    /// `gc_sweep`: pack ids deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gc_deleted: Option<Vec<String>>,
    /// `gc_sweep`: `[pack_id_hex, reason]` rows kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gc_kept: Option<Vec<(String, String)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    RepoMismatch,
    ProtocolMismatch,
    Busy,
    CorruptUpload,
    NotFound,
    Limit,
    /// A frame or message the remote can't read; it closes the connection.
    Protocol,
    /// A write to a remote served with `--read-only`.
    ReadOnly,
    Internal,
}

impl ErrorCode {
    /// The code a remote answers a store error with.
    pub fn of(error: &StoreError) -> Self {
        match error {
            StoreError::BadUpload(_) => Self::CorruptUpload,
            StoreError::Limit(_) => Self::Limit,
            StoreError::PackNotFound(_) | StoreError::NoStore(_) | StoreError::LeaseGone(_) => {
                Self::NotFound
            }
            StoreError::StoreBusy { .. }
            | StoreError::CleanupConflict(_)
            | StoreError::OutstandingUploadLeases => Self::Busy,
            StoreError::RepoMismatch { .. } => Self::RepoMismatch,
            _ => Self::Internal,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            Self::RepoMismatch => "repo_mismatch",
            Self::ProtocolMismatch => "protocol_mismatch",
            Self::Busy => "busy",
            Self::CorruptUpload => "corrupt_upload",
            Self::NotFound => "not_found",
            Self::Limit => "limit",
            Self::Protocol => "protocol",
            Self::ReadOnly => "read_only",
            Self::Internal => "internal",
        };
        f.write_str(text)
    }
}

/// A remote ref on the wire; the sealed record is base64.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteRefJson {
    pub hidden: String,
    pub version: u64,
    pub fence: u64,
    pub owner: Option<String>,
    pub lease_expires_ms: Option<u64>,
    pub sealed: String,
}

impl From<&RemoteRef> for RemoteRefJson {
    fn from(remote: &RemoteRef) -> Self {
        Self {
            hidden: remote.hidden.to_string(),
            version: remote.version,
            fence: remote.fence,
            owner: remote.owner.clone(),
            lease_expires_ms: remote.lease_expires_ms,
            sealed: BASE64.encode(&remote.sealed),
        }
    }
}

impl TryFrom<&RemoteRefJson> for RemoteRef {
    type Error = SyncError;

    fn try_from(json: &RemoteRefJson) -> Result<Self> {
        let bad = |what: &str| SyncError::corrupt(format!("ref reply has a bad {what}"));
        let hidden: HiddenRef = json.hidden.parse().map_err(|_| bad("hidden name"))?;
        if json.sealed.len() > MAX_SMALL_BLOB * 4 / 3 + 4 {
            return Err(bad("sealed record (too long)"));
        }
        let sealed = BASE64
            .decode(json.sealed.as_bytes())
            .map_err(|_| bad("sealed record"))?;
        Ok(Self {
            hidden,
            version: json.version,
            fence: json.fence,
            owner: json.owner.clone(),
            lease_expires_ms: json.lease_expires_ms,
            sealed,
        })
    }
}

/// A `list_packs` row.
pub fn pack_row(info: &PackInfo) -> (String, u64, bool) {
    (info.id.to_string(), info.size, info.is_tree)
}

pub fn parse_pack_row((id, size, is_tree): &(String, u64, bool)) -> Result<PackInfo> {
    Ok(PackInfo {
        id: id
            .parse::<PackId>()
            .map_err(|_| SyncError::corrupt("pack list has a bad pack id"))?,
        size: *size,
        is_tree: *is_tree,
    })
}

/// One bit per flag, least significant bit first.
pub fn bitmap(flags: &[bool]) -> Vec<u8> {
    let mut bytes = vec![0u8; flags.len().div_ceil(8)];
    for (index, _) in flags.iter().enumerate().filter(|(_, flag)| **flag) {
        bytes[index / 8] |= 1 << (index % 8);
    }
    bytes
}

/// The `count` flags of a bitmap. The length must be exact and the unused
/// high bits zero.
pub fn bitmap_flags(bytes: &[u8], count: usize) -> Result<Vec<bool>> {
    if bytes.len() != count.div_ceil(8) {
        return Err(SyncError::corrupt("bitmap has the wrong length"));
    }
    let spare = bytes.len() * 8 - count;
    if spare > 0
        && let Some(last) = bytes.last()
        && last >> (8 - spare) != 0
    {
        return Err(SyncError::corrupt("bitmap has bits past its count"));
    }
    Ok((0..count)
        .map(|index| bytes[index / 8] & (1 << (index % 8)) != 0)
        .collect())
}

/// Blobs as `u32 len + bytes` each.
pub fn encode_blobs<'a>(blobs: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let mut body = Vec::new();
    for blob in blobs {
        body.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        body.extend_from_slice(blob);
    }
    body
}

/// The blobs of [`encode_blobs`]: at most `max_count`, each at most
/// [`MAX_SMALL_BLOB`], filling `body` exactly.
pub fn decode_blobs(mut body: &[u8], max_count: usize) -> Result<Vec<Vec<u8>>, String> {
    let mut blobs = Vec::new();
    while !body.is_empty() {
        if blobs.len() == max_count {
            return Err(format!("more than {max_count} blobs"));
        }
        let (len, rest) = body
            .split_first_chunk::<4>()
            .ok_or("a blob length is cut short")?;
        let len = u32::from_le_bytes(*len) as usize;
        if len > MAX_SMALL_BLOB || len > rest.len() {
            return Err("a blob is too long".to_owned());
        }
        blobs.push(rest[..len].to_vec());
        body = &rest[len..];
    }
    Ok(blobs)
}

/// Pack ids, 32 bytes each.
pub fn encode_ids(ids: &[PackId]) -> Vec<u8> {
    ids.iter().flat_map(|id| id.0).collect()
}

/// Exactly `count` ids, at most [`MAX_IDS`].
pub fn decode_ids(body: &[u8], count: u32) -> Result<Vec<PackId>, String> {
    let count = count as usize;
    if count > MAX_IDS {
        return Err(format!("more than {MAX_IDS} ids"));
    }
    if body.len() != count * 32 {
        return Err("the id list has the wrong length".to_owned());
    }
    Ok(body
        .as_chunks::<32>()
        .0
        .iter()
        .map(|id| PackId(*id))
        .collect())
}

/// `get_footers` reply: per pack `id (32) len (u32) blob`.
pub fn encode_footers(footers: &[(PackId, Vec<u8>)]) -> Vec<u8> {
    let mut body = Vec::new();
    for (id, blob) in footers {
        body.extend_from_slice(&id.0);
        body.extend_from_slice(&(blob.len() as u32).to_le_bytes());
        body.extend_from_slice(blob);
    }
    body
}

/// The footers of [`encode_footers`], at most `max_count`.
pub fn decode_footers(mut body: &[u8], max_count: usize) -> Result<Vec<(PackId, Vec<u8>)>, String> {
    let mut footers = Vec::new();
    while !body.is_empty() {
        if footers.len() == max_count {
            return Err("more footers than asked for".to_owned());
        }
        let (id, rest) = body
            .split_first_chunk::<32>()
            .ok_or("a footer's pack id is cut short")?;
        let (len, rest) = rest
            .split_first_chunk::<4>()
            .ok_or("a footer's length is cut short")?;
        let len = u32::from_le_bytes(*len) as usize;
        if len > rest.len() {
            return Err("a footer is cut short".to_owned());
        }
        footers.push((PackId(*id), rest[..len].to_vec()));
        body = &rest[len..];
    }
    Ok(footers)
}
