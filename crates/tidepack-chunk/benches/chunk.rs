#![expect(
    clippy::expect_used,
    reason = "the benchmark fixture uses a fixed, valid key"
)]

use std::hint::black_box;
use std::io::Cursor;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use tidepack_chunk::{ChunkKeys, ChunkParams, chunk_reader};
use tidepack_core::IdKey;

fn fixed_data(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut bytes = vec![0u8; len];
    for chunk in bytes.chunks_mut(8) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let word = state.to_le_bytes();
        let take = chunk.len().min(8);
        chunk.copy_from_slice(&word[..take]);
    }
    bytes
}

fn chunk_1gib(criterion: &mut Criterion) {
    let data = fixed_data(1024 * 1024 * 1024);
    let params = ChunkParams::default();
    let keys = ChunkKeys::from_parts(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef, [0x24; 32])
        .expect("fixed test key");
    let id_key = IdKey::from_bytes([0x42; 32], tidepack_core::IdVersion::KindV2);

    let mut group = criterion.benchmark_group("chunk_1gib");
    group.throughput(Throughput::Bytes(data.len() as u64));
    group.sample_size(10);
    group.bench_function("phte-v1", |bencher| {
        bencher.iter(|| {
            let mut chunks = 0u64;
            for chunk in chunk_reader(
                black_box(Cursor::new(&data)),
                data.len() as u64,
                &params,
                &keys,
                &id_key,
            ) {
                chunks += chunk.expect("chunking 1 GiB").data.len() as u64;
            }
            assert_eq!(chunks, data.len() as u64);
        });
    });
    group.finish();
}

criterion_group!(benches, chunk_1gib);
criterion_main!(benches);
