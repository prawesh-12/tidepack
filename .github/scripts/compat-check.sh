#!/usr/bin/env bash
# Backwards-compatibility check (release gate, plan 25):
#
#   compat-check.sh <previous-release-binary> <new-binary>
#
# The previous release creates a store and pushes it to a file remote;
# the new build must verify, restore, pull and resume from it. Then the
# new build pushes a further snapshot and the previous release must
# pull it (old client against the new storage layout; over SSH the same
# exchange goes through the new `serve`, which this script does not
# exercise — file remotes share the serve storage code path).
#
# The release workflow runs this before publishing anything. On the
# very first release there is no previous binary and the check is
# skipped with a notice.
set -euo pipefail

OLD_BIN="${1:?usage: compat-check.sh <old-binary> <new-binary>}"
NEW_BIN="${2:?usage: compat-check.sh <old-binary> <new-binary>}"
# The script cds into workspaces below, so pin both binaries (and the
# workdir) to absolute paths first.
case "$OLD_BIN" in /*) ;; *) OLD_BIN="$PWD/$OLD_BIN" ;; esac
case "$NEW_BIN" in /*) ;; *) NEW_BIN="$PWD/$NEW_BIN" ;; esac
WORK="${COMPAT_WORK:-$(mktemp -d "${RUNNER_TEMP:-/tmp}/tidepack-compat.XXXXXX")}"
case "$WORK" in /*) ;; *) WORK="$PWD/$WORK" ;; esac
echo "compat workdir: $WORK"
mkdir -p "$WORK/home" "$WORK/config" "$WORK/state" "$WORK/remote"

export TIDEPACK_HOME="$WORK/home"
export TIDEPACK_CONFIG_DIR="$WORK/config"
export TIDEPACK_STATE_DIR="$WORK/state"
export CLAUDE_CONFIG_DIR="$WORK/claude"
export CODEX_HOME="$WORK/codex"

WS_OLD="$WORK/ws-old"
WS_NEW="$WORK/ws-new"
WS_RESUMED="$WORK/ws-resumed"
mkdir -p "$WS_OLD" "$WS_NEW" "$WS_RESUMED"

fail() { echo "compat-check FAILED: $*" >&2; exit 1; }

# --- previous release creates and pushes the store
cd "$WS_OLD"
printf 'compat seed\n' > notes.txt
mkdir -p src
printf 'fn main() {}\n' > src/main.rs
"$OLD_BIN" init --name compat >/dev/null
"$OLD_BIN" snap -m "old release snapshot" >/dev/null
"$OLD_BIN" remote add store "file://$WORK/remote" >/dev/null
"$OLD_BIN" push store >/dev/null
echo "old binary pushed OK"

# --- new build verifies the old store and restores it
"$NEW_BIN" verify --read-data >/dev/null || fail "new binary cannot verify an old store"
cp "$WS_OLD/.tidepack.toml" "$WS_NEW/.tidepack.toml"
cd "$WS_NEW"
"$NEW_BIN" restore @ >/dev/null || fail "new binary cannot restore an old snapshot"
grep -qx 'compat seed' notes.txt || fail "restored notes.txt content differs"
grep -qx 'fn main() {}' src/main.rs || fail "restored src/main.rs content differs"
echo "new binary verifies and restores old store OK"

# --- new build pulls from the old-pushed remote into a fresh folder
cd "$WS_OLD"
printf 'second version\n' > notes.txt
"$OLD_BIN" snap -m "old release second snapshot" >/dev/null
"$OLD_BIN" push store >/dev/null
rm -rf "$WS_NEW"
mkdir -p "$WS_NEW"
cp "$WS_OLD/.tidepack.toml" "$WS_NEW/.tidepack.toml"
cd "$WS_NEW"
"$NEW_BIN" pull store >/dev/null || fail "new binary cannot pull from an old remote"
"$NEW_BIN" restore @ >/dev/null || fail "new binary cannot restore after pull"
grep -qx 'second version' notes.txt || fail "pulled notes.txt content differs"
echo "new binary pulls from old remote OK"

# --- new build resumes from the remote with no local store
mkdir -p "$WORK/home2"
TIDEPACK_HOME="$WORK/home2" "$NEW_BIN" resume compat --from "file://$WORK/remote" --to "$WS_RESUMED" >/dev/null \
  || fail "new binary cannot resume from an old remote"
grep -qx 'second version' "$WS_RESUMED/notes.txt" || fail "resumed notes.txt content differs"
echo "new binary resumes from old remote OK"

# --- reverse: new build pushes, previous release pulls
# (from the resumed workspace: resume claimed the ref, so the older
# checkout's fence is stale and its push would be fenced off)
cd "$WS_RESUMED"
printf 'third version\n' > notes.txt
# The resumed workspace lives in the home2 store (see the resume above).
TIDEPACK_HOME="$WORK/home2" "$NEW_BIN" snap -m "new build snapshot" >/dev/null
TIDEPACK_HOME="$WORK/home2" "$NEW_BIN" push store >/dev/null || fail "new binary cannot push"
cd "$WS_OLD"
"$OLD_BIN" pull store >/dev/null || fail "old binary cannot pull from a new remote"
"$OLD_BIN" restore @ >/dev/null || fail "old binary cannot restore a new snapshot"
grep -qx 'third version' notes.txt || fail "old binary restored different content"
echo "old binary pulls and restores new work OK"

echo "compat-check PASS"
