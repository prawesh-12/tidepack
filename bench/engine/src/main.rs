//! Tidepack benchmark harness (bench-only; never shipped in the binary).
//!
//! Modes:
//! - `engine`: the §8.5 storage-engine comparison, re-run in Rust (A:
//!   all in SQLite blobs; B: packs + SQLite index, the shipped store).
//! - `chunker`: §3b keyed Chk-PHTE vs FastCDC v2020, MB/s on one core.
//! - `keyed-id`: §3b blake3 keyed_hash vs hash, ns per call.
//! - `padding`: §3b stored vs plaintext for incompressible input
//!   (sealing + Padmé padding; compression is ~0 there).
//! - `threshold`: §3 snap a tree into a fresh store built with given
//!   chunk parameters; report stored bytes, chunk count, meta.db size,
//!   wall time and chunker time.
//!
//! Every mode prints one JSON object on stdout.

use std::collections::HashMap;
use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tidepack_chunk::{ChunkKeys, ChunkParams, chunk_reader};
use tidepack_core::{ObjectKind, Paths};
use tidepack_store::{InitParams, Store};

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map_or("engine", String::as_str);
    let flags = parse_flags(&args[1..])?;
    let out = match mode {
        "engine" => engine(&flags)?,
        "chunker" => chunker(&flags)?,
        "keyed-id" => keyed_id(&flags)?,
        "padding" => padding(&flags)?,
        "threshold" => threshold(&flags)?,
        other => bail!("unknown mode {other:?} (engine, chunker, keyed-id, padding, threshold)"),
    };
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

fn parse_flags(args: &[String]) -> Result<HashMap<String, String>> {
    let mut flags = HashMap::new();
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let Some(key) = flag.strip_prefix("--") else {
            bail!("expected --flag, got {flag:?}");
        };
        let value = iter.next().with_context(|| format!("--{key} needs a value"))?;
        flags.insert(key.to_owned(), value.clone());
    }
    Ok(flags)
}

fn flag_str<'a>(flags: &'a HashMap<String, String>, key: &str, default: &'a str) -> &'a str {
    flags.get(key).map_or(default, String::as_str)
}

fn flag_u64(flags: &HashMap<String, String>, key: &str, default: u64) -> Result<u64> {
    match flags.get(key) {
        None => Ok(default),
        Some(text) => text
            .parse()
            .with_context(|| format!("--{key} value {text:?} is not a number")),
    }
}

/// SplitMix64: small deterministic RNG for generated workloads.
struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

fn dir_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(path) = stack.pop() {
        for entry in fs::read_dir(&path).with_context(|| format!("read_dir {}", path.display()))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else {
                total += entry.metadata()?.len();
            }
        }
    }
    Ok(total)
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = values.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        values[n / 2]
    } else {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    }
}

/// One generated chunk: compressible (a seeded 64-byte pattern repeated,
/// with a per-KiB tweak so chunks differ) with a size averaging ~6.5 KiB.
fn gen_chunk(seed: u64, size: usize) -> Vec<u8> {
    let mut rng = Rng(seed);
    let mut pattern = [0u8; 64];
    for byte in &mut pattern {
        *byte = b'a' + (rng.below(26) as u8);
    }
    let mut data = Vec::with_capacity(size);
    let mut tweak = (rng.below(26) as u8) + b'a';
    while data.len() < size {
        let take = (size - data.len()).min(1024);
        for i in 0..take {
            data.push(if i % 64 == 0 { tweak } else { pattern[i % 64] });
        }
        tweak = tweak.wrapping_add(1);
        if tweak > b'z' {
            tweak = b'a';
        }
    }
    data
}

fn gen_workload(count: usize, seed: u64) -> Vec<Vec<u8>> {
    let mut rng = Rng(seed);
    (0..count)
        .map(|i| {
            let size = 1024 + (rng.below(11 * 1024) as usize);
            gen_chunk(seed ^ (i as u64).wrapping_mul(0xD1B5_4A32_D192_ED03), size)
        })
        .collect()
}

fn test_paths(root: &Path) -> Paths {
    Paths::new(
        root.join("home"),
        root.join("config"),
        root.join("state"),
        root.join("claude"),
        root.join("codex"),
    )
}

fn fresh_store(root: &Path, chunk: ChunkParams) -> Result<Store> {
    if root.exists() {
        fs::remove_dir_all(root)?;
    }
    fs::create_dir_all(root)?;
    let identity = age::pq::Identity::generate();
    Store::init(
        &test_paths(root),
        InitParams {
            workspace_name: "bench".to_owned(),
            chunk,
            recipients: vec![Box::new(identity.to_public())],
        },
    )
    .context("init bench store")
}

