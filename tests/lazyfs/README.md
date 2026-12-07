# Power-loss test on LazyFS

`kill -9` keeps the kernel's page cache, so the crash tests in `tests/tests/crash.rs` check the order of writes but not whether they were synced. This test checks that: the store lives on [LazyFS](https://github.com/dsrhaslab/lazyfs), a FUSE filesystem that keeps writes in its own cache and can drop everything not yet `fsync`ed on command, like a power cut ([ADR 0018](../../docs/adr/0018-crash-testing-failpoints-and-lazyfs.md)).

## What it does

1. Mounts LazyFS and points `TIDEPACK_HOME` into it. The workspace, the identity file and every agent home stay in a temporary folder outside it; nothing touches your real homes.
2. Times the first snapshot and keeps its acknowledged ID and expected files outside the mount.
3. Each round: changes a few files, starts `tidepack snap`, and at a random moment within about one snap's time kills it (`kill -9`) and tells LazyFS to drop every unsynced write (`lazyfs::clear-cache`). It then unmounts and mounts again.
4. After each cut and remount, runs `tidepack verify` (with `--read-data` every tenth round). Restores the last ID acknowledged on stdout into a fresh checkout containing only its workspace configuration, then compares the file set and bytes with the saved tree. Restore runs against a copy of the recovered store so its automatic snapshot cannot change the workload. Earlier acknowledged IDs must still resolve with `show`.

If a confirmed snapshot is lost, a missing `fsync` is the bug. The script stops and keeps its folder for inspection.

## Running it

Linux only. Build LazyFS once (it needs `libfuse3-dev`, `fuse3`, `cmake` and `g++`):

```sh
git clone https://github.com/dsrhaslab/lazyfs.git ~/lazyfs
git -C ~/lazyfs checkout 3edad01aa936b81fed9bd64e47e725fc5ef6c977
# CMake 4 refuses a fetched dependency's old minimum version without this:
export CMAKE_POLICY_VERSION_MINIMUM=3.5
(cd ~/lazyfs/libs/libpcache && ./build.sh)
(cd ~/lazyfs/lazyfs && ./build.sh)
```

Then, from the repository root:

```sh
LAZYFS_DIR=~/lazyfs ROUNDS=100 tests/lazyfs/run.sh
```

Where setuid programs are blocked (containers, or a "no new privileges" sandbox), `fusermount3` can't mount. Run the script inside a user namespace instead, where FUSE mounts directly:

```sh
LAZYFS_DIR=~/lazyfs unshare -Urm tests/lazyfs/run.sh
```

Without `sudo`, the FUSE headers can come from the distribution's package without installing it: `apt-get download libfuse3-dev`, `dpkg -x` it into a folder, and point `CPATH` and `LIBRARY_PATH` at its `usr/include` (plus `usr/include/fuse3`) and `usr/lib/x86_64-linux-gnu`.

LazyFS prints `Aborted` when it shuts down after each unmount. That is LazyFS itself, after its cache was already cleared, and doesn't affect the result.

CI schedules it for Saturdays at 03:17 UTC with 200 rounds (`power-loss` job).

## Results before the fresh-checkout restore check

| Date | Where | Rounds | Result |
|---|---|---|---|
| 2026-12-05 | Linux 7.0, LazyFS `3edad01` over tmpfs, inside `unshare -Urm` | 100 | Pass: 49 snaps cut mid-write, all 52 confirmed snapshots intact, `verify` clean after every cut |
| 2026-12-05 | same | 50 (fixed 0–400 ms delay) | Pass, but only 1 snap was cut mid-write; the delay now scales to a measured snap time |
