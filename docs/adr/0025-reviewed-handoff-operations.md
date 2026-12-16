# 0025. Reviewed handoff operations are local records bound to expected remote state

- **Status:** Accepted
- **Date:** 2026-12-14

## Context

A one-shot `handoff` snapshots, scans, pushes, and releases in a single run. The consent in that run covers whatever the workspace holds at that instant, and if the reply is lost the user cannot tell whether ownership moved. A guided move needs consent bound to one concrete snapshot and one observed remote state, a durable record of what was agreed, and a way to reconcile after a lost reply without repeating an ownership transition. There is still no distributed transaction across two machines, and there must not be a second ownership authority.

Every remote ref change already carries an exact CAS version, and versions only go up: an equal version means an equal sealed record. That makes binding consent to a reviewed remote state possible with no wire change — compare the freshly read ref with the reviewed expectation, then send that same version as the CAS precondition and let the existing CAS refuse any change in between.

## Options considered

| Option | For | Against |
|---|---|---|
| New wire fields for reviewed expectations | Explicit on the wire | Protocol change and version skew for a check the CAS version already expresses |
| Compare + CAS on the existing version (no wire change) | No protocol change; old receivers stay safe; the fence/version machinery already refuses races | The check lives in the client (and the S3 client-side ref rules), so it must be applied at every guided entry point |
| Hold a remote lease from prepare to apply | Blocks interlopers during review | A lease held across human reading time blocks the remote's owner; expiry makes it racy anyway |

## Decision

Guided handoff is two commands over one local record. `handoff --prepare` snapshots (or reuses) an exact local head, scans it, reads the remote ref without creating anything, and persists a plain private operation record ([local state](../formats/local-state.md), [ADR 0023](0023-local-workflow-state-is-plain-json.md)) binding machine, repository, checkout, ref, snapshot, session choice, canonical endpoint, reader set, policy inputs, the expected remote state (absent, or exact version/fence/snapshot/owner), and a 15-minute expiry. It never uploads, publishes KEY files, or releases ownership.

`handoff --apply OP_ID` revalidates that exact record — local bytes against the reviewed snapshot, captured session bytes, scan, expiry, and the authenticated remote state compared with the expectation before any KEY file is published — then asks for terminal confirmation, writes a durable `Sending` intent, and pushes with the expected version carried into the final CAS. Apply never takes a fresh snapshot and never falls back to a newer head. A lost reply leaves the record `OutcomeUnknown`; `operation show --refresh` reconciles it against the authenticated authority by reading, never by repeating a release or claim.

The receiver side mirrors this with its own local record: preflight (including the optional `--expect-snapshot` guard) happens before claiming, the claim is bound to the exact pulled ref tuple through the same expected-state comparison, and progress is recorded per stage so a failed restore or import resumes locally without a second claim.

Operation ids are opaque local locators (16 random bytes as hex), not credentials and not remote receipts. The record is never a GC root: the local ref retains the snapshot, and a changed head invalidates the plan.

## Consequences

- What gets easier: consent names bytes and a remote version, races fail closed with exit 3 before disclosure where possible, and post-failure inspection is a read.
- What gets harder: every guided mutation must thread the expectation through push and claim paths, and the disclosure note must stay honest — encrypted packs and KEY wraps already uploaded stay uploaded even when the CAS then refuses.
- What would make us revisit this: a wire change that lets the remote itself enforce reviewed expectations, or a second authority ever appearing (it must not).
