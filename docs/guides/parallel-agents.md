# Parallel agents with fork

Give a second agent its own copy of the workspace. The copy starts from exactly the state the first agent has, and the two agents never touch each other's files.

## Make a fork

```sh
cd ~/code/shop-api
tidepack fork try-redis
```

```text
fork 'try-redis' at /home/you/code/shop-api-try-redis (reflinked 1812 files, copied 0, from store 0)
snapshots taken inside it go to fork/try-redis; the original stays on main
```

Tidepack saves the folder first, so the fork starts from a recorded point.

| To | Run |
|---|---|
| Fork an older state | `tidepack fork try-redis @-3` |
| Choose the fork's folder | `tidepack fork try-redis --to ~/code/redis-try` |

## Work in the fork

1. Start the second agent in the new folder.
2. Inside it, `tidepack snap`, `log`, `undo`, and `restore` work on the fork's own line of snapshots, `fork/try-redis`. The original folder stays on `main`.
3. To see the fork's history from the original folder, run `tidepack log --all-refs` or `tidepack show fork/try-redis`.
4. To bring changes back to the original folder, use Git in both folders. Tidepack doesn't merge.
5. When you're done, delete the folder. Its snapshots stay until [cleanup](gc-and-retention.md) forgets them.

Both folders use the same store, so files they share are stored once.

## How much disk it takes

On btrfs, bcachefs, and XFS formatted with `reflink=1`, unchanged files are cloned. The fork shares disk blocks with the original until either side changes a file. On ext4, tmpfs, or when the fork is on another file system, Tidepack copies the files. `tidepack doctor` says which applies to your workspace.

Files changed since the snapshot always come from the store, so the fork matches the snapshot exactly. A fork never uses hard links, so an edit in one copy never changes the other.

## A linked Git worktree is refused

`fork` refuses a snapshot whose `.git` is a file, shares a common folder with another checkout, or is a symlink, and exits 1. That happens with `git worktree add`, submodules, and separate Git folders. The copy would arrive with Git data that points back at the original. No folder is created.

Make a standalone clone, apply your changes there, and fork that instead. Saving snapshots of a linked worktree on the same machine still works.

## Check your machine

```sh
tidepack doctor
```

It prints one line per check, marked `ok`, `warn`, or `fail`, with a hint for each problem. It checks free space, file systems, file cloning support, case sensitivity, key file permissions, whether there is a recovery key, core dumps, `ssh`, and which agents are installed.
