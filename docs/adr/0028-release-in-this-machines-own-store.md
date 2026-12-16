# 0028. A machine that is the remote can release in its own store

- **Status:** Accepted
- **Date:** 2026-12-16

## Context

`ssh://devbox` keeps snapshots in the devbox's own store, and that store is where the ref's owner is decided. A laptop hands off to it and the devbox resumes from its own store. Going back, the devbox has nothing to hand off *to*: the laptop is usually asleep, behind NAT, or runs no SSH server. The devbox could not release the ref, so the laptop could only take it with `--force`, over a lease that was still live. Forcing is for an owner that is gone. Making it the ordinary way home trains people to override the one check that protects their work.

## Options considered

| Option | For | Against |
|---|---|---|
| Document a shared remote for the return | No code | The simplest setup, one SSH host, still has no way home |
| Expire the lease early when a machine goes idle | Nothing to type | A clock guess about someone's work |
| Let the laptop ask the devbox to release over SSH | One command, from the laptop | Runs a mutation on a machine whose agent may be mid-turn; needs a wire message |
| Release in the local store, where the authority already is | No wire change; the same fence bump as any release; the claim needs no force | One more flag; wrong if the ref's authority is really elsewhere |

## Decision

`tidepack handoff --here` snapshots the workspace, scans it, and releases the ref in this machine's own store with one compare-and-swap that raises the fence by one, exactly as a release on a remote does. Nothing is sent. The other machine then runs an ordinary `tidepack resume`, which pulls over the route it already has and claims the ref without force.

- Only the owner can release. A ref no machine ever owned (fence 0) can be released too, for work that started here.
- It refuses when this store has ever synced the ref with a remote. That remote is then the authority, and a local release would leave two places disagreeing about the owner.
- The secret scan runs, because the release exists so another machine can fetch. It starts from the last snapshot this machine took over from a handoff, because every handoff scans before it releases. Work that was never handed off is scanned from its beginning.
- Running it twice changes nothing the second time.

## Consequences

- The journey out to an SSH host and back needs no route to the laptop and no `--force`.
- Until the laptop resumes, nobody owns the ref. Snapshots here go to a side ref, as after any handoff.
- There is no prepare/apply pair for it: nothing leaves this machine and no remote state is at stake. The laptop checks what it is about to claim.
- What would make us revisit this: a need to review the return before the other machine can fetch it.
