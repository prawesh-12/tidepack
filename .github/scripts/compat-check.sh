#!/usr/bin/env bash
# Check on-disk compatibility and exercise the stdio protocol with both client/server pairings.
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
repo_id=$("$OLD_BIN" init --name compat --json | jq -er .repository)
[[ "$repo_id" =~ ^[0-9a-f]{32}$ ]] || fail "init did not return a full repository id"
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

# Keep the v1 store independent of subsequent writes by the old binary.
cp -a "$TIDEPACK_HOME" "$WORK/pull-home"

# --- new build pulls from the old-pushed remote into a fresh folder
cd "$WS_OLD"
printf 'second version\n' > notes.txt
"$OLD_BIN" snap -m "old release second snapshot" >/dev/null
"$OLD_BIN" push store >/dev/null
rm -rf "$WS_NEW"
mkdir -p "$WS_NEW"
cp "$WS_OLD/.tidepack.toml" "$WS_NEW/.tidepack.toml"
cd "$WS_NEW"
TIDEPACK_HOME="$WORK/pull-home" "$NEW_BIN" pull store >/dev/null || fail "new binary cannot pull from an old remote"
TIDEPACK_HOME="$WORK/pull-home" "$NEW_BIN" restore @ >/dev/null || fail "new binary cannot restore after pull"
grep -qx 'second version' notes.txt || fail "pulled notes.txt content differs"
echo "new binary pulls from old remote OK"

# --- new build resumes from the remote with no local store
# The lone-repository name fallback is gone since 0.3.0: pickup names
# the full repository id, and a mismatched id refuses.
mkdir -p "$WORK/home2"
if TIDEPACK_HOME="$WORK/home2" "$NEW_BIN" resume 00000000000000000000000000000000 --from "file://$WORK/remote" --to "$WORK/ws-wrong" >/dev/null 2>&1; then
  fail "resume accepted a mismatched repository id"
fi
TIDEPACK_HOME="$WORK/home2" "$NEW_BIN" resume "$repo_id" --from "file://$WORK/remote" --to "$WS_RESUMED" >/dev/null \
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

# A local SSH stand-in runs the selected peer over real protocol pipes.
# Give each client an isolated store, so a successful read requires a transfer.
mkdir -p "$WORK/shim"
cat > "$WORK/shim/ssh" <<'SHIM'
#!/usr/bin/env bash
set -euo pipefail
[[ "${*: -3:1}" == compat-peer && "${*: -2:1}" == -- ]]
# Releases before 0.3.2 send `tidepack serve --stdio`; later ones wrap it
# in the `sh -c '<find>' tidepack` lookup (ADR 0032). Accept either.
remote_command=${!#}
[[ $remote_command == 'tidepack serve --stdio' ||
   ( $remote_command == "sh -c '"* && $remote_command == *"' tidepack serve --stdio" ) ]]
exec "$COMPAT_SERVE" serve --stdio --root "$COMPAT_REMOTE"
SHIM
chmod +x "$WORK/shim/ssh"
export PATH="$WORK/shim:$PATH"
export COMPAT_REMOTE="$WORK/remote"
for direction in old-client new-client; do
  if [[ $direction == old-client ]]; then client=$OLD_BIN; export COMPAT_SERVE=$NEW_BIN
  else client=$NEW_BIN; export COMPAT_SERVE=$OLD_BIN
  fi
  cp -a "$WORK/pull-home" "$WORK/$direction-home"
  mkdir -p "$WORK/$direction"
  cp "$WS_OLD/.tidepack.toml" "$WORK/$direction/.tidepack.toml"
  cd "$WORK/$direction"
  TIDEPACK_HOME="$WORK/$direction-home" "$client" remote add mixed ssh://compat-peer >/dev/null
  TIDEPACK_HOME="$WORK/$direction-home" "$client" pull mixed >/dev/null
  TIDEPACK_HOME="$WORK/$direction-home" "$client" restore @ >/dev/null
  grep -qx 'third version' notes.txt || fail "$direction did not restore from its peer"
  echo "$direction restored from the other server binary"
done
# A new recipient added by this build also needs to use the source ID format.
cd "$WS_OLD"
recipient=$(TIDEPACK_CONFIG_DIR="$WORK/extra-identity" "$NEW_BIN" key show)
"$NEW_BIN" key add "$recipient" >/dev/null
TIDEPACK_CONFIG_DIR="$WORK/extra-identity" "$OLD_BIN" verify --read-data >/dev/null

# Only a legacy source needs a rewrite. A future previous release may
# already create v2 repositories, in which case upgrade is a no-op.
mkdir "$WORK/original"
cp .tidepack.toml "$WORK/original/"
original_snapshot=$("$OLD_BIN" log --all-refs --json | jq -er '[.snapshots[] | select(.message == "new build snapshot") | .id][0]')
"$NEW_BIN" rekey --upgrade-ids --json > "$WORK/upgrade.json"
# Determine the previous client's capabilities independently of the upgrade result.
mkdir "$WORK/current-format"
"$NEW_BIN" -C "$WORK/current-format" init >/dev/null
if "$OLD_BIN" -C "$WORK/current-format" verify >"$WORK/format-probe.log" 2>&1; then
    jq -e '.upgraded == false' "$WORK/upgrade.json" >/dev/null
else
    grep -q 'unsupported key file version' "$WORK/format-probe.log" || fail "format probe failed for another reason"
    jq -e '.upgraded == true' "$WORK/upgrade.json" >/dev/null
    old_id=$(jq -er .old_repository "$WORK/upgrade.json")
    new_id=$(jq -er .new_repository "$WORK/upgrade.json")
    [[ "$old_id" != "$new_id" ]] || fail "upgrade reused the source repository"
    if "$OLD_BIN" verify --read-data >"$WORK/old-client.log" 2>&1; then
        fail "v1 client opened the v2 repository"
    fi
    grep -q 'unsupported key file version' "$WORK/old-client.log" || fail "v1 client failed for another reason"
    previous=$("$NEW_BIN" log --all-refs --json | jq -er '[.snapshots[] | select(.message == "old release second snapshot") | .id][0]')
    "$NEW_BIN" restore "$previous" >/dev/null
    grep -qx 'second version' notes.txt || fail "upgraded history lost the previous snapshot"
    "$NEW_BIN" rekey --upgrade-ids --json | jq -e --arg id "$new_id" '.upgraded == false and .repository == $id' >/dev/null
    printf 'after upgrade\n' > notes.txt
    "$NEW_BIN" snap -m 'after upgrade' >/dev/null
    "$NEW_BIN" verify --read-data >/dev/null
    "$NEW_BIN" push store >/dev/null
    TIDEPACK_HOME="$WORK/upgraded-pull" "$NEW_BIN" resume "$new_id" --from "file://$WORK/remote" --to "$WORK/upgraded-ws" >/dev/null
    grep -qx 'after upgrade' "$WORK/upgraded-ws/notes.txt" || fail "new backup restored different content"
    "$OLD_BIN" -C "$WORK/original" restore "$original_snapshot" >/dev/null
    grep -qx 'third version' "$WORK/original/notes.txt" || fail "original store changed during conversion"
    TIDEPACK_HOME="$WORK/legacy-pull" "$OLD_BIN" resume "$old_id" --from "file://$WORK/remote" --to "$WORK/legacy-ws" >/dev/null
    grep -qx 'third version' "$WORK/legacy-ws/notes.txt" || fail "old client could not recover the original backup"
    echo "v1 source and backup preserved; v2 upgrade restored from a fresh backup"
fi

echo "compat-check PASS"
