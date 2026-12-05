#![forbid(unsafe_code)]

//! Splitting files into chunks, keyed hashing, and compression.
//!
//! Small files are one chunk; larger files use the keyed Chk-PHTE chunker from
//! Truong et al., "Breaking and Fixing Content-Defined Chunking" (CCS 2025).

pub mod chunker;
pub mod compress;
pub mod dedupe;
pub mod field;
pub mod keys;
pub mod params;

pub use chunker::{RawChunk, chunk_reader};
pub use compress::{Compressed, Compression, MAX_META_OBJECT, compress, decompress};
pub use dedupe::{DedupeReport, dedupe_report};
pub use keys::{ChunkKeyError, ChunkKeys};
pub use params::{ChunkAlgorithm, ChunkParams, ParamsError};
