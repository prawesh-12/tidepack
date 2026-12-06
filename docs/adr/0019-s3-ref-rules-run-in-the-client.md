# 0019. On S3, the ref rules run in the client process

- **Status:** Accepted
- **Date:** 2026-12-06

## Context
On `ssh://` and `file://` remotes, `serve` enforces the ref rules (version, fence, ownership, leases) without a key, from plaintext numbers stored beside each sealed record ([ADR 0011](0011-refs-cas-ownership-fencing.md)). An S3 bucket has no server process and stores no plaintext numbers: a ref object is one sealed record ([ADR 0012](0012-transports-ssh-stdio-and-s3.md), [ADR 0016](0016-remotes-are-untrusted-storage.md)). Something still has to apply the rules before a ref is replaced, and to report the current ref (with its numbers) back to the sync code.

## Options considered
| Option | For | Against |
|---|---|---|
| Keep plaintext ref numbers beside the sealed record in the bucket | A keyless component could enforce the rules | Gives the bucket the ref version, fence, owner id and lease expiry for every ref, against [ADR 0016](0016-remotes-are-untrusted-storage.md); nothing needs to be readable when there is no server |
| Enforce the rules in the client-side remote, in the Tidepack process that already holds the keys | The bucket still sees only sealed bytes; conditional writes make the check atomic | The remote abstraction leaks: this one implementation opens sealed records with the repository keys |

## Decision
The S3 remote runs in the Tidepack client process and holds the repository keys for one purpose: opening sealed ref records it read from the bucket, applying the ownership rules in the same order `serve` does, and reporting the row a `serve` remote would have stored. The keys never leave the process and never reach the bucket. The write itself is conditional (`If-Match` on the ETag just read, `If-None-Match: *` to create), so the client-side check cannot be raced: if anyone changed the ref since it was read, the storage service refuses the write and the client re-reads and reports a conflict. Lease liveness is decided by the server's clock (a probe object's `last_modified`), never the client's.

## Consequences
- A bucket remote never exposes ref versions, fences, owners or lease expiries in plaintext; it does expose object timestamps (`last_modified`), which the lease arithmetic needs.
- A malicious or buggy client can seal any record it likes — it could do that through `serve` too, where the fence check is the only barrier. The conditional write stops two well-behaved clients overwriting each other, which is the race that matters.
- A Tidepack process talking to a bucket must hold the repository keys before it can read or move refs. Reading packs, footers, the config object and key files needs none, so a store can be created from a bucket before its keys are unlocked.
