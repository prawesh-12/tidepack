#![expect(
    clippy::unwrap_used,
    reason = "test assertions may panic when chunking is wrong"
)]

use std::collections::HashSet;
use std::io::{self, Cursor, Read};

use proptest::prelude::*;
use rand_chacha::ChaCha8Rng;
use rand_chacha::rand_core::{Rng, SeedableRng};
use tidepack_chunk::{
    ChunkKeyError, ChunkKeys, ChunkParams, Compression, MAX_META_OBJECT, RawChunk, chunk_reader,
    compress, decompress,
};
use tidepack_core::IdKey;

const POLY: u128 = 0x0123_4567_89ab_cdef_0123_4567_89ab_cdef;

fn keys() -> ChunkKeys {
    ChunkKeys::from_parts(POLY, [0x24; 32]).unwrap()
}

fn second_keys() -> ChunkKeys {
    ChunkKeys::from_parts(POLY ^ 0x55, [0x25; 32]).unwrap()
}

fn id_key() -> IdKey {
    IdKey::from_bytes([0x42; 32])
}

fn chunk_all(data: &[u8], params: &ChunkParams, keys: &ChunkKeys) -> Vec<RawChunk> {
    chunk_reader(
        Cursor::new(data),
        data.len() as u64,
        params,
        keys,
        &id_key(),
    )
    .collect::<io::Result<Vec<_>>>()
    .unwrap()
}

fn concat(chunks: &[RawChunk]) -> Vec<u8> {
    chunks.iter().flat_map(|chunk| chunk.data.clone()).collect()
}

fn scale(fast: usize, slow: usize) -> usize {
    if std::env::var_os("TIDEPACK_SLOW_TESTS").is_some() {
        slow
    } else {
        fast
    }
}

fn pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut bytes = Vec::with_capacity(len);
    while bytes.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(len);
    bytes
}

struct PatternReader {
    remaining: usize,
    state: u64,
}

impl PatternReader {
    fn new(len: usize, seed: u64) -> Self {
        Self {
            remaining: len,
            state: seed | 1,
        }
    }
}

impl Read for PatternReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let take = buf.len().min(self.remaining);
        if take == 0 {
            return Ok(0);
        }
        for chunk in buf[..take].chunks_mut(8) {
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            let word = self.state.to_le_bytes();
            let len = chunk.len().min(8);
            chunk.copy_from_slice(&word[..len]);
        }
        self.remaining -= take;
        Ok(take)
    }
}

#[test]
fn params_validation_table() {
    assert!(ChunkParams::default().validate().is_ok());

    let zero_min = ChunkParams {
        min_len: 0,
        ..ChunkParams::default()
    };
    assert_eq!(
        zero_min.validate(),
        Err(tidepack_chunk::ParamsError::MinLen)
    );

    let equal = ChunkParams {
        min_len: ChunkParams::default().max_len,
        ..ChunkParams::default()
    };
    assert_eq!(equal.validate(), Err(tidepack_chunk::ParamsError::MinLen));

    for lambda in [11, 25] {
        let bad = ChunkParams {
            lambda_log2: lambda,
            ..ChunkParams::default()
        };
        assert_eq!(bad.validate(), Err(tidepack_chunk::ParamsError::Lambda));
    }
    for window in [8, 257] {
        let bad = ChunkParams {
            window,
            ..ChunkParams::default()
        };
        assert_eq!(bad.validate(), Err(tidepack_chunk::ParamsError::Window));
    }
}