// ---------------------------------------------------------------------
// engine: A (all in SQLite) vs B (packs + SQLite index, as shipped)

struct EngineRun {
    write_ms: f64,
    random_read_ms: f64,
    sequential_read_ms: f64,
    disk_bytes: u64,
}

fn engine_a(dir: &Path, chunks: &[Vec<u8>], seed: u64) -> Result<EngineRun> {
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    fs::create_dir_all(dir)?;
    let db_path = dir.join("blobs.db");
    let started = Instant::now();
    let mut conn = Connection::open(&db_path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    conn.execute_batch(
        "CREATE TABLE blobs(id BLOB PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID;",
    )?;
    let mut ids: Vec<Vec<u8>> = Vec::with_capacity(chunks.len());
    for batch in chunks.chunks(1000) {
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare("INSERT INTO blobs(id, data) VALUES (?1, ?2)")?;
            for chunk in batch {
                let id = blake3::hash(chunk).as_bytes().to_vec();
                stmt.execute(params![id, chunk])?;
                ids.push(id);
            }
        }
        tx.commit()?;
    }
    let write_ms = started.elapsed().as_secs_f64() * 1000.0;

    let mut order: Vec<usize> = (0..ids.len()).collect();
    let mut rng = Rng(seed ^ 0x5EED);
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below((i + 1) as u64) as usize);
    }
    let started = Instant::now();
    {
        let mut stmt = conn.prepare("SELECT data FROM blobs WHERE id = ?1")?;
        for &idx in &order {
            let len = stmt.query_row([&ids[idx]], |row| row.get::<_, Vec<u8>>(0))?.len();
            anyhow::ensure!(len == chunks[idx].len(), "engine A read length mismatch");
        }
    }
    let random_read_ms = started.elapsed().as_secs_f64() * 1000.0;

    let started = Instant::now();
    {
        let mut stmt = conn.prepare("SELECT data FROM blobs WHERE id = ?1")?;
        for (idx, id) in ids.iter().enumerate() {
            let len = stmt.query_row([id], |row| row.get::<_, Vec<u8>>(0))?.len();
            anyhow::ensure!(len == chunks[idx].len(), "engine A read length mismatch");
        }
    }
    let sequential_read_ms = started.elapsed().as_secs_f64() * 1000.0;
    drop(conn);
    Ok(EngineRun {
        write_ms,
        random_read_ms,
        sequential_read_ms,
        disk_bytes: dir_bytes(dir)?,
    })
}

fn engine_b(dir: &Path, chunks: &[Vec<u8>], seed: u64) -> Result<EngineRun> {
    let store = fresh_store(dir, ChunkParams::default())?;
    let started = Instant::now();
    let mut ids = Vec::with_capacity(chunks.len());
    for batch in chunks.chunks(1000) {
        let txn = store.begin_write()?;
        for chunk in batch {
            ids.push(txn.put(ObjectKind::Chunk, chunk)?);
        }
        txn.commit(tidepack_store::CommitRequest::default())?;
    }
    let write_ms = started.elapsed().as_secs_f64() * 1000.0;

    let mut order: Vec<usize> = (0..ids.len()).collect();
    let mut rng = Rng(seed ^ 0x5EED);
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below((i + 1) as u64) as usize);
    }
    let started = Instant::now();
    for &idx in &order {
        let plain = store.get(&ids[idx])?;
        anyhow::ensure!(plain.len() == chunks[idx].len(), "engine B read length mismatch");
    }
    let random_read_ms = started.elapsed().as_secs_f64() * 1000.0;

    // Put order is pack order for the sequential writer.
    let started = Instant::now();
    for (idx, id) in ids.iter().enumerate() {
        let plain = store.get(id)?;
        anyhow::ensure!(plain.len() == chunks[idx].len(), "engine B read length mismatch");
    }
    let sequential_read_ms = started.elapsed().as_secs_f64() * 1000.0;
    Ok(EngineRun {
        write_ms,
        random_read_ms,
        sequential_read_ms,
        disk_bytes: dir_bytes(dir)?,
    })
}

