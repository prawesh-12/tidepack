# 0026. Key enrollment prepares first and binds the exact prepared wrap

- **Status:** Accepted
- **Date:** 2026-12-14

## Context

Pairing used to encrypt the new wrap, publish it into the local store, and only then record progress. A crash in between was recovered on retry by inventory difference: the sole new KEY file since `keys_before` was adopted as this pairing's wrap. If another key appeared in the meantime (a concurrent pairing, a manual `key add`, a restored store), the retry could bind the wrong wrap to the verified recipient — enrolling a reader nobody reviewed, or claiming one recipient's wrap belongs to another.

A single newly appearing KEY file also cannot prove which recipient it belongs to: wraps are opaque ciphertexts named by content hash.

## Options considered

| Option | For | Against |
|---|---|---|
| Keep inventory-difference adoption | Simple; recovers the common crash | Ambiguous exactly when it matters; a second writer breaks it silently |
| Record wrap identity before publication, publish exactly it | Crash states are unambiguous; a different key appearing meanwhile is inert | Adds a staging file and a record field; legacy intents need manual review |

## Decision

Enrollment prepares first, publishes second. The wrap is encrypted once and staged privately (exclusive create, synced) under a non-`.age` name. The intent record durably binds the final name and the full content digest **before** publication. Publication links the staged bytes to the final name without clobbering (adopting an identical final file, refusing a different one), syncs the directory, and only then advances the stage.

Retries complete that exact wrap (staged bytes digest-verified at publication, or the identical final file adopted). A lost or mismatched staged wrap, and legacy intents recorded before this scheme, refuse for manual review and enroll nothing. Staged files left by a crash before the intent was durable are orphans: no inventory reads them, and the next fresh enrollment sweeps them. `keys_before` is retained for diagnostics only.

## Consequences

- A second writer enrolling keys mid-pairing can no longer redirect the binding; the reviewed wrap is the published wrap.
- A crash loses at most one prepared wrap, recoverable by publishing the staged bytes verbatim or by deleting the intent record and pairing again.
- Legacy interrupted pairings need a human to look at `key list` once. That is deliberate: guessing was the bug.
- What would make us revisit this: a store-level transaction spanning record and filesystem (none exists), or evidence the manual-review path misfires in practice.
