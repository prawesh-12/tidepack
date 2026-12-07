#!/usr/bin/env bash
# Power-loss test: Tidepack's store lives on LazyFS, and at random moments
# a snap is killed and every write not yet fsynced is dropped, as if the
# power went. Afterwards `verify` must pass and every snapshot `snap`
# confirmed must still resolve. Restore the latest acknowledgement after each cut.
set -euo pipefail

: "${LAZYFS_DIR:?set LAZYFS_DIR to a LazyFS checkout with lazyfs/build/lazyfs built (see README.md)}"
rounds=${ROUNDS:-50}
repo=$(cd "$(dirname "$0")/../.." && pwd)
lazyfs="$LAZYFS_DIR/lazyfs/build/lazyfs"
if [ ! -x "$lazyfs" ]; then
    echo "error: $lazyfs not found; build LazyFS first (README.md)" >&2
    exit 1
fi

cargo build --quiet --release -p tidepack-cli --manifest-path "$repo/Cargo.toml"
tidepack="${CARGO_TARGET_DIR:-$repo/target}/release/tidepack"

work=$(mktemp -d "${TMPDIR:-/tmp}/tidepack-lazyfs.XXXXXX")
root=$work/root
mnt=$work/mnt
ws=$work/ws
fifo=$work/faults.fifo
done_fifo=$work/faults-done.fifo
mkdir -p "$root" "$mnt" "$ws"
cat > "$work/lazyfs.toml" <<EOF
[faults]
fifo_path="$fifo"
fifo_path_completed="$done_fifo"
[cache]
apply_eviction=false
[cache.simple]
custom_size="1gb"
blocks_per_page=1
[filesystem]
log_all_operations=false
logfile="$work/lazyfs.log"
EOF

# Only the store is on LazyFS. Nothing here touches the real homes.
export HOME=$work
export TIDEPACK_HOME=$mnt/home
export TIDEPACK_CONFIG_DIR=$work/config
export TIDEPACK_STATE_DIR=$work/state
export CLAUDE_CONFIG_DIR=$work/claude
export CODEX_HOME=$work/codex

lazyfs_pid=
round=setup
# As root (such as inside `unshare -Urm`) FUSE mounts directly; otherwise
# through the setuid fusermount3.
if [ "$(id -u)" -eq 0 ]; then
    unmount=(umount)
    force_unmount=(umount -l)
else
    unmount=(fusermount3 -u)
    force_unmount=(fusermount3 -uz)
fi

mount_fs() {
    "$lazyfs" "$mnt" --config-path "$work/lazyfs.toml" \
        -o modules=subdir -o subdir="$root" -f >> "$work/lazyfs.out" 2>&1 &
    lazyfs_pid=$!
    for _ in $(seq 100); do
        if mountpoint -q "$mnt"; then return; fi
        sleep 0.1
    done
    fail "LazyFS did not mount (see $work/lazyfs.out)"
}

# A process killed mid-request can hold the mount for a moment.
unmount_fs() {
    for _ in $(seq 50); do
        if "${unmount[@]}" "$mnt" 2> /dev/null; then
            # LazyFS may abort while shutting down; its cache is already clear.
            wait "$lazyfs_pid" 2> /dev/null || true
            return
        fi
        sleep 0.1
    done
    fail "the mount stayed busy: $(fuser -vm "$mnt" 2>&1 || true)"
}

# Drop every write that was not fsynced, and wait until LazyFS has.
power_cut() {
    echo "lazyfs::clear-cache" > "$fifo"
    timeout 30 bash -c 'read -r _ < "$1"' _ "$done_fifo" || fail "LazyFS did not confirm clear-cache"
}

cleanup() {
    if mountpoint -q "$mnt"; then "${force_unmount[@]}" "$mnt"; fi
}
trap cleanup EXIT

fail() {
    echo "FAIL (round $round): $*" >&2
    echo "everything is kept in $work" >&2
    trap - EXIT
    cleanup
    exit 1
}

# The receipt can reach stdout just before the writer is killed. A zero exit
# must have a complete receipt; SIGKILL may leave one or none.
receipt() {
    jq -ers 'select(length == 1) | .[0].snapshot | strings | select(test("^[0-9a-f]{64}$"))' "$work/snap.json"
}

remember() {
    confirmed+=("$1")
    rm -rf "$work/expected"
    cp -a "$ws" "$work/expected"
}

check_restore() {
    local id=${confirmed[-1]}
    local probe
    probe=$(mktemp -d "$work/restore.XXXXXX")
    # restore auto-snapshots its workspace before writing. Work on a copy
    # so the test itself never adds refs or objects to the crash workload.
    cp -a "$TIDEPACK_HOME" "$probe/home"
    mkdir "$probe/ws"
    cp "$ws/.tidepack.toml" "$probe/ws/"
    TIDEPACK_HOME="$probe/home" "$tidepack" -C "$probe/ws" restore "$id" > "$probe/restore.log" 2>&1 ||
        fail "restore $id failed (see $probe/restore.log)"
    diff -qr "$work/expected" "$probe/ws" || fail "restoring $id changed the file set or contents"
    rm -rf "$probe"
}

mount_fs
cd "$ws"
head -c 200000 /dev/urandom > seed.bin
"$tidepack" init > /dev/null
started=$(date +%s%N)
"$tidepack" snap --json > "$work/snap.json"
# Cut the power somewhere within about one snap's time (in microseconds).
window=$((($(date +%s%N) - started) / 1000 + 1))
first=$(receipt) || fail "first snap returned success without a snapshot id"
confirmed=()
remember "$first"
power_cut
unmount_fs
mount_fs
"$tidepack" verify || fail "verify failed after the first cut"
check_restore

lost=0
for round in $(seq 1 "$rounds"); do
    for _ in $(seq $((RANDOM % 5 + 1))); do
        head -c $((RANDOM * 8)) /dev/urandom > "$ws/file-$((RANDOM % 20))"
    done
    "$tidepack" snap --json > "$work/snap.json" 2> "$work/snap.err" &
    snap_pid=$!
    delay=$(((RANDOM * 32768 + RANDOM) % window))
    sleep "$(printf '%d.%06d' $((delay / 1000000)) $((delay % 1000000)))"
    # The process dies first, then everything it didn't fsync is gone.
    kill -9 "$snap_pid" 2> /dev/null || true
    status=0
    wait "$snap_pid" 2> /dev/null || status=$?
    case "$status" in
        0|137) ;;
        *) fail "snap exited $status: $(cat "$work/snap.err")" ;;
    esac
    if id=$(receipt); then
        remember "$id"
    elif [ "$status" -eq 0 ]; then
        fail "snap returned success without a snapshot id"
    else
        lost=$((lost + 1))
    fi
    power_cut
    unmount_fs
    mount_fs

    mode=()
    if [ $((round % 10)) -eq 0 ]; then mode=(--read-data); fi
    "$tidepack" verify "${mode[@]}" --json > "$work/verify.json" 2> "$work/verify.err" ||
        fail "verify: $(cat "$work/verify.json" "$work/verify.err")"
    check_restore
    for old in "${confirmed[@]}"; do
        "$tidepack" show "$old" > /dev/null 2>&1 || fail "confirmed snapshot $old is gone"
    done
done

echo "ok: $rounds power cuts, ${#confirmed[@]} acknowledgements, latest tree restored after each cut, $lost snaps cut before acknowledgement"
trap - EXIT
unmount_fs
rm -rf "$work"
