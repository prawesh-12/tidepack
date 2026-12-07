use thiserror::Error;

use crate::{IdKey, ObjectId};

/// Kinds of object, identified by the code stored in a pack footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ObjectKind {
    Chunk = 1,
    Tree = 2,
    Snapshot = 3,
}

impl TryFrom<u8> for ObjectKind {
    type Error = DecodeError;

    fn try_from(code: u8) -> Result<Self, Self::Error> {
        match code {
            1 => Ok(Self::Chunk),
            2 => Ok(Self::Tree),
            3 => Ok(Self::Snapshot),
            other => Err(DecodeError::BadKind(other)),
        }
    }
}

/// Objects whose canonical plaintext form can be hashed into an id.
pub trait Encode {
    const KIND: ObjectKind;

    fn encode(&self) -> Vec<u8>;

    fn id(&self, key: &IdKey) -> ObjectId {
        key.id(Self::KIND, &self.encode())
    }
}

/// Objects that can be read back from their canonical plaintext form.
pub trait Decode: Sized {
    fn decode(bytes: &[u8]) -> Result<Self, DecodeError>;
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DecodeError {
    #[error("bad magic")]
    BadMagic,
    #[error("truncated input")]
    Truncated,
    #[error("trailing bytes after the object")]
    TrailingBytes,
    #[error("tree names must be sorted and unique")]
    UnsortedOrDuplicateName,
    #[error("invalid entry name")]
    InvalidName,
    #[error("unknown object kind {0}")]
    BadKind(u8),
    #[error("unknown capture method {0}")]
    BadMethod(u8),
    #[error("too many parents")]
    TooManyParents,
    #[error("mtime nanoseconds out of range")]
    NsecOutOfRange,
    #[error("symlink target too long")]
    TargetTooLong,
    #[error("symlink target is empty")]
    EmptyTarget,
    #[error("has_sessions must be 0 or 1, got {0}")]
    BadSessionsFlag(u8),
    #[error("string field is not valid UTF-8")]
    InvalidUtf8,
    #[error("permission bits {0:#o} are outside 0o777")]
    BadPerm(u32),
}

/// Hand-written little-endian writer for the pinned primitive rules.
pub(crate) struct Writer {
    bytes: Vec<u8>,
}

impl Writer {
    pub(crate) fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    pub(crate) fn put_raw(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    pub(crate) fn put_u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    pub(crate) fn put_u16(&mut self, value: u16) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn put_u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn put_u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn put_i64(&mut self, value: i64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    pub(crate) fn put_bytes16(&mut self, bytes: &[u8]) {
        assert!(
            bytes.len() <= usize::from(u16::MAX),
            "bytes16 field too long"
        );
        self.put_u16(bytes.len() as u16);
        self.bytes.extend_from_slice(bytes);
    }

    pub(crate) fn put_bytes32(&mut self, bytes: &[u8]) {
        assert!(u32::try_from(bytes.len()).is_ok(), "bytes32 field too long");
        self.put_u32(bytes.len() as u32);
        self.bytes.extend_from_slice(bytes);
    }

    pub(crate) fn put_id(&mut self, id: ObjectId) {
        self.bytes.extend_from_slice(&id.0);
    }

    pub(crate) fn into_inner(self) -> Vec<u8> {
        self.bytes
    }
}

/// Bounds-checked reader. Every failure is a [`DecodeError`], never a panic.
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.bytes.len() - self.pos
    }

    pub(crate) fn take_exact(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        self.take(len)
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
        if len > self.remaining() {
            return Err(DecodeError::Truncated);
        }
        let start = self.pos;
        self.pos += len;
        Ok(&self.bytes[start..self.pos])
    }

    pub(crate) fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    pub(crate) fn u16(&mut self) -> Result<u16, DecodeError> {
        let bytes = self.take(2)?;
        Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
    }

    pub(crate) fn u32(&mut self) -> Result<u32, DecodeError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    pub(crate) fn u64(&mut self) -> Result<u64, DecodeError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    pub(crate) fn i64(&mut self) -> Result<i64, DecodeError> {
        let bytes = self.take(8)?;
        Ok(i64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    pub(crate) fn bytes16(&mut self) -> Result<&'a [u8], DecodeError> {
        let len = usize::from(self.u16()?);
        self.take(len)
    }

    pub(crate) fn bytes32(&mut self) -> Result<&'a [u8], DecodeError> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    pub(crate) fn id(&mut self) -> Result<ObjectId, DecodeError> {
        let bytes = self.take(32)?;
        let mut id = [0u8; 32];
        id.copy_from_slice(bytes);
        Ok(ObjectId(id))
    }

    pub(crate) fn finish(self) -> Result<(), DecodeError> {
        if self.remaining() == 0 {
            Ok(())
        } else {
            Err(DecodeError::TrailingBytes)
        }
    }
}