#[test]
fn size_rule_table() {
    let params = ChunkParams::default();
    let keys = keys();

    let empty = chunk_all(&[], &params, &keys);
    assert!(empty.is_empty(), "empty_file_has_no_chunks");

    let small = pattern(1_000, 1);
    let chunks = chunk_all(&small, &params, &keys);
    assert_eq!(chunks.len(), 1, "small_file_is_one_chunk");
    assert_eq!(chunks[0].id, id_key().for_chunk(&small));
    assert_eq!(chunks[0].data, small);

    let exactly = pattern(1_048_576, 2);
    let chunks = chunk_all(&exactly, &params, &keys);
    assert_eq!(chunks.len(), 1, "exactly_1mib_is_one_chunk");
    assert_eq!(chunks[0].data.len(), 1_048_576);

    // One byte over the pinned threshold takes the CDC path. With the default
    // parameters a cut is not guaranteed in the first 786_433 positions, so
    // pin the first seed that does produce one.
    let mut over = Vec::new();
    let mut chunks = Vec::new();
    for seed in 1u64..=64 {
        let data = pattern(1_048_577, seed);
        let candidate = chunk_all(&data, &params, &keys);
        if candidate.len() > 1 {
            over = data;
            chunks = candidate;
            break;
        }
    }
    assert!(!chunks.is_empty(), "no seed produced a cut over 1 MiB");
    assert!(chunks.len() > 1, "one_byte_over_1mib_uses_cdc");
    assert_eq!(concat(&chunks), over);
    assert!(
        chunks
            .iter()
            .all(|chunk| chunk.data.len() <= params.max_len as usize)
    );

    // file_grew_after_stat_uses_cdc: the size rule follows the bytes actually
    // read, not a stale size hint, so no chunk can exceed the reader's cap.
    let grown = pattern(9 * 1_048_576, 3);
    let stale_hint = chunk_reader(Cursor::new(&grown), 10, &params, &keys, &id_key())
        .collect::<io::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        stale_hint,
        chunk_all(&grown, &params, &keys),
        "file_grew_after_stat_uses_cdc"
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(16))]

    #[test]
    fn cdc_concat_equals_input(data in prop::collection::vec(any::<u8>(), 0..=1_200_000)) {
        let params = ChunkParams::default();
        let chunks = chunk_all(&data, &params, &keys());
        prop_assert_eq!(concat(&chunks), data);
        for (index, chunk) in chunks.iter().enumerate() {
            prop_assert!(chunk.data.len() <= params.max_len as usize);
            if index + 1 < chunks.len() {
                prop_assert!(chunk.data.len() >= params.min_len as usize);
            }
            prop_assert_eq!(chunk.id, id_key().for_chunk(&chunk.data));
        }
    }
}

#[test]
fn insert_near_start_changes_few_chunks() {
    let len = scale(8 * 1024 * 1024, 40 * 1024 * 1024);
    let data = pattern(len, 7);
    let params = ChunkParams::default();
    let before = chunk_all(&data, &params, &keys());

    let mut changed = data.clone();
    changed.splice(10..10, vec![0xab; 100]);
    let after = chunk_all(&changed, &params, &keys());

    let before_ids: HashSet<_> = before.iter().map(|chunk| chunk.id).collect();
    let kept = after
        .iter()
        .filter(|chunk| before_ids.contains(&chunk.id))
        .count();
    let ratio = kept as f64 / before.len() as f64;
    assert!(
        ratio >= 0.8,
        "only {kept}/{} chunks survived an insert near the start",
        before.len()
    );
    assert_eq!(concat(&after), changed);
}

#[test]
fn boundaries_depend_on_key() {
    let len = scale(8 * 1024 * 1024, 40 * 1024 * 1024);
    let data = pattern(len, 11);
    let params = ChunkParams::default();
    let first: Vec<usize> = chunk_all(&data, &params, &keys())
        .iter()
        .map(|chunk| chunk.data.len())
        .collect();
    let second: Vec<usize> = chunk_all(&data, &params, &second_keys())
        .iter()
        .map(|chunk| chunk.data.len())
        .collect();
    assert_ne!(first, second, "cut points must depend on the key");
}

