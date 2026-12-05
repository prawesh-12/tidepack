# 0010. Sync compares trees first; remotes keep the closure rule

- **Status:** Accepted
- **Date:** 2026-11-30
- **Revised:** 2026-11-30, before the first public release, in the security hardening ([ADR 0016](0016-remotes-are-untrusted-storage.md)): an earlier draft had the remote answer "which objects do you have?". Changed so the client works it out from the remote's encrypted pack footers, and the remote never learns object ids.

## Context
A push should send only what the remote lacks, and the second push of a large workspace should take seconds. The remote is untrusted storage and never learns object ids ([ADR 0016](0016-remotes-are-untrusted-storage.md)), so it can't answer "do you have object X?". The client has to know.

## Options considered
| Option | For | Against |
|---|---|---|
| Rolling checksums ([rsync](https://rsync.samba.org/tech_report/)) | Works without shared history | Unneeded: both sides already name data by hash |
| Ask the remote about every chunk | Simple | Slow for big workspaces, and tells the remote every id |
| **Ask about trees top-down; skip any subtree the remote already has** | An unchanged folder is skipped with one question | Only safe if a remote never has a tree without everything under it |

## Decision
- The client keeps its own index of each remote, built from the remote's **encrypted pack footers** (fetched once per new pack and opened with the key). Pushes walk trees from the top and prune any tree that index says the remote has, in the style of git's have/want negotiation, with no round trips.
- **Closure rule:** a remote indexes an object only together with, or after, everything it points to. Pushers enforce it by sending order: data packs first, then tree packs built deepest-first, then snapshots, then the ref.
- A data pack may be sent whole when at least half of its bytes are missing on the remote; otherwise only the missing entries are copied into a new pack. Tree packs are always rebuilt, because a local tree pack can hold a parent whose child the remote lacks.
- Stored bytes are sent as they are: already compressed and encrypted.

## Consequences
- Second pushes are fast, and retries are harmless because everything is named by its hash.
- The closure rule must hold on every transport: an object counts as present only when a pack holding it is listed, and packs appear atomically. On S3 a pack counts only once its index file exists ([ADR 0012](0012-transports-ssh-stdio-and-s3.md)).
