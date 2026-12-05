# 0001. Record architecture decisions as ADRs

- **Status:** Accepted
- **Date:** 2026-11-30

## Context
Tidepack makes promises about data: a snapshot is either fully saved or not at all, nothing is overwritten silently, and a stale machine can't destroy newer work. Many small design choices hold those promises up. A contributor (human or coding agent) who sees only the code may "simplify" one of them away.

## Options considered
| Option | For | Against |
|---|---|---|
| Comments in the code | Close to the code | Scattered; options that were rejected leave no trace |
| One long design document | Everything in one place | Hard to see what changed and when; grows stale |
| **ADRs in `docs/adr/`** | One decision per page, dated, reviewed in the same pull request as the code | A little process for each decision |

## Decision
Record each architectural decision as an ADR in `docs/adr/`, using [`0000-template.md`](0000-template.md). Accepted ADRs are not rewritten; a changed decision gets a new ADR that supersedes the old one.

## Consequences
- The history of *why* survives refactors and new contributors.
- A pull request that changes a format, protocol or safety rule needs an ADR, which slows such changes down on purpose.
