# 0008. What a snapshot captures

- **Status:** Accepted
- **Date:** 2026-11-30
- **Revised:** 2026-11-30, before the first public release, in the security hardening ([ADR 0016](0016-remotes-are-untrusted-storage.md)): added `[compression] never` for files where compression could leak through length.

## Context
The point of Tidepack is that restoring a snapshot brings back the whole working state, including what git doesn't track: untracked files, build output, `node_modules`, the agent's session. But a snapshot must not grow without limit or sweep up secrets.

## Options considered
| Option | For | Against |
|---|---|---|
| Git-tracked files only | Small | Misses exactly the state people lose |
| Everything in the folder | Complete | Huge; captures secrets and caches nobody wants |
| **Tracked + untracked + chosen ignored folders + `.git/` + agent sessions, minus secrets** | Matches what users need; size under control | Needs clear configuration and a way to see what was excluded |

## Decision
- Ignore rules are read exactly as git reads them, with the [`ignore`](https://docs.rs/ignore) crate (the walker ripgrep uses).
- `[include].ignored` in the config brings back chosen ignored folders. They're found with a second walk, because any whitelist glob in `ignore`'s overrides makes everything else ignored.
- `.git/` is stored as ordinary files, so a restore brings back the exact git state.
- Default excludes always win over includes: `.env` and `.env.*` (but not `.env.example` and similar templates), `*.pem`, `*.key`, `*.p12`, `*.pfx`, SSH private keys (`id_rsa*`, `id_ed25519*`, …), `.netrc` and `.pgpass`.
- Sockets and FIFOs are skipped with a warning. Symlinks are stored as links, never followed.
- `tidepack snap --show-excluded` lists what was left out and why.

## Consequences
- Restores are complete for the cases users actually hit.
- Heavy folders can make snapshots large; dedupe and compression limit the cost, and users choose which folders come along.
- `.git/config` can contain credentials in remote URLs; Tidepack warns about it. Before a push, new files are also scanned for secret patterns, and findings are printed redacted.
- Paths listed in `[compression] never` are stored uncompressed, for files where compression could leak something through length ([security model](../security.md)).
