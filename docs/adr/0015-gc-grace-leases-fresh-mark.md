# 0015. Garbage collection: grace period, fresh re-mark, upload leases

- **Status:** Accepted
- **Date:** 2026-11-30
- **Revised:** 2026-11-30, before the first public release, in the security hardening ([ADR 0016](0016-remotes-are-untrusted-storage.md)): added client-driven gc for remotes that hold no key, and `tidepack rekey`.
- **Revised:** 2026-12-07, before the first public release: the local sweep now blocks on any active upload lease, not only leases older than the mark, because a push that started after the mark can still have seen the pack as present and skipped uploading its objects. The SSH and S3 sweeps already blocked on any lease.
- **Revised:** 2026-12-07, before the first public release: the safety net moved to the commit boundary as well — upload leases are renewed by a background heartbeat (not only during uploads) and a push whose renewal has failed for over half the TTL aborts uncommitted; before moving a ref, a push re-lists the remote's packs and re-uploads anything that vanished under it. The S3 sweep deletes in two passes behind a tombstone ([ADR 0020](0020-s3-tombstone-delete.md)).

## Context
Old snapshots must be forgotten and unused data deleted, or stores grow forever. The danger: gc decides a pack is unused and deletes it just as a push from another machine, or a hook snapshot, is about to reference it.

## Options considered
| Option | For | Against |
|---|---|---|
| Delete as soon as unused | Simple | Races with concurrent pushes and snapshots |
| A global lock for the whole gc run | Safe | Blocks pushes and hook snapshots for the whole run |
| **Mark, then delete only after a grace period, a fresh re-mark and a lease check** (in the spirit of [restic's prune design](https://restic.readthedocs.io/en/stable/100_references.html)) | Safe without long locks | Space is freed later, not at once |

## Decision
- Retention forgets old snapshots. By default it keeps every ref's head (side refs and forks included), the newest 50, the newest per hour for 48 hours and the newest per day for 30 days. Side refs are deleted only by the user, never by gc.
- A pack nothing uses is marked as a candidate. It's deleted only when **all three** hold: the grace period (24 h by default) has passed since marking; a fresh mark in this gc run still finds none of its objects live; and no upload lease is active. Every push holds an upload lease, and any active lease blocks a sweep because a push may already have seen a candidate pack as present and skipped uploading its objects.
- Index rows are deleted first, in batches of up to 1,000 through the writer; the pack file is unlinked after the commit. A crash in between leaves an orphan file, which a later run removes.
- Mostly-dead packs are repacked: their live entries' stored bytes are copied into new packs, without decrypting or recompressing.
- After gc, `PRAGMA incremental_vacuum` returns space from `meta.db` (created with `auto_vacuum = INCREMENTAL`).
- **Remotes hold no key, so gc of a remote is driven by a client that has one.** The client marks; an SSH store records mark times with its own clock and refuses to delete before the grace period or while any upload lease is active, so a buggy or hostile client can't skip the rules. On S3 the client does everything, using S3's timestamps as the clock.
- **`tidepack rekey`** is the real way to revoke access: a new master key, every kept snapshot rewritten under it, then the old repository removed through the same grace-period rules.

## Consequences
- The grace period alone isn't the safety mechanism; the fresh re-mark and the lease check are. The grace period covers what those can't see, such as a stale listing.
- A torture test runs pushes, hook snapshots and gc together with random kills. Every snapshot must still verify and restore.
- On S3 and SSH remotes, gc deletes fully unused packs only; repacking there comes later.
