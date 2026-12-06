#!/usr/bin/env bash
# bench/run.sh — measure Tidepack on the workloads in workloads.toml and
# write raw results under bench/results/ (hyperfine JSON per section plus
# bench/work/measurements-<name>.json side measurements). bench/report.py
# turns those into the Markdown results file.
#
# Usage: bench/run.sh [--only NAME]   (NAME: rust, python, nextjs)
# Env:   TIDEPACK_BIN (default target/release/tidepack)
#        BENCH_ENGINE=0 to skip the engine/chunker/keyed-id/padding modes
#        BENCH_TMP   (default /tmp/opencode/tidepack-bench-remote)
set -euo pipefail

cd "$(dirname "$0")/.."
ROOT="$PWD"
BIN="${TIDEPACK_BIN:-$ROOT/target/release/tidepack}"
export TIDEPACK_BIN="$BIN"
BENCH_TMP="${BENCH_TMP:-/tmp/opencode/tidepack-bench-remote}"
RAW="$ROOT/bench/results/raw"
mkdir -p "$RAW" "$BENCH_TMP" "$ROOT/bench/work/stores"

ONLY=""
if [ "${1:-}" = "--only" ]; then ONLY="${2:?--only needs a name}"; fi

if [ ! -x "$BIN" ]; then
  echo "building release tidepack..."
  cargo build --release -p tidepack-cli
fi
command -v hyperfine >/dev/null || { echo "hyperfine not found on PATH (bench/run.sh needs it)"; exit 1; }

hf() { # hf <section-file> <name> <runs> <prepare> <command...>
  local file="$1" name="$2" runs="$3" prepare="$4"; shift 4
  echo "== hyperfine $name ($runs runs)"
  local verbose=()
  [ "${BENCH_VERBOSE:-0}" = "1" ] && verbose=(--show-output)
  hyperfine --shell=bash --runs "$runs" --prepare "$prepare" --export-json "$RAW/$file" \
    "${verbose[@]}" -n "$name" "$*"
}

pick_touch() { # pick_touch <ws> <name> -> path relative to ws
  case "$2" in
    rust)   for f in crates/core/main.rs src/main.rs src/lib.rs; do [ -f "$1/$f" ] && { echo "$f"; return; }; done ;;
    python) for f in httpx/__init__.py httpx/_client.py; do [ -f "$1/$f" ] && { echo "$f"; return; }; done ;;
    nextjs) for f in src/app/page.tsx app/page.tsx src/app/page.jsx; do [ -f "$1/$f" ] && { echo "$f"; return; }; done ;;
  esac
  echo "README.md"
}

ignored_for() {
  case "$1" in
    rust)   echo '"target"' ;;
    python) echo '".venv"' ;;
    nextjs) echo '"node_modules", ".next"' ;;
  esac
}

setup_store_env() { # setup_store_env <name>
  export TIDEPACK_HOME="$ROOT/bench/work/stores/$1/home"
  export TIDEPACK_CONFIG_DIR="$ROOT/bench/work/stores/$1/config"
  export TIDEPACK_STATE_DIR="$ROOT/bench/work/stores/$1/state"
  # Agent session dirs must be bench-local: inheriting the developer's
  # real ~/.claude makes hook snaps scan real project history.
  export CLAUDE_CONFIG_DIR="$ROOT/bench/work/stores/$1/claude"
  export CODEX_HOME="$ROOT/bench/work/stores/$1/codex"
}

init_fresh() { # init_fresh <ws> <name> — fresh store + include config
  local ws="$1" name="$2"
  rm -rf "$TIDEPACK_HOME" "$ws/.tidepack.toml"
  (cd "$ws" && "$BIN" init --name "$name" >/dev/null)
  python3 "$ROOT/bench/fixconfig.py" "$ws/.tidepack.toml" "$(ignored_for "$name")"
}

ensure_baseline() { # ensure_baseline <ws> <name>
  init_fresh "$1" "$2"
  (cd "$1" && "$BIN" snap -m baseline >/dev/null)
}

