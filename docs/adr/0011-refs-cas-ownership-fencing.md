# 0011. Refs move by compare-and-swap, with ownership and fencing tokens

- **Status:** Accepted
- **Date:** 2026-11-30
- **Revised:** 2026-11-30, before the first public release, in the security hardening ([ADR 0016](0016-remotes-are-untrusted-storage.md)): added sealed ref records, hidden ref names and the rollback check.

## Context
A user hands a workspace from a laptop to a devbox, but an agent on the laptop is still running and pushes later. Neither machine's work may be lost, and the stale machine must not overwrite the newer one.

## Options considered
| Option | For | Against |
|---|---|---|
| Last write wins | Simple | Silently loses work |
| Merge concurrent changes | No one loses anything in theory | File-level merges of agent workspaces are guesswork; silent merges break trust |
| A lease (time-limited lock) alone | Familiar | A paused process can wake up still believing it holds the lease ([Kleppmann on distributed locking](https://martin.kleppmann.com/2016/02/08/how-to-do-distributed-locking.html)) |
| **Compare-and-swap refs + owner + fencing token** | Stale writers are refused by number, not by clock | More state on each ref |

## Decision
- Every ref has a version. A push says "move from version v to a new snapshot" and fails if the ref isn't at v.
- Every ref also has an owner, a lease expiry and a **fence**: a number that only goes up. `handoff` releases ownership and bumps the fence; `resume` and `take` claim it and bump it again. The owner renews the lease on each push that moves the ref.
- A push carrying an older fence is refused. The client then saves the same snapshot to a **side ref** (`main@laptop-1`), prints both names and exits with code 3. Local snapshots on a ref owned elsewhere go to the side ref too.
- `take --force` claims a ref from a live owner, and names the owner it overrides.
- Nothing is ever merged automatically. `tidepack diff` shows the two heads and the user decides.
- **On remotes, refs are sealed.** The ref's real name, snapshot, owner name and numbers live in an encrypted, authenticated record bound to the repository and to the ref's hidden name (a keyed hash of the name). An SSH store also keeps version, fence, owner machine id and lease in plaintext, because it enforces compare-and-swap itself; clients check those against the sealed record.
- **Rollback detection:** every machine remembers the newest version it has seen of each remote ref, and refuses a lower version, or a different snapshot under a version it has seen.

## Consequences
- No work is lost and none is overwritten; at worst it lands on a side ref.
- An expired lease only matters to `take`; it never lets a stale fence through.
- Users occasionally have to look at side refs and choose. That's the price of never merging silently.
- A malicious server can still refuse service or show two machines two different histories; it can't make one machine go backwards unnoticed ([security model](../security.md)).
