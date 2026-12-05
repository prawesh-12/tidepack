# 0012. SSH via `tidepack serve --stdio`; S3 via conditional writes

- **Status:** Accepted
- **Date:** 2026-11-30
- **Revised:** 2026-11-30, before the first public release, in the security hardening ([ADR 0016](0016-remotes-are-untrusted-storage.md)): `serve` no longer loads a key, S3 is HTTPS only, and S3 refs are fully sealed.

## Context
Users need to move workspaces between their own machines and to cloud storage, without deploying or running a server.

## Options considered
| Option | For | Against |
|---|---|---|
| **SSH, running `tidepack serve --stdio` on the other side** (as git and rsync do) | No server to deploy; SSH handles login and encryption in transit | Needs Tidepack installed on the other machine |
| Copying files with scp or rsync | Nothing to install | No atomic ref update; two pushers can corrupt each other |
| **S3-compatible storage with conditional writes** | No server at all; works with AWS S3 and Cloudflare R2 | Compare-and-swap must come from the storage service |
| A Tidepack HTTP server | Good for teams | Something to deploy and secure; later, if needed |

## Decision
- **`file://` and `ssh://`:** the remote is the storage half of a Tidepack store, and `tidepack serve --stdio` **never loads a key**. It stores packs, key files, sealed records and leases; it lists packs, returns footers and byte ranges, and runs compare-and-swap on plaintext ref numbers. Each frame is a `u32` header length, a JSON header, a `u64` body length and the body. `serve` treats the client as untrusted too (validated ids, no path from client text, size limits), and `--read-only` plus an `authorized_keys` forced command lock a key down on a storage box.
- SSH host-key checking is never turned off.
- **`s3://`:** via the [`object_store`](https://docs.rs/object_store) crate, HTTPS only. Packs and their index files (a copy of the encrypted footer) are written create-only. Refs are whole sealed records under hidden names, updated with [S3 conditional writes](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html): `If-Match` on the ETag to replace, `If-None-Match: *` to create. Cloudflare R2 supports the same headers ([R2 docs](https://developers.cloudflare.com/r2/api/s3/conditional-operations/)). The README recommends versioning and Object Lock on the bucket.
- On S3, an object counts as present only once its pack's `.idx` file exists. The `.idx` is uploaded after the pack. This keeps the closure rule of [ADR 0010](0010-sync-trees-first-closure-rule.md) when a pusher crashes between the two uploads.
- A conformance test checks that a server really rejects conditional writes that should fail, before it's trusted.

## Consequences
- Two machines pushing to the same S3 ref at once can't overwrite each other: exactly one wins.
- Neither kind of remote learns file names, contents, object ids, object boundaries or ref names ([ADR 0016](0016-remotes-are-untrusted-storage.md)).
- S3-compatible servers that ignore conditional headers are unsafe, and the conformance test says so plainly.
- Many small GETs cost money on S3, so reads merge byte ranges and fetch whole packs when most of a pack is needed.
- Repacking on S3 is left for later; S3 gc deletes fully unused packs only.
