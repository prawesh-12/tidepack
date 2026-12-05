use std::io;

use thiserror::Error;

/// Trees, snapshots and other metadata objects are capped at 64 MiB.
pub const MAX_META_OBJECT: usize = 64 * 1024 * 1024;

/// The stored form of an object's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Compression {
    None = 0,
    Zstd = 1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compressed {
    pub bytes: Vec<u8>,
    pub compression: Compression,
}

/// Compress with zstd level 3, but keep the raw bytes unless they got smaller.
pub fn compress(data: &[u8]) -> io::Result<Compressed> {
    let compressed = zstd::bulk::compress(data, 3)?;
    if compressed.len() < data.len() {
        Ok(Compressed {
            bytes: compressed,
            compression: Compression::Zstd,
        })
    } else {
        Ok(Compressed {
            bytes: data.to_vec(),
            compression: Compression::None,
        })
    }
}

/// Decompress into exactly `raw_len` bytes. The caller passes the length from
/// the authenticated sealed header and a cap for the object kind.
pub fn decompress(
    data: &[u8],
    compression: Compression,
    raw_len: usize,
    cap: usize,
) -> Result<Vec<u8>, DecompressError> {
    if raw_len > cap {
        return Err(DecompressError::OverCap(raw_len, cap));
    }
    let bytes = match compression {
        Compression::None => data.to_vec(),
        Compression::Zstd => zstd::bulk::decompress(data, raw_len)?,
    };
    if bytes.len() != raw_len {
        return Err(DecompressError::WrongLength {
            expected: raw_len,
            actual: bytes.len(),
        });
    }
    Ok(bytes)
}

#[derive(Debug, Error)]
pub enum DecompressError {
    #[error("declared length {0} exceeds the {1}-byte cap")]
    OverCap(usize, usize),
    #[error("decompressed length {actual} does not match the declared {expected}")]
    WrongLength { expected: usize, actual: usize },
    #[error("zstd: {0}")]
    Zstd(#[from] io::Error),
}
