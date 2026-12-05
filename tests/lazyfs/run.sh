#!/usr/bin/env bash
# Power-loss test: Tidepack's store lives on LazyFS, and at random moments
# a snap is killed and every write not yet fsynced is dropped, as if the
# power went. Afterwards `verify` must pass and every snapshot `snap`
# confirmed must still be there, intact. See README.md.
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

mount_fs
cd "$ws"
head -c 200000 /dev/urandom > seed.bin
"$tidepack" init > /dev/null
started=$(date +%s%N)
first=$("$tidepack" snap --json | sed -n 's/.*"snapshot":"\([0-9a-f]*\)".*/\1/p')
# Cut the power somewhere within about one snap's time (in microseconds).
window=$((($(date +%s%N) - started) / 1000 + 1))
power_cut
unmount_fs
mount_fs
"$tidepack" show "$first" > /dev/null 2>&1 || fail "the first snapshot did not survive"

confirmed=("$first")
lost=0
for round in $(seq 1 "$rounds"); do
    for _ in $(seq $((RANDOM % 5 + 1))); do
        head -c $((RANDOM * 8)) /dev/urandom > "$ws/file-$((RANDOM % 20))"
    done
    "$tidepack" snap --json > "$work/snap.json" 2> /dev/null &
    snap_pid=$!
    delay=$(((RANDOM * 32768 + RANDOM) % window))
    sleep "$(printf '%d.%06d' $((delay / 1000000)) $((delay % 1000000)))"
    # The process dies first, then everything it didn't fsync is gone.
    kill -9 "$snap_pid" 2> /dev/null || true
    id=
    if wait "$snap_pid" 2> /dev/null; then
        id=$(sed -n 's/.*"snapshot":"\([0-9a-f]*\)".*/\1/p' "$work/snap.json")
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
    if [ -n "$id" ]; then
        confirmed+=("$id")
        changes=$("$tidepack" diff "$id" --json) || fail "diff against confirmed $id failed"
        case "$changes" in
            *'"changes":[]'*) ;;
            *) fail "confirmed snapshot $id doesn't hold the folder it was taken of: $changes" ;;
        esac
    fi
    for old in "${confirmed[@]}"; do
        "$tidepack" show "$old" > /dev/null 2>&1 || fail "confirmed snapshot $old is gone"
    done
done

echo "ok: $rounds power cuts, ${#confirmed[@]} confirmed snapshots all intact, $lost snaps cut short"
trap - EXIT
unmount_fs
rm -rf "$work"
