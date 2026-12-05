//! Wire messages: one JSON header per request and reply, with any bulk
//! bytes in a body after it (framing is `serve`'s). The table in
//! `docs/formats/wire-protocol.md` is the contract.

use std::fmt;

use data_encoding::BASE64;
use serde::{Deserialize, Serialize};
use tidepack_store::storage::MAX_SMALL_BLOB;
use tidepack_store::{HiddenRef, PackId, PackInfo, RemoteRef};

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
    Bye {},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    HelloOk {
        protocol: u32,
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
    Lease {
        lease_id: String,
        expires_ms: u64,
    },
    Err {
        code: ErrorCode,
        message: String,
    },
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
    Internal,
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
