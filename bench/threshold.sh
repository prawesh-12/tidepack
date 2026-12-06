#!/usr/bin/env bash
# bench/threshold.sh — dedupe-threshold study (§3).
#
# Checks out the 10 latest stable ripgrep release tags, builds each, and
# snaps the resulting tree (sources + target/) into a fresh store under
# three chunk-parameter sets, recording total stored bytes, chunk count,
# meta.db size, wall time and chunker time per (tag, parameters) run.
# Results append to bench/work/threshold-results.jsonl; bench/report.py
# renders the table. Re-running re-measures and appends; delete the
# jsonl to start over.
#
# Parameter sets are (small_file_max / min_len + lambda), with
# min_len = (min_len + lambda) / 2 and max_len pinned at 4 MiB:
#   256K/256K, 1M/768K (the shipped default), 4M/2M.
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT="$PWD"
STUDY="$ROOT/bench/work/ripgrep-study"
OUT="$ROOT/bench/work/threshold-results.jsonl"
BENCH="$ROOT/bench/engine/target/release/tidepack-bench"

if [ ! -x "$BENCH" ]; then
  cargo build --release --manifest-path bench/engine/Cargo.toml
fi
if [ ! -d "$STUDY/.git" ]; then
  git clone https://github.com/BurntSushi/ripgrep "$STUDY"
fi
git -C "$STUDY" fetch --quiet --tags origin

# Latest 10 stable-semver tags, newest first.
mapfile -t TAGS < <(git -C "$STUDY" tag --sort=-v:refname | grep -E '^[0-9]+\.[0-9]+\.[0-9]+$' | head -n 10)
echo "tags: ${TAGS[*]}"

while IFS='|' read -r label small minlen lambda; do
  echo "$label small=$small min=$minlen lambda=2^$lambda"
done <<'SETS'
256K/256K|262144|131072|17
1M/768K-default|1048576|262144|19
4M/2M|4194304|1048576|20
SETS

for tag in "${TAGS[@]}"; do
  echo "=== $tag"
  git -C "$STUDY" checkout --quiet "$tag"
  (cd "$STUDY" && cargo build --quiet)
  while IFS='|' read -r label small minlen lambda; do
    store_dir="$ROOT/bench/work/threshold-stores/$tag-$label"
    echo "  $label -> $store_dir"
    "$BENCH" threshold --dir "$STUDY" --store-dir "$store_dir" \
      --small-file-max "$small" --min-len "$minlen" --lambda-log2 "$lambda" \
      --tag "$tag" >> "$OUT.tmp"
    python3 - "$OUT.tmp" "$OUT" "$label" <<'PY'
import json, pathlib, sys
tmp, out, label = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), sys.argv[3]
data = json.loads(tmp.read_text())
data["params_label"] = label
with out.open("a") as fh:
    fh.write(json.dumps(data) + "\n")
tmp.unlink()
print(f"appended {label} {data.get('tag')} chunks={data.get('chunks')}")
PY
  done <<'SETS'
256K/256K|262144|131072|17
1M/768K-default|1048576|262144|19
4M/2M|4194304|1048576|20
SETS
done
echo "results in $OUT"
