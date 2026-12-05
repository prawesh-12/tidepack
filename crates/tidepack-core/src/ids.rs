use std::fmt;
use std::str::FromStr;

use thiserror::Error;
use zeroize::Zeroize;

/// A 32-byte keyed BLAKE3 hash that names an object.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ObjectId(pub [u8; 32]);

impl ObjectId {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// First 12 hex characters, the form used by `tidepack log`.
    pub fn short(&self) -> String {
        hex::encode(&self.0[..6])
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl FromStr for ObjectId {
    type Err = ObjectIdError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.len() != 64 {
            return Err(ObjectIdError::WrongLength(text.len()));
        }
        let mut bytes = [0u8; 32];
        hex::decode_to_slice(text, &mut bytes).map_err(|_| ObjectIdError::NotHex)?;
        Ok(Self(bytes))
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ObjectIdError {
    #[error("object id must be 64 hex characters, got {0}")]
    WrongLength(usize),
    #[error("object id contains a non-hex character")]
    NotHex,
}

/// The secret key that turns plaintext into object ids.
///
/// Derived from the master key held in key files; zeroed on drop and never printed.
pub struct IdKey([u8; 32]);

impl IdKey {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Fixed key for tests only, behind the `testkit` feature.
    #[cfg(any(test, feature = "testkit"))]
    pub fn for_tests() -> Self {
        Self([0x42; 32])
    }

    pub fn id(&self, plaintext: &[u8]) -> ObjectId {
        ObjectId(*blake3::keyed_hash(&self.0, plaintext).as_bytes())
    }

    pub fn for_chunk(&self, bytes: &[u8]) -> ObjectId {
        self.id(bytes)
    }
}

impl Clone for IdKey {
    fn clone(&self) -> Self {
        Self(self.0)
    }
}

impl fmt::Debug for IdKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IdKey(<redacted>)")
    }
}

impl Drop for IdKey {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}