#[test]
fn length_distribution() {
    let len = scale(64 * 1024 * 1024, 256 * 1024 * 1024);
    let params = ChunkParams::default();
    let keys = keys();
    let mut lengths = Vec::new();
    for chunk in chunk_reader(
        PatternReader::new(len, 13),
        len as u64,
        &params,
        &keys,
        &id_key(),
    ) {
        lengths.push(chunk.unwrap().data.len());
    }

    assert!(lengths.len() > 20);
    let last = lengths.pop().unwrap();
    for length in &lengths {
        assert!(
            (*length as u32) >= params.min_len && (*length as u32) <= params.max_len,
            "chunk length {length} outside [{}, {}]",
            params.min_len,
            params.max_len
        );
    }
    assert!((last as u32) <= params.max_len);
    let total: usize = lengths.iter().sum::<usize>() + last;
    let mean = total as f64 / (lengths.len() + 1) as f64;
    let expected = f64::from(params.min_len) + params.lambda() as f64;
    assert!(
        (mean - expected).abs() / expected <= 0.10,
        "mean chunk length {mean:.0} vs expected {expected:.0}"
    );
}

#[test]
fn cdc_golden_boundaries() {
    let mut data = vec![0u8; 24 * 1024 * 1024];
    let mut rng = ChaCha8Rng::seed_from_u64(0x007e_571d);
    rng.fill_bytes(&mut data);
    let params = ChunkParams::default();
    let chunks = chunk_all(&data, &params, &keys());
    let mut offset = 0usize;
    let boundaries: Vec<String> = chunks
        .iter()
        .map(|chunk| {
            let line = format!("{offset}:{}", chunk.data.len());
            offset += chunk.data.len();
            line
        })
        .collect();
    assert_eq!(offset, data.len(), "boundaries must cover the whole buffer");
    insta::assert_snapshot!(boundaries.join("\n"));
}

#[test]
fn chunk_keys_validation() {
    assert_eq!(
        ChunkKeys::from_parts(0, [0; 32]).unwrap_err(),
        ChunkKeyError::ZeroPolynomial
    );
    assert_eq!(
        ChunkKeys::from_parts(tidepack_chunk::field::P, [0; 32]).unwrap_err(),
        ChunkKeyError::PolynomialOutOfField
    );
    assert!(ChunkKeys::from_parts(1, [0; 32]).is_ok());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn compress_roundtrip(data in prop::collection::vec(any::<u8>(), 0..=100_000)) {
        let compressed = compress(&data).unwrap();
        let back = decompress(&compressed.bytes, compressed.compression, data.len(), MAX_META_OBJECT).unwrap();
        prop_assert_eq!(back, data);
    }
}

#[test]
fn incompressible_stored_raw() {
    let data = pattern(64 * 1024, 19);
    let compressed = compress(&data).unwrap();
    assert_eq!(compressed.compression, Compression::None);
    assert_eq!(compressed.bytes, data);
}

#[test]
fn decompress_rejects_wrong_length() {
    let compressed = compress(b"hello").unwrap();
    for raw_len in [4, 6] {
        assert!(
            decompress(
                &compressed.bytes,
                compressed.compression,
                raw_len,
                MAX_META_OBJECT
            )
            .is_err()
        );
    }
    assert!(
        decompress(
            &compressed.bytes,
            compressed.compression,
            5,
            MAX_META_OBJECT
        )
        .is_ok()
    );
}

#[test]
fn decompress_rejects_over_cap() {
    let compressed = compress(b"hello").unwrap();
    assert!(
        decompress(&compressed.bytes, compressed.compression, 5, 2).is_err(),
        "a declared length over the cap must be rejected before decompressing"
    );
}

#[test]
fn dedupe_report_counts_repeats() {
    let dir = tempfile::tempdir().unwrap();
    let data = pattern(3 * 1024 * 1024, 23);
    std::fs::write(dir.path().join("one.bin"), &data).unwrap();
    std::fs::write(dir.path().join("two.bin"), &data).unwrap();

    let report =
        tidepack_chunk::dedupe_report(dir.path(), &ChunkParams::default(), &keys(), &id_key())
            .unwrap();

    assert_eq!(report.files, 2);
    assert_eq!(report.bytes, 2 * data.len() as u64);
    assert!(report.unique_bytes < report.bytes * 3 / 5);
    assert!(report.unique_chunks >= 1);
    assert!(report.chunk_secs >= 0.0);
}
