#!/usr/bin/env bash
# bench/fork-bench.sh <target-dir>
# Forks with a fresh ref name per invocation. bench/run.sh needs this
# because hyperfine expands its command string once, so shell tricks
# like $$ or $RANDOM in the command itself stay constant across runs
# and the second fork would collide with the first one's ref.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
bin="${TIDEPACK_BIN:-$root/target/release/tidepack}"
exec "$bin" fork "benchfork-$(date +%s%N)" --to "$1"
