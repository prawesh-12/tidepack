use crate::encode::{Decode, DecodeError, Encode, Reader, Writer};
use crate::ids::ObjectId;

const SNAPSHOT_MAGIC: &[u8; 4] = b"TPS1";
const MAX_PARENTS: usize = 8;

/// How a snapshot was captured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CaptureMethod {
    Hook = 1,
    DoubleScan = 2,
    FsSnapshot = 3,
    Fuzzy = 4,
}

impl TryFrom<u8> for CaptureMethod {
    type Error = DecodeError;

    fn try_from(code: u8) -> Result<Self, Self::Error> {
        match code {
            1 => Ok(Self::Hook),
            2 => Ok(Self::DoubleScan),
            3 => Ok(Self::FsSnapshot),
            4 => Ok(Self::Fuzzy),
            other => Err(DecodeError::BadMethod(other)),
        }
    }
}

/// The metadata object every snapshot points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub root: ObjectId,
    pub parents: Vec<ObjectId>,
    pub created_at_ms: u64,
    pub method: CaptureMethod,
    pub machine_id: String,
    pub machine_name: String,
    pub message: String,
    pub workspace_path: Vec<u8>,
    pub sessions: Option<ObjectId>,
    pub tool_version: String,
}

impl Encode for Snapshot {
    const KIND: crate::ObjectKind = crate::ObjectKind::Snapshot;

    fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::new();
        writer.put_raw(SNAPSHOT_MAGIC);
        writer.put_id(self.root);
        assert!(
            self.parents.len() <= MAX_PARENTS,
            "too many snapshot parents"
        );
        writer.put_u8(self.parents.len() as u8);
        for parent in &self.parents {
            writer.put_id(*parent);
        }
        writer.put_u64(self.created_at_ms);
        writer.put_u8(self.method as u8);
        writer.put_bytes16(self.machine_id.as_bytes());
        writer.put_bytes16(self.machine_name.as_bytes());
        writer.put_bytes32(self.message.as_bytes());
        writer.put_bytes32(&self.workspace_path);
        match self.sessions {
            Some(sessions) => {
                writer.put_u8(1);
                writer.put_id(sessions);
            }
            None => writer.put_u8(0),
        }
        writer.put_bytes16(self.tool_version.as_bytes());
        writer.into_inner()
    }
}

impl Decode for Snapshot {
    fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut reader = Reader::new(bytes);
        if reader.take_exact(4)? != SNAPSHOT_MAGIC {
            return Err(DecodeError::BadMagic);
        }
        let root = reader.id()?;
        let nparents = usize::from(reader.u8()?);
        if nparents > MAX_PARENTS {
            return Err(DecodeError::TooManyParents);
        }
        if nparents > reader.remaining() / 32 {
            return Err(DecodeError::Truncated);
        }
        let mut parents = Vec::with_capacity(nparents);
        for _ in 0..nparents {
            parents.push(reader.id()?);
        }
        let created_at_ms = reader.u64()?;
        let method = CaptureMethod::try_from(reader.u8()?)?;
        let machine_id = string(reader.bytes16()?)?;
        let machine_name = string(reader.bytes16()?)?;
        let message = string(reader.bytes32()?)?;
        let workspace_path = reader.bytes32()?.to_vec();
        let has_sessions = reader.u8()?;
        let sessions = match has_sessions {
            0 => None,
            1 => Some(reader.id()?),
            other => return Err(DecodeError::BadSessionsFlag(other)),
        };
        let tool_version = string(reader.bytes16()?)?;
        reader.finish()?;
        Ok(Self {
            root,
            parents,
            created_at_ms,
            method,
            machine_id,
            machine_name,
            message,
            workspace_path,
            sessions,
            tool_version,
        })
    }
}

fn string(bytes: &[u8]) -> Result<String, DecodeError> {
    String::from_utf8(bytes.to_vec()).map_err(|_| DecodeError::InvalidUtf8)
}
