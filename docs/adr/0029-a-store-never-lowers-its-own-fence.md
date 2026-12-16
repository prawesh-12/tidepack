# 0029. A store never lowers its own fence

- **Status:** Accepted
- **Date:** 2026-12-16

## Context

A fence counts the owner changes of one ref on one remote ([ADR 0011](0011-refs-cas-ownership-fencing.md)). After a push, pull, handoff or claim, a store copies the remote's owner and fence onto its own ref, so that the next local snapshot knows whether the ref is its to move.

A store can be more than a client. The store of an SSH host is also the remote its laptop syncs with. When that host synced the same ref with a bucket, the bucket's fence replaced its own. The bucket's count was lower, so the laptop saw the host's fence go from 4 back to 3 and reported the host as tampered with. A bucket where the ref was never handed off reset the fence to 0.

## Options considered

| Option | For | Against |
|---|---|---|
| Accept a lower fence from an SSH remote | No change on the host | Removes the rollback check that catches a dishonest server |
| Keep a separate local fence per role | Exact counts for each remote | A schema change, and `serve` and the snapshot rule must agree on which one decides |
| **Never let a sync lower the store's own fence** | No format change; the laptop's check stays as strict | The store's fence may run ahead of the remote it last synced with |

## Decision

Every sync takes the remote's ownership through one rule, `RefState::adopt_ownership`:

- A remote where the ref was never handed off (fence 0) changes nothing.
- With the same owner, the store keeps the higher of the two fences.
- With another owner, the store takes that owner and the higher of the remote's fence and its own fence plus one.

The fence a machine holds on a remote is still recorded per remote in `remote_refs`, and a remote that shows a lower fence than the one held there is still reported as tampered with.

## Consequences

- One project can use an SSH host and a bucket together without false tampering errors.
- With one remote, nothing changes: the remote's fence is never behind the local copy.
- Ownership still belongs to each remote. After the work moves through the bucket, the SSH host has a new owner too, so the laptop's next push there is fenced until it claims the ref.
- An older `tidepack` on the host still lowers its fence. Upgrade the host to stop it happening again. A fence that was already lowered is accepted again once later owner changes bring it back up to the value the laptop holds.