json_field() { # json_field <json-on-stdin> <field>
  python3 -c 'import json,sys; print(json.load(sys.stdin)["'"$1"'"])'
}

measure_workload() {
  local name="$1"
  local ws="$ROOT/bench/work/$name"
  if [ ! -f "$ws/.fetched" ]; then
    bash bench/fetch.sh --only "$name"
  fi
  local touch_rel; touch_rel="$(pick_touch "$ws" "$name")"
  setup_store_env "$name"
  echo "=== workload $name (touch: $touch_rel)"

  # --- side measurements: sizes and push bytes (needs a baseline store)
  ensure_baseline "$ws" "$name"
  local remote_url="file://$BENCH_TMP/remote-$name"
  rm -rf "$BENCH_TMP/remote-$name"
  (cd "$ws" && "$BIN" remote add store "$remote_url" >/dev/null)
  local push1 push2 second_pct store_bytes ws_bytes
  push1="$(cd "$ws" && "$BIN" push store --json)"
  echo bench-change >> "$ws/$touch_rel"
  (cd "$ws" && "$BIN" snap -m bench >/dev/null)
  push2="$(cd "$ws" && "$BIN" push store --json)"
  local p1 p2
  p1="$(printf '%s' "$push1" | json_field bytes_sent)"
  p2="$(printf '%s' "$push2" | json_field bytes_sent)"
  second_pct="$(python3 -c "print(100.0 * $p2 / $p1 if $p1 else 0.0)")"
  store_bytes="$(du -sb "$TIDEPACK_HOME" | cut -f1)"
  ws_bytes="$(du -sb "$ws" | cut -f1)"
  echo "push bytes: first=$p1 second=$p2 ($second_pct%)"

  # rsync first/second bytes (same folder shape, default settings)
  local rsync_to="$ROOT/bench/work/rsync-$name"
  rm -rf "$rsync_to"
  local rsync1 rsync2
  rsync1="$(rsync -a --stats "$ws/" "$rsync_to/" | awk '/Total bytes sent:/ {print $4}')"
  echo bench-change-rsync >> "$ws/$touch_rel"
  rsync2="$(rsync -a --stats "$ws/" "$rsync_to/" | awk '/Total bytes sent:/ {print $4}')"

  # restic priming is done inside the hyperfine sections below.

  # --- hyperfine sections
  local append_touch="echo bench-change >> '$touch_rel'"

  init_fresh "$ws" "$name"
  (cd "$ws" && hf "$name-first-snap.json" "$name first snap" 3 \
    "rm -rf \"$TIDEPACK_HOME\"; rm -f .tidepack.toml; \"$BIN\" init --name $name >/dev/null; python3 '$ROOT/bench/fixconfig.py' .tidepack.toml '$(ignored_for "$name")'" \
    "\"$BIN\" snap -m bench")
  # first-snap prepare re-inits (with include config); make sure the
  # config it leaves behind carries the include section for later runs.

  ensure_baseline "$ws" "$name"
  (cd "$ws" && hf "$name-next-snap.json" "$name next snap (1 file changed)" 10 \
    "$append_touch" "\"$BIN\" snap -m bench")

  ensure_baseline "$ws" "$name"
  local hook_cmd="printf '{\"cwd\":\"$ws\",\"session_id\":\"bench\"}\\n' | \"$BIN\" snap --hook claude --quiet"
  (cd "$ws" && hf "$name-hook-snap.json" "$name hook snap (1 file changed)" 10 \
    "$append_touch" "$hook_cmd")

  if [ "$name" = "rust" ]; then
    # Recorded, no budget (plan 22): a rebuild rewrites a 100 MB binary
    # and the hook snap chunks the new copy.
    ensure_baseline "$ws" "$name"
    (cd "$ws" && hf "$name-hook-rebuild.json" "$name hook snap (100 MB binary rewritten)" 3 \
      "python3 -c \"import os, pathlib; pathlib.Path('bench-blob.bin').write_bytes(os.urandom(100_000_000))\"" \
      "$hook_cmd")
    rm -f "$ws/bench-blob.bin"
  fi

  ensure_baseline "$ws" "$name"
  # Pin the restore target: `restore @` would resolve to the previous
  # iteration's pre-restore auto-snapshot (of the emptied folder).
  local base_id
  base_id="$(cd "$ws" && "$BIN" log -n 1 --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["snapshots"][0]["id"])')"
  (cd "$ws" && hf "$name-restore.json" "$name restore to empty folder" 3 \
    "find . -mindepth 1 -maxdepth 1 ! -name .tidepack.toml ! -name .fetched -exec rm -rf {} +" \
    "\"$BIN\" restore '$base_id'")

  ensure_baseline "$ws" "$name"
  local fork_to="$ROOT/bench/work/fork-$name"
  (cd "$ws" && hf "$name-fork.json" "$name fork" 3 \
    "rm -rf '$fork_to'" "bash '$ROOT/bench/fork-bench.sh' '$fork_to'")
  local fork_bytes="0"
  [ -d "$fork_to" ] && fork_bytes="$(du -sb "$fork_to" | cut -f1)"

  if git -C "$ws" rev-parse --git-dir >/dev/null 2>&1; then
    local wt_to="$ROOT/bench/work/worktree-$name"
    (cd "$ws" && hf "$name-worktree.json" "$name git worktree add" 3 \
      "rm -rf '$wt_to'; git worktree prune" "git worktree add '$wt_to' HEAD")
    (cd "$ws" && git worktree remove --force "$wt_to" >/dev/null 2>&1 || true)
  fi

  local cp_to="$ROOT/bench/work/cp-$name"
  (cd "$ws" && hf "$name-cp.json" "$name cp -r --reflink=auto" 3 \
    "rm -rf '$cp_to'" "cp -r --reflink=auto '$ws' '$cp_to'")
  local cp_bytes="0"
  [ -d "$cp_to" ] && cp_bytes="$(du -sb "$cp_to" | cut -f1)"
  rm -rf "$cp_to"

  # rsync timings
  local rsync_t="$ROOT/bench/work/rsync-timing-$name"
  (cd "$ws" && hf "$name-rsync-first.json" "$name rsync first" 3 \
    "rm -rf '$rsync_t'" "rsync -a '$ws/' '$rsync_t/'")
  (cd "$ws" && hf "$name-rsync-second.json" "$name rsync second (1 file changed)" 3 \
    "$append_touch" "rsync -a '$ws/' '$rsync_t/'")

  # restic timings (default settings; password is a throwaway bench value)
  export RESTIC_REPOSITORY="$ROOT/bench/work/restic-$name"
  export RESTIC_PASSWORD="bench"
  (cd "$ws" && hf "$name-restic-first.json" "$name restic backup first" 3 \
    "rm -rf '$RESTIC_REPOSITORY'; restic init -q" "restic backup -q '$ws'")
  restic snapshots -q >/dev/null 2>&1 || restic backup -q "$ws"
  (cd "$ws" && hf "$name-restic-second.json" "$name restic backup second (1 file changed)" 3 \
    "$append_touch" "restic backup -q '$ws'")
  local restic_bytes="0"
  [ -d "$RESTIC_REPOSITORY" ] && restic_bytes="$(du -sb "$RESTIC_REPOSITORY" | cut -f1)"
  unset RESTIC_REPOSITORY RESTIC_PASSWORD

  # --- write side measurements
  python3 - "$name" "$touch_rel" "$p1" "$p2" "$second_pct" "$store_bytes" "$ws_bytes" \
    "$rsync1" "$rsync2" "$fork_bytes" "$cp_bytes" "$restic_bytes" <<'PY'
import json, pathlib, sys
(name, touch, p1, p2, pct, store_b, ws_b, r1, r2, fork_b, cp_b, restic_b) = sys.argv[1:]
out = {
    "workload": name,
    "touch_file": touch,
    "push_first_bytes": int(p1),
    "push_second_bytes": int(p2),
    "push_second_pct": float(pct),
    "store_bytes": int(store_b),
    "workspace_bytes": int(ws_b),
    "rsync_first_bytes": int(r1.replace(",", "")),
    "rsync_second_bytes": int(r2.replace(",", "")),
    "fork_target_bytes": int(fork_b),
    "cp_target_bytes": int(cp_b),
    "restic_repo_bytes": int(restic_b),
}
path = pathlib.Path("bench/work") / f"measurements-{name}.json"
path.write_text(json.dumps(out, indent=2) + "\n")
print(f"wrote {path}")
PY
}