fn engine(flags: &HashMap<String, String>) -> Result<Value> {
    let dir = PathBuf::from(flag_str(flags, "dir", "bench/work/engine"));
    let chunks_n = flag_u64(flags, "chunks", 60_000)? as usize;
    let runs = flag_u64(flags, "runs", 5)? as usize;
    let seed = flag_u64(flags, "seed", 42)?;
    let chunks = gen_workload(chunks_n, seed);
    let plaintext_bytes: u64 = chunks.iter().map(|c| c.len() as u64).sum();
    fs::create_dir_all(&dir)?;
    let mut a_runs = Vec::new();
    let mut b_runs = Vec::new();
    for run in 0..runs {
        let a = engine_a(&dir.join(format!("a-{run}")), &chunks, seed)?;
        a_runs.push(json!({
            "write_ms": a.write_ms,
            "random_read_ms": a.random_read_ms,
            "sequential_read_ms": a.sequential_read_ms,
            "disk_bytes": a.disk_bytes,
        }));
        let b = engine_b(&dir.join(format!("b-{run}")), &chunks, seed)?;
        b_runs.push(json!({
            "write_ms": b.write_ms,
            "random_read_ms": b.random_read_ms,
            "sequential_read_ms": b.sequential_read_ms,
            "disk_bytes": b.disk_bytes,
        }));
    }
    let med = |runs: &[Value], key: &str| -> f64 {
        median(runs.iter().map(|r| r[key].as_f64().unwrap_or(0.0)).collect())
    };
    let median_a = json!({
        "write_ms": med(&a_runs, "write_ms"),
        "random_read_ms": med(&a_runs, "random_read_ms"),
        "sequential_read_ms": med(&a_runs, "sequential_read_ms"),
        "disk_bytes": med(&a_runs, "disk_bytes"),
    });
    let median_b = json!({
        "write_ms": med(&b_runs, "write_ms"),
        "random_read_ms": med(&b_runs, "random_read_ms"),
        "sequential_read_ms": med(&b_runs, "sequential_read_ms"),
        "disk_bytes": med(&b_runs, "disk_bytes"),
    });
    Ok(json!({
        "mode": "engine",
        "chunks": chunks_n,
        "plaintext_bytes": plaintext_bytes,
        "avg_chunk_bytes": plaintext_bytes as f64 / chunks_n.max(1) as f64,
        "seed": seed,
        "runs": runs,
        "a_sqlite_blobs": { "runs_detail": a_runs, "median": median_a },
        "b_packs": { "runs_detail": b_runs, "median": median_b },
    }))
}

fn bench_keys() -> (ChunkKeys, tidepack_core::IdKey) {
    let keys = ChunkKeys::from_parts(0x0123_4567_89ab_cdef_0123_4567_89ab_cdef, [0x24; 32])
        .expect("fixed bench chunk keys are valid");
    (
        keys,
        tidepack_core::IdKey::from_bytes([0x42; 32], tidepack_core::IdVersion::KindV2),
    )
}

fn chunker(flags: &HashMap<String, String>) -> Result<Value> {
    let bytes = flag_u64(flags, "bytes", 1 << 30)? as usize;
    let runs = flag_u64(flags, "runs", 3)? as usize;
    // A realistic 1 GiB buffer: seeded 64 KiB blocks of text-like data,
    // each tweaked, repeated to fill the buffer.
    let mut rng = Rng(0xC0FFEE);
    let mut block = Vec::with_capacity(64 * 1024);
    while block.len() < 64 * 1024 {
        block.push(b'a' + (rng.below(26) as u8));
    }
    let mut data = Vec::with_capacity(bytes);
    let mut tweak = b'a';
    while data.len() < bytes {
        let take = (bytes - data.len()).min(block.len());
        let pos = data.len();
        data.extend_from_slice(&block[..take]);
        if take > 0 {
            data[pos] = tweak;
        }
        tweak = if tweak >= b'z' { b'a' } else { tweak + 1 };
    }
    let params = ChunkParams::default();
    let (keys, id_key) = bench_keys();
    let mut ours_ms: Vec<f64> = Vec::new();
    let mut ours_chunks: Vec<usize> = Vec::new();
    for _ in 0..runs {
        let started = Instant::now();
        let mut count = 0usize;
        for chunk in chunk_reader(Cursor::new(&data), data.len() as u64, &params, &keys, &id_key) {
            let chunk = chunk?;
            std::hint::black_box(&chunk.data);
            count += 1;
        }
        ours_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        ours_chunks.push(count);
    }
    // FastCDC v2020 with the same min/avg/max shape as our defaults:
    // min 256 KiB, expected ~768 KiB (min + lambda), max 4 MiB.
    let mut fast_ms: Vec<f64> = Vec::new();
    let mut fast_chunks: Vec<usize> = Vec::new();
    for _ in 0..runs {
        let cdc = fastcdc::v2020::FastCDC::new(&data, 262_144, 786_432, 4_194_304);
        let started = Instant::now();
        let mut count = 0usize;
        for chunk in cdc {
            std::hint::black_box(chunk.length);
            count += 1;
        }
        fast_ms.push(started.elapsed().as_secs_f64() * 1000.0);
        fast_chunks.push(count);
    }
    let mbps = |ms: f64| bytes as f64 / (1024.0 * 1024.0) / (ms / 1000.0);
    Ok(json!({
        "mode": "chunker",
        "bytes": bytes,
        "runs": runs,
        "params": {
            "small_file_max": params.small_file_max,
            "min_len": params.min_len,
            "max_len": params.max_len,
            "lambda_log2": params.lambda_log2,
        },
        "phte_ms_per_run": ours_ms,
        "phte_chunks_per_run": ours_chunks,
        "phte_median_ms": median(ours_ms.clone()),
        "phte_mbps_per_core": mbps(median(ours_ms)),
        "fastcdc_ms_per_run": fast_ms,
        "fastcdc_chunks_per_run": fast_chunks,
        "fastcdc_median_ms": median(fast_ms.clone()),
        "fastcdc_mbps_per_core": mbps(median(fast_ms)),
    }))
}

