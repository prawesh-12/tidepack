# 0020. S3 garbage collection tombstones before it deletes

- **Status:** Superseded by [0021](0021-coordinated-remote-cleanup.md)
- **Date:** 2026-12-07

## Context
On a local or SSH store, gc's lease check and its deletes are atomic: both happen under the store lock that lease creation also takes. S3 has no lock and no multi-key atomicity (AWS's consistency model is per-object). An S3 sweep re-lists upload leases immediately before deleting, but a push can still acquire a lease, see a candidate pack as present, and skip uploading its objects in the gap between that listing and the delete. Conditional deletes do not close this: packs are immutable and content-addressed, so a pack's ETag is stable and matches even if a push referenced the pack a millisecond earlier; and S3-compatible stores differ on whether conditional deletes are honoured at all (MinIO ignored them as of late 2025).

## Options considered
| Option | For | Against |
|---|---|---|
| Delete in one pass after a lease re-list (previous behaviour) | Simple | Listing-to-delete window can delete a pack a concurrent push just counted on |
| Rely on bucket versioning to recover | Recovery possible after the fact | Readers see the pack as gone until someone notices; detection is manual |
| **Two-pass delete: tombstone first, delete in a later sweep** | From the tombstone on, pushes treat the pack as absent and re-upload; the dangerous window closes at the push side, where the choice to skip an upload is made | S3 gc needs one more run to free space; tombstone objects to clean up |

## Decision
- An S3 sweep that finds a pack eligible (mark past grace, no active lease on a fresh listing) does not delete it yet. It writes a tombstone object `gc/tombstones/<pack>.json` (create-only, so a racing sweep cannot refresh another's mark) holding the server time of the decision.
- `has_packs` reports a tombstoned pack as absent even though its index still exists. A push that counted the pack present therefore uploads its objects again (into new packs) instead of committing references to a pack gc is about to delete.
- A later sweep deletes a tombstoned pack's index and pack object, then the tombstone, only when the tombstone has stood for the grace period and the lease re-check still passes. A crash between passes leaves a tombstone a later run finishes or a push simply routes around.
- SSH/file and local sweeps are unchanged: their lock makes the one-pass delete atomic.
- The push side complements this: before moving a ref it re-lists the remote's packs and re-plans around anything that vanished (ADR 0015). The tombstone covers pushes that start after the sweep's listing; the re-plan covers everything else. Neither is a proof without multi-key atomicity — together they leave no known interleaving that commits a dangling reference.

## Consequences
- S3 space is freed one gc run later than before. `tidepack gc --remote` on S3 takes three runs end-to-end (mark, tombstone, delete), matching the existing "remote sweeps take two runs" rhythm extended by one pass.
- Sweep keep-reasons gain `tombstoned` on S3.
- Expired S3 lease objects (from crashed pushes, previously never cleaned) are deleted opportunistically during the sweep's lease listing.
- What would make us revisit this: S3-compatible stores converging on conditional deletes *and* a protocol where the tombstone's own conditional state fences the delete — the tombstone already provides the state such conditioning would need, so the second pass could adopt it without restructuring.