measure_rescan() {
  echo "=== rescan check (100,000 unchanged files)"
  local rd="$ROOT/bench/work/rescan"
  if [ ! -d "$rd" ]; then
    python3 - "$rd" <<'PY'
import pathlib, sys
root = pathlib.Path(sys.argv[1])
for d in range(100):
    sub = root / f"dir{d:03d}"
    sub.mkdir(parents=True, exist_ok=True)
    for f in range(1000):
        (sub / f"file{f:04d}.txt").write_text(f"content {d} {f}\n" * 4)
PY
  fi
  export TIDEPACK_HOME="$ROOT/bench/work/stores/rescan/home"
  export TIDEPACK_CONFIG_DIR="$ROOT/bench/work/stores/rescan/config"
  export TIDEPACK_STATE_DIR="$ROOT/bench/work/stores/rescan/state"
  export CLAUDE_CONFIG_DIR="$ROOT/bench/work/stores/rescan/claude"
  export CODEX_HOME="$ROOT/bench/work/stores/rescan/codex"
  rm -rf "$TIDEPACK_HOME" "$rd/.tidepack.toml"
  (cd "$rd" && "$BIN" init --name rescan >/dev/null && "$BIN" snap -m baseline >/dev/null)
  (cd "$rd" && hf "rescan.json" "rescan 100000 unchanged files (no-change snap)" 5 \
    "true" "\"$BIN\" snap -m bench")
}