fn keyed_id(flags: &HashMap<String, String>) -> Result<Value> {
    let size = flag_u64(flags, "size", 6656)? as usize;
    let iters = flag_u64(flags, "iters", 200_000)?;
    let mut rng = Rng(7);
    let mut data = vec![0u8; size];
    for byte in &mut data {
        *byte = (rng.next_u64() & 0xff) as u8;
    }
    let key = [0x42u8; 32];
    for _ in 0..10_000 {
        std::hint::black_box(blake3::keyed_hash(&key, &data));
        std::hint::black_box(blake3::hash(&data));
    }
    let started = Instant::now();
    for _ in 0..iters {
        std::hint::black_box(blake3::keyed_hash(&key, &data));
    }
    let keyed_ns = started.elapsed().as_secs_f64() * 1e9 / iters as f64;
    let started = Instant::now();
    for _ in 0..iters {
        std::hint::black_box(blake3::hash(&data));
    }
    let plain_ns = started.elapsed().as_secs_f64() * 1e9 / iters as f64;
    Ok(json!({
        "mode": "keyed-id",
        "size_bytes": size,
        "iters": iters,
        "keyed_ns_per_op": keyed_ns,
        "plain_ns_per_op": plain_ns,
    }))
}

fn padding(flags: &HashMap<String, String>) -> Result<Value> {
    let dir = PathBuf::from(flag_str(flags, "dir", "bench/work/padding"));
    let store = fresh_store(&dir, ChunkParams::default())?;
    // Incompressible input: uniform random bytes, so zstd stores them
    // almost verbatim and stored-minus-plain is sealing + padding.
    let sizes: [usize; 11] = [1, 63, 64, 65, 100, 255, 256, 1000, 4096, 65_536, 262_144];
    let mut plain_by_id: HashMap<tidepack_core::ObjectId, u64> = HashMap::new();
    let mut rng = Rng(0x9AD0);
    let txn = store.begin_write()?;
    for &size in &sizes {
        for _ in 0..4 {
            let mut data = vec![0u8; size];
            for byte in &mut data {
                *byte = (rng.next_u64() & 0xff) as u8;
            }
            let id = txn.put(ObjectKind::Chunk, &data)?;
            plain_by_id.insert(id, size as u64);
        }
    }
    txn.commit(tidepack_store::CommitRequest::default())?;
    let stored: HashMap<_, _> = store
        .db()
        .all_objects()?
        .into_iter()
        .map(|(id, _, len)| (id, u64::from(len)))
        .collect();
    let (mut plain_total, mut stored_total) = (0u64, 0u64);
    for (id, plain) in &plain_by_id {
        plain_total += *plain;
        stored_total += stored.get(id).copied().unwrap_or(0);
    }
    let detail: Vec<Value> = sizes
        .iter()
        .map(|&size| {
            let mut plain_sum = 0u64;
            let mut stored_sum = 0u64;
            for (id, plain) in &plain_by_id {
                if *plain == size as u64 {
                    plain_sum += *plain;
                    stored_sum += stored.get(id).copied().unwrap_or(0);
                }
            }
            json!({
                "size": size,
                "stored_per_object": stored_sum / 4,
                "overhead_pct": if plain_sum > 0 { (stored_sum as f64 / plain_sum as f64 - 1.0) * 100.0 } else { 0.0 },
            })
        })
        .collect();
    Ok(json!({
        "mode": "padding",
        "note": "stored vs plaintext for incompressible chunks: sealing + padding (compression ~0)",
        "plain_bytes": plain_total,
        "stored_bytes": stored_total,
        "overhead_pct": (stored_total as f64 / plain_total as f64 - 1.0) * 100.0,
        "by_size": detail,
    }))
}

