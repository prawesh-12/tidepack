# Formats

Exact, versioned specifications of everything another program or another Tidepack version depends on. Each page is written when its part of Tidepack ships, and from then on it's the source of truth: a change to a format changes this page in the same pull request, with an ADR if the change is a new decision.

| Page | Covers | Status |
|---|---|---|
| `object-encoding.md` | Byte encoding of chunks, trees and snapshots; how ids are computed | [Written](object-encoding.md) |
| `chunking.md` | Size rule and the keyed Chk-PHTE chunker's parameters (stored per repository) | [Written](chunking.md) |
| `encryption.md` | Key derivation, key files, recovery keys, Padmé padding, sealing objects, pack footers and records | [Written](encryption.md) |
| `pack.md` | Pack header, entries, footer and trailer | [Written](pack.md) |
| `meta-db.md` | `meta.db` schema and pragmas | [Written](meta-db.md) |
| `restore.md` | What restore may touch, its order of operations, temp names, diff letters | [Written](restore.md) |
| `verify.md` | What `verify` checks and reports, rebuilding the index from packs, crash points | [Written](verify.md) |
| `wire-protocol.md` | What a remote stores, sync messages, frames and limits, `serve`, remote URLs and the SSH command, remote-side rules, client checks, push, pull, side ref names | [Written](wire-protocol.md) |
| `s3-layout.md` | Bucket layout: packs, `.idx` files, refs, leases, range reads, endpoint rules | [Written](s3-layout.md) |
| `cli-exit-codes.md` | Exit codes and machine-readable output | [Written](cli-exit-codes.md) |
| `workspace-config.md` | `.tidepack.toml`, `machine.toml`, keys accepted as arguments | [Written](workspace-config.md) |
| `secret-scan.md` | Rules, what gets scanned, the allow list, redacted output | [Written](secret-scan.md) |
| `agent-sessions.md` | Sessions tree and manifest, Claude Code and Codex adapters, rewriting and import rules | [Written](agent-sessions.md) |
| `gc.md` | Retention, marking, grace period, leases, sweeping, repacking, remote gc and rekey | [Written](gc.md) |
| `local-state.md` | Private on-machine JSON records: common envelope, pairing bindings, operation records, hook health | [Written](local-state.md) |

For how these pieces fit together, see [architecture](../architecture.md). For why they're shaped this way, see the [ADRs](../adr/README.md).