run_bench_modes() {
  if [ "${BENCH_ENGINE:-1}" = "0" ]; then
    echo "== skipping engine/chunker/keyed-id/padding (BENCH_ENGINE=0)"
    return
  fi
  local bench="$ROOT/bench/engine/target/release/tidepack-bench"
  if [ ! -x "$bench" ]; then
    cargo build --release --manifest-path bench/engine/Cargo.toml
  fi
  echo "== engine comparison (real disk under bench/work)"
  "$bench" engine --dir "$ROOT/bench/work/engine-out" --chunks 60000 --runs 5 > "$RAW/engine.json"
  echo "== chunker speed (1 GiB)"
  "$bench" chunker --bytes 1073741824 --runs 3 > "$RAW/chunker.json"
  echo "== keyed id timing"
  "$bench" keyed-id --iters 1000000 > "$RAW/keyed-id.json"
  echo "== padding overhead"
  "$bench" padding --dir "$ROOT/bench/work/padding-out" > "$RAW/padding.json"
}

for name in rust python nextjs; do
  if [ -n "$ONLY" ] && [ "$ONLY" != "$name" ]; then continue; fi
  measure_workload "$name"
done

if [ -z "$ONLY" ]; then
  measure_rescan
fi
run_bench_modes

python3 - "$ROOT" <<'PY'
import json, pathlib, platform, subprocess, sys
root = pathlib.Path(sys.argv[1])
def ver(cmd):
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=30).stdout.strip().splitlines()[0]
    except Exception:
        return "not found"
meta = {
    "tidepack_version": ver([str(root / "target/release/tidepack"), "--version"]),
    "tidepack_commit": ver(["git", "rev-parse", "HEAD"]),
    "hyperfine": ver(["hyperfine", "--version"]),
    "rsync": ver(["rsync", "--version"]),
    "restic": ver(["restic", "version"]),
    "git": ver(["git", "--version"]),
    "rustc": ver(["rustc", "--version"]),
    "python": platform.python_version(),
}
(root / "bench/work/measurements-meta.json").write_text(json.dumps(meta, indent=2) + "\n")
print("wrote bench/work/measurements-meta.json")
PY

echo "raw results in $RAW; side measurements in bench/work/"
echo "next: python3 bench/report.py"
