# Chunking

Tidepack splits file content into chunks so that a small edit changes only a few of them. Chunk boundaries are a **keyed** function of the content: the same bytes cut at the same places for one repository, and at unrelated places for another. A storage server cannot recompute the boundaries, so it cannot fingerprint files from their cut points.

Status: **implemented**. Parameters below are part of the format.

## Size rule

```text
SMALL_FILE_MAX = 1_048_576 bytes (1 MiB)

size == 0                    gives zero chunks
size <= SMALL_FILE_MAX       gives one chunk, the whole file
size >  SMALL_FILE_MAX       gives Chk-PHTE with the parameters below
```

A small file costs one keyed hash and no chunker work. The size rule is key-independent, so every store makes the same decision at the 1 MiB boundary.

## Parameters

| Name | Value |
|---|---|
| algorithm | `phte-v1` |
| `min_len` | 262_144 (256 KiB) |
| `max_len` | 4_194_304 (4 MiB) |
| `lambda` | 2^19 (cut probability 1/λ at each position) |
| `window` | 64 bytes |

Chunk lengths are `min_len + X`, where `X` is geometric with mean `lambda` and capped at `max_len - min_len`. The mean chunk is about 768 KiB. The cap is hit with probability `e^-7.5 ≈ 0.06%`.

These values and the algorithm name are stored in `meta.db` at `init` and always read back from the store. A newer Tidepack with different defaults must not move boundaries in an existing repository.

## Chk-PHTE

The construction is Chk-PHTE from Truong, Merz, Scarlata, Günther and Paterson, *Breaking and Fixing Content-Defined Chunking* (CCS 2025), [ePrint 2025/558](https://eprint.iacr.org/2025/558).

```text
Field   F = integers mod p, p = 2^127 − 1
Keys    k_poly ∈ F \ {0}
        k_aes  = 32 bytes (AES-256)
btof(b) = b + 1                      byte 0..=255 gives field element 1..=256
ftob(u) = u as 16 bytes little-endian
K_TOP   = k_poly^(window − 1) mod p
T[b]    = btof(b) · K_TOP mod p      precomputed for all 256 bytes

Init()        u = 0, W = empty
Update(b)     if |W| == window: u = u − T[W.pop_front()]
              u = u · k_poly + btof(b)   (mod p)
              W.push_back(b)
Eval()        c = AES-256(k_aes, ftob(u))
              x = little-endian u64 of c[0..8]
              cut when (x & (lambda − 1)) == 0

chunk(data):
  i = 0
  while i < len(data):
    j = i + min_len
    if j >= len(data): emit data[i..]; break
    σ = Init()
    while j < len(data) and j − i < max_len and not Eval(σ):
      σ = Update(σ, data[j]); j += 1
    emit data[i..j]; i = j
```

The first `min_len` bytes of each chunk are skipped, exactly as in the paper. The window restarts empty at `i + min_len`, and `Eval` also runs on the initial state, so a chunk can end at exactly `min_len` with probability `1/lambda`.

Implementations may evaluate positions in batches and encrypt the resulting blocks in one `encrypt_blocks` call, as long as the boundaries are identical to the loop above. Tidepack encrypts 64 blocks at a time.

## Field arithmetic

Elements are `u128` in `[0, p)`. Multiplication splits each operand into two 64-bit halves, forms the 256-bit product and folds `2^127 ≡ 1 (mod p)` back until one conditional subtraction remains. Add and subtract reduce with masks, never branches. No `unsafe` and no floating point.

## Security

With `|F| = 2^127 − 1`, `window = 64` and `lambda = 2^19`, the paper's Theorem 4.5 bounds the advantage after `q` positions by the AES PRF advantage plus `q² · 63 / (2 · (2^127 − 1) · 2^19)`. For 1 TiB under one key that term is about `2^-62`.

This does not hide everything:

- identical plaintext chunks have identical ids and lengths;
- a file's total length follows from its chunks.

Padding ([encryption](encryption.md)) and packing ([pack format](pack.md)) reduce what a storage server sees. A server that cannot compute ids also cannot use the size rule to fingerprint small files.

## Compression

Each chunk is compressed once, when it is first stored:

```text
compressed = zstd::bulk::compress(data, 3)
if compressed.len() < data.len():  store compressed (flag 1)
else:                              store data as-is (flag 0)
```

Decompression takes the raw length from the authenticated sealed header and rejects output of any other length. The cap is `max_len` for chunks and 64 MiB for trees and snapshots, so a corrupt or hostile length cannot force a huge allocation. The compression flag and raw length travel inside the sealed object, not in the pack footer.
