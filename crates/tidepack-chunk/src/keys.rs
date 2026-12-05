use std::fmt;

use thiserror::Error;
use zeroize::Zeroize;

use crate::field::P;

/// The two secrets that key the chunker for one repository.
#[derive(Clone)]
pub struct ChunkKeys {
    poly: u128,
    aes: [u8; 32],
}

impl ChunkKeys {
    pub fn from_parts(poly: u128, aes: [u8; 32]) -> Result<Self, ChunkKeyError> {
        if poly == 0 {
            return Err(ChunkKeyError::ZeroPolynomial);
        }
        if poly >= P {
            return Err(ChunkKeyError::PolynomialOutOfField);
        }
        Ok(Self { poly, aes })
    }

    #[cfg(any(test, feature = "testkit"))]
    pub fn for_tests() -> Self {
        Self {
            poly: 0x0123_4567_89ab_cdef_0123_4567_89ab_cdef,
            aes: [0x24; 32],
        }
    }

    pub(crate) fn poly(&self) -> u128 {
        self.poly
    }

    pub(crate) fn aes(&self) -> &[u8; 32] {
        &self.aes
    }
}

impl fmt::Debug for ChunkKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ChunkKeys(<redacted>)")
    }
}

impl Drop for ChunkKeys {
    fn drop(&mut self) {
        self.poly.zeroize();
        self.aes.zeroize();
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ChunkKeyError {
    #[error("the polynomial key must not be zero")]
    ZeroPolynomial,
    #[error("the polynomial key must be below 2^127 - 1")]
    PolynomialOutOfField,
}
