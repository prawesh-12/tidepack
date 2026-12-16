# 0017. Release supply-chain security

- **Status:** Accepted
- **Date:** 2026-11-30
- **Revised:** 2026-12-07, before the first release. The original text described a fuzz target for every decoder and an automatic release gate. The current six targets run on a separate schedule.

## Context
Tidepack holds people's keys and moves their code between machines. A compromised release, dependency or CI workflow would undo every guarantee in [`docs/security.md`](../security.md). Recent incidents show the paths: a mutable GitHub Action tag rewritten to steal secrets (tj-actions/changed-files, CVE-2025-30066) and stolen long-lived registry tokens.

## Options considered
| Option | For | Against |
|---|---|---|
| Ordinary release workflow with a crates.io token secret | Familiar | A leaked token publishes anything; unpinned actions can change under us |
| **Provenance, short-lived credentials, pinned and least-privilege CI, fuzzing, private reporting, outside review** | Each attack path has a specific defence; users can verify what they run | More setup and review work per release |

## Decision
- Binaries are built by [dist](https://axodotdev.github.io/cargo-dist/book/reference/config.html) with `github-attestations`, `cargo-auditable` and `cargo-cyclonedx` turned on: Sigstore-signed build provenance ([GitHub artifact attestations](https://docs.github.com/actions/security-guides/using-artifact-attestations-to-establish-provenance-for-builds)), an embedded dependency list and an SBOM. The README shows how to verify a download first.
- The tools that build a release (dist, `cargo-auditable`, `cargo-cyclonedx`) are exact versions checked against recorded SHA-256 hashes before they run. The workflow never pipes a downloaded script into a shell (revised 2026-12-16: the commands dist generates did, and fetched the latest `cargo-auditable`).
- crates.io releases use [trusted publishing](https://forge.rust-lang.org/infra/docs/trusted-publishing.html) from a protected, manually approved environment; no long-lived token exists.
- CI: every action pinned to a full commit SHA, `permissions: {}` by default, no `pull_request_target`, [zizmor](https://docs.zizmor.sh/) on workflow changes, `cargo deny` advisories on every pull request. Dependency updates are made by hand: no bot opens pull requests (revised 2026-12-16, the automatic ones were not being reviewed).
- `cargo deny` checks advisories, licences, bans and sources (crates.io only) on every pull request. New cryptographic dependencies need an ADR.
- The daily and manual [fuzz workflow](../../.github/workflows/fuzz.yml) runs six targets for ten minutes each. It covers tree and snapshot decoding, frame envelopes, sealed-object opening, remote footers and agent manifests. Sealed refs and session-line rewrites have ordinary contract tests.
- [`SECURITY.md`](../../SECURITY.md) with GitHub private vulnerability reporting; an outside review of the cryptographic design and `serve` before 1.0.

## Consequences
- A user can check that a binary was built from this repository by its CI.
- Releasing needs a manual approval, and dependency updates arrive as small reviewed pull requests.
- Maintainers review fuzz results and arrange the outside review before 1.0. Tag workflows have no automated dependency on a successful fuzz run for the release commit.