fn threshold(flags: &HashMap<String, String>) -> Result<Value> {
    let tree = PathBuf::from(flag_str(flags, "dir", "bench/work/rust"));
    let store_dir = PathBuf::from(flag_str(flags, "store-dir", "bench/work/threshold-store"));
    let params = ChunkParams {
        small_file_max: flag_u64(flags, "small-file-max", 1_048_576)?,
        min_len: flag_u64(flags, "min-len", 262_144)? as u32,
        lambda_log2: flag_u64(flags, "lambda-log2", 19)? as u8,
        max_len: flag_u64(flags, "max-len", 4_194_304)? as u32,
        ..ChunkParams::default()
    };
    params.validate().map_err(|e| anyhow::anyhow!("invalid chunk params: {e}"))?;
    let store = fresh_store(&store_dir, params.clone())?;
    let (keys, id_key) = bench_keys();
    // The store was initialised with `params`, but its chunk keys are
    // random per repository. Chunk-boundary decisions must be comparable
    // across parameter sets, so files are chunked with the fixed bench
    // keys and the resulting plaintexts sealed into the store by id.
    let started = Instant::now();
    let mut chunker_time = Duration::ZERO;
    let mut files = 0u64;
    let mut plaintext_bytes = 0u64;
    let mut chunk_count = 0u64;
    let mut small_files = 0u64;
    let mut txn = store.begin_write()?;
    let mut pending: usize = 0;
    let mut walk: Vec<PathBuf> = vec![tree.clone()];
    let mut paths: Vec<PathBuf> = Vec::new();
    while let Some(path) = walk.pop() {
        let mut entries: Vec<PathBuf> = fs::read_dir(&path)?
            .map(|e| e.map(|e| e.path()))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                if entry.file_name().is_some_and(|n| n == ".git") {
                    continue;
                }
                walk.push(entry);
            } else {
                paths.push(entry);
            }
        }
    }
    paths.sort();
    for path in &paths {
        let Ok(meta) = fs::metadata(path) else { continue };
        if !meta.is_file() {
            continue;
        }
        files += 1;
        plaintext_bytes += meta.len();
        if meta.len() <= params.small_file_max {
            small_files += 1;
        }
        let Ok(data) = fs::read(path) else { continue };
        let chunk_start = Instant::now();
        let mut chunks: Vec<(tidepack_core::ObjectId, Vec<u8>)> = Vec::new();
        for chunk in chunk_reader(Cursor::new(&data), data.len() as u64, &params, &keys, &id_key) {
            let chunk = chunk?;
            chunks.push((chunk.id, chunk.data));
        }
        chunker_time += chunk_start.elapsed();
        for (id, bytes) in chunks {
            txn.put_with_id(id, ObjectKind::Chunk, &bytes)?;
            chunk_count += 1;
            pending += 1;
            if pending >= 1000 {
                txn.commit(tidepack_store::CommitRequest::default())?;
                txn = store.begin_write()?;
                pending = 0;
            }
        }
    }
    txn.commit(tidepack_store::CommitRequest::default())?;
    let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
    let objects = store.db().all_objects()?;
    let stored_bytes: u64 = objects.iter().map(|(_, _, len)| u64::from(*len)).sum();
    let mut meta_db_bytes = 0u64;
    let mut stack = vec![store_dir.clone()];
    while let Some(path) = stack.pop() {
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                stack.push(entry.path());
            } else if entry.file_name() == "meta.db" {
                meta_db_bytes = entry.metadata()?.len();
            }
        }
    }
    Ok(json!({
        "mode": "threshold",
        "tag": flag_str(flags, "tag", ""),
        "tree": tree.display().to_string(),
        "small_file_max": params.small_file_max,
        "min_len": params.min_len,
        "lambda_log2": params.lambda_log2,
        "max_len": params.max_len,
        "files": files,
        "small_files": small_files,
        "plaintext_bytes": plaintext_bytes,
        "chunks": chunk_count,
        "stored_entry_bytes": stored_bytes,
        "store_dir_bytes": dir_bytes(&store_dir)?,
        "meta_db_bytes": meta_db_bytes,
        "wall_ms": wall_ms,
        "chunker_ms": chunker_time.as_secs_f64() * 1000.0,
    }))
}
