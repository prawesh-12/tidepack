use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::Instant;

use tidepack_core::IdKey;

use crate::chunker::chunk_reader;
use crate::keys::ChunkKeys;
use crate::params::ChunkParams;

/// Deduplication measured over one folder, computed the same way a snapshot
/// would chunk it. Used by the benchmark suite.
#[derive(Debug, Clone, PartialEq)]
pub struct DedupeReport {
    pub files: u64,
    pub bytes: u64,
    pub unique_chunks: u64,
    pub unique_bytes: u64,
    pub chunk_secs: f64,
}

pub fn dedupe_report(
    dir: &Path,
    params: &ChunkParams,
    keys: &ChunkKeys,
    id_key: &IdKey,
) -> io::Result<DedupeReport> {
    let mut report = DedupeReport {
        files: 0,
        bytes: 0,
        unique_chunks: 0,
        unique_bytes: 0,
        chunk_secs: 0.0,
    };
    let mut seen: HashMap<tidepack_core::ObjectId, usize> = HashMap::new();
    let started = Instant::now();
    walk(dir, &mut |path| {
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.is_file() {
            return Ok(());
        }
        report.files += 1;
        report.bytes += metadata.len();
        let file = fs::File::open(path)?;
        for chunk in chunk_reader(file, metadata.len(), params, keys, id_key) {
            let chunk = chunk?;
            let len = chunk.data.len();
            seen.entry(chunk.id).or_insert(len);
        }
        Ok(())
    })?;
    report.chunk_secs = started.elapsed().as_secs_f64();
    report.unique_chunks = seen.len() as u64;
    report.unique_bytes = seen.values().map(|len| *len as u64).sum();
    Ok(report)
}

fn walk(dir: &Path, visit: &mut impl FnMut(&Path) -> io::Result<()>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            walk(&path, visit)?;
        } else if metadata.is_file() {
            visit(&path)?;
        }
    }
    Ok(())
}
