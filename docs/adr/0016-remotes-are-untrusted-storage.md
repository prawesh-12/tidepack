# 0016. Every remote is untrusted storage

- **Status:** Accepted
- **Date:** 2026-11-30

## Context
Tidepack pushes to other machines over SSH, to folders and to S3 buckets. An S3 bucket is plainly someone else's computer. An SSH "remote" is often your own devbox, but it can also be a rented storage box, a shared server or a machine that later gets compromised. A remote that indexes objects learns their ids, sizes and boundaries; one that stores ref files in plaintext learns branch and machine names.

## Options considered
| Option | For | Against |
|---|---|---|
| Trust SSH remotes, distrust only S3 | Simpler SSH protocol (the remote can answer "do you have X?") | Two security models; a storage box learns ids, sizes and names |
| **Treat every remote as untrusted storage** (Borg's model: [security internals](https://borgbackup.readthedocs.io/en/stable/internals/security.html)) | One model; the remote only ever handles sealed bytes; same client logic for SSH, files and S3 | The client keeps an index of each remote; gc of a remote needs a client with the key |

## Decision
- A remote stores packs, key files, a sealed repository config, sealed ref records under hidden names, upload leases and gc marks. Nothing else.
- `tidepack serve` never loads a key, even on a machine that has one. It checks only what it can check without a key: pack ids are hashes of the bytes, pack structure, sizes and limits.
- Clients build each remote's object index from its encrypted pack footers, verify every object they download, and check every ref against its sealed record and against the newest state they've seen.
- A machine's own store can also be a remote for other machines. Packs that arrive through `serve` are indexed the next time a key holder opens the store.

## Consequences
- A remote learns how much is stored and when, padded sizes, which packs hold trees, and (on SSH) compare-and-swap numbers. Nothing about names, contents or structure. [`docs/security.md`](../security.md) lists exactly what's visible.
- A remote can still delete or withhold data, and could show two machines different histories. Tidepack detects tampering and rollback; it can't prevent deletion.
- Pushes need no "have" round trips (the client already knows what the remote holds), at the cost of fetching new packs' footers once.
