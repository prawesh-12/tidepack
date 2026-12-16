# Parallel agents with fork

Give a second agent its own copy of the workspace, starting from exactly the state the first one has, without the two stepping on each other.

```sh
cd ~/code/shop-api
tidepack fork try-redis
```

```text
fork 'try-redis' at /home/you/code/shop-api-try-redis (reflinked 1812 files, copied 0, from store 0)
snapshots taken inside it go to fork/try-redis; the original stays on main
```

- The folder is snapshotted first, so the fork starts from a recorded point. Fork an older state with `tidepack fork try-redis @-3`, and choose the folder with `--to <dir>`.
- Start the second agent in the new folder. `tidepack snap`, `log`, `restore` inside it work on `fork/try-redis`; the original folder stays on `main`. Both use the same store, so files they share are stored once.
- See the fork's history from anywhere in the workspace with `tidepack log --all-refs` or `tidepack show fork/try-redis`.
- When you're done, delete the folder. The ref and its snapshots stay until gc forgets them.
- Forking a snapshot whose recorded `.git` is a file, shares a common directory, or is a symlink is refused (exit 1): the copy would arrive with Git metadata pointing at the original machine. No folder is created and no `fork/<name>` ref is published. Make a standalone clone, re-apply your changes there, and fork that instead. Snapshotting a linked worktree for backup on the same machine still works.

## How much disk it takes

On btrfs, XFS (formatted with `reflink=1`) and bcachefs, unchanged files are cloned: the fork shares disk blocks with the original until either side changes a file. Elsewhere (ext4, tmpfs, or the fork on another filesystem) files are copied. `tidepack doctor` says which applies next to your workspace. Files changed since the snapshot always come from the store, so the fork is exactly the snapshot.

A fork is never made of hard links: an edit in one copy never changes the other.

To bring changes from a fork back to the original workspace, use Git in both folders.

## Checking your machine

```sh
tidepack doctor
```

prints one line per check (`ok`, `warn` or `fail`, with a hint): free space, filesystems, reflink support, case sensitivity, key file permissions, whether there's a recovery key, core dumps, `ssh`, and which agents are installed.
