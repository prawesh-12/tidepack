# 0009. Stat cache with git's racy rule; store modification times

- **Status:** Accepted
- **Date:** 2026-11-30

## Context
Re-hashing every file on every snapshot is far too slow for big workspaces. Skipping a file that did change would silently lose work. Separately, build tools decide what to rebuild by comparing file timestamps.

## Options considered
| Option | For | Against |
|---|---|---|
| Hash everything every time | Always correct | Far too slow |
| **Stat cache (like git's index)** | Fast; works on any filesystem | Timestamps can be coarse, so a file changed in the same tick as the cache write can look unchanged |
| File watcher (inotify) | The OS reports changes | Needs a daemon; per-user watch limits; events can overflow, so a scan is still needed |
| Filesystem snapshots (btrfs, APFS) | Instant and exact | Only on those filesystems |

## Decision
- Keep size, mtime, ctime, inode and device per path. A file is skipped only if all match **and** its mtime was at least 1 second older than the moment it was cached. Otherwise it's "unsure" and is hashed again. This is [git's racy-git rule](https://git-scm.com/docs/racy-git) with a safe margin.
- ctime is part of the rule because users can't set it, so it catches tools that restore an old mtime.
- Unlike git, trees store each file's mtime, and restore puts it back.

## Consequences
- A file costs an extra hash at most once after it changes; then it's cached as old enough.
- Restoring build folders with their original mtimes avoids needless rebuilds by Cargo, Make and similar tools.
- Touching a file changes its tree's id. That's accepted.
- A file watcher may be added later as a speed-up only, always falling back to a scan.
