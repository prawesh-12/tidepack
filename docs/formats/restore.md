# Restore and diff

How a folder is put back as a snapshot recorded it, and how changes are listed. Other tools rely on these rules: the scanner skips restore's temp names, and scripts read diff's letters.

## What restore may touch

- **In scope** means every path the scanner would capture now, with the checkout's current rules (ignore files, forced includes, excludes).
- Restore **writes** every path in the target snapshot.
- Restore **deletes** only in-scope paths that aren't in the target. Out-of-scope files (ignored and not force-included, or excluded such as `.env`) are never deleted.
- **Exception:** if a folder must be removed (it becomes a file or symlink, or isn't in the target) and holds out-of-scope files, the restore stops **before changing anything** and lists those files. `--force` deletes them.
- The store's own folder is never touched, even when it lives inside the workspace.

## Plan, then apply

Restore first works out every operation without touching the disk. Then, before the first change, it checks:

1. no out-of-scope losses (unless forced);
2. no two names in one target folder that a case-insensitive filesystem would merge, if this filesystem is one (probed with a temp file only when such names exist; names fold by Unicode lower-casing and are never normalised);
3. enough free space for the bytes to write.

A failed check changes nothing. Then the operations run in this order:

| # | Operation | Order |
|---|---|---|
| 0 | Make existing read-only folders writable | none |
| 1 | Remove temp files a killed restore left behind (below), then paths whose type changes (file, folder, symlink) | deepest first |
| 2 | Create folders, mode `0o700` | parents first |
| 3 | Write files, in parallel | by the pack and offset of each file's first chunk |
| 4 | Create symlinks | none |
| 5 | Delete in-scope paths not in the target | deepest first |
| 6 | Set folder modes | deepest first |
| 7 | Record stat-cache rows for every file written | one transaction |

A file whose stat-cache row shows it already holds the target's chunks isn't rewritten; only its mode and mtime are fixed if they differ.

## Writing one file

1. Open the parent folder through the workspace root, one component at a time with `O_NOFOLLOW | O_DIRECTORY`. A symlink anywhere on the way is an error, never followed.
2. Create `.<name>.tidepack-tmp-<8 hex>` with `O_CREAT | O_EXCL | O_NOFOLLOW`, mode `0o600`. Only the first 200 bytes of `<name>` are used, so the temp name stays under the 255-byte limit.
3. Write each chunk in order; every chunk is decrypted and checked against its id.
4. If the byte count isn't the entry's size, stop: the temp file is removed and the old file is left alone.
5. Set the mode, then the mtime (last, so nothing changes it again).
6. Rename the temp file over the name, inside the same parent folder.

Symlinks are created under a temp name the same way and renamed into place. Files aren't fsynced unless `--durable` is given: a restore interrupted by a crash can be run again from the store.

A restore killed mid-write can leave temp files behind. The scanner always skips them, so the next restore lists every in-scope name that is exactly `.<1 to 200 bytes>.tidepack-tmp-<8 lower-case hex>` and isn't a folder, and removes it in operation 1. A name that only looks similar (upper-case hex, another length, no leading dot) is never touched.

Owner, setuid, setgid and sticky bits are never restored. Hard links come back as separate files.

## Fork

`tidepack fork <name> [<snap>] [--to <dir>]` makes a second working copy for a parallel agent.

1. The ref is `fork/<name>`; it must not exist yet. The folder is `--to`, or `<parent of workspace>/<workspace folder>-<name>`. It must not exist and must not be inside the workspace (snapshots would capture it).
2. Without `<snap>`, the folder is snapshotted first, so the fork starts from an exact recorded point.
3. The folder is created, then filled as a restore into an empty folder (the rules above). For each file, if the source folder's file still matches its stat-cache row (size, mtime, ctime, inode, device, mode, and the racy-timestamp margin) and the row's chunks are the snapshot's, it is opened with `O_NOFOLLOW` and cloned into the temp file with `FICLONE` (Linux), or copied where cloning isn't supported. If its stat changed while it was read, the temp file is rewritten from the store. Every other file comes from the store. Hard links are never used.
4. One commit creates the ref (compare-and-swap: it must not exist), the checkout row for the new folder, and its stat-cache rows.

The fork keeps the same `.tidepack.toml`, so it uses the same store (dedupe between forks is automatic) and snapshots inside it move `fork/<name>`.

## Diff

Each changed path is one line, sorted by path bytes:

| Letter | Meaning |
|---|---|
| `A` | added |
| `D` | deleted |
| `M` | content changed (or, with `--mtime`, only the mtime) |
| `P` | mode changed |
| `T` | type changed between file, folder and symlink (what's under it isn't listed) |
| `L` | symlink target changed |

Everything under an added or deleted folder is listed too. Two folders with the same tree id are equal, and diff never reads inside them. Comparing with the folder on disk chunks changed files to compare them and stores nothing.
