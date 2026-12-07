# Rekey: removing access properly

Two different problems look alike:

- **This machine no longer needs the repository.** Take its key away with `tidepack key remove`. That stops this machine opening the store. Anyone who already knew the master key can still open older data, and can unwrap it anywhere they have a copy of the key files.
- **Someone who knew the master key must lose access from now on.** Only `tidepack rekey` does that. It rewrites the kept history under a brand-new master key, so the old key opens nothing written afterwards.

```sh
tidepack rekey                  # keep the recipients in .tidepack.toml, plus this machine's key
tidepack rekey --keep age1pq1…  # keep only these recipients, plus this machine's key
```

`rekey` lists the recipients it will keep and asks before changing anything (on a terminal). It then:

1. forgets snapshots retention doesn't keep,
2. rewrites every kept snapshot (trees, chunks, sessions, ref owners and fences) under the new master key, without touching your workspace files,
3. sends the rewritten refs to every configured destination and checks the transfers,
4. switches this checkout to the new repository, destinations and kept recipients in one config edit.

For S3, rekey selects an empty sibling prefix. Use `--destination NAME=s3://bucket/prefix` for a different accessible destination. A repository at the bucket root needs another bucket. Failed preflight or transfer leaves the checkout bound to its existing repository.

Rekey prints the cleanup target for each old repository. With upgraded file or SSH storage, use the remote name and old repository ID. With layout 2 S3, use the printed **old URL** and old repository ID. Rerun after grace to finish retirement. Layout 1 S3 refuses destructive cleanup. Retain the old prefix, or coordinate offline removal of its repository-owned objects with the bucket administrator after verifying the backup and stopping older clients.

The old store stays on disk until you delete it yourself after the grace period. Anyone who copied the old data before the rekey keeps that copy. No tool can reach it. Rekey protects what is written afterwards.

The gc rules behind the deletion command (grace period, upload leases) are in [garbage collection and retention](../formats/gc.md).

## Upgrade a repository’s object IDs

New repositories distinguish file chunks, trees and snapshots when computing object IDs. Tidepack continues to open, write, verify and restore existing version 1 repositories with their original keys and IDs.

Run `tidepack rekey --upgrade-ids` in the checkout to convert it. Allow disk space for both stores and pause other work in that checkout during the conversion. Tidepack copies all locally retained snapshots and refs into a new repository, including snapshots outside the current retention window. It opens the new store with this machine’s identity and verifies its packs and objects before atomically switching the checkout. Running the command again on a converted checkout reports that it already uses version 2. If interrupted before the switch, retry from the old checkout. An interrupted copy can leave an unreferenced store on disk.

The new master key is wrapped for this machine and the public recipients listed under `[encryption]` in the workspace config. Re-add separately issued machine keys, passphrases and recovery keys to the new repository. Their original wraps continue to open the old repository. Other checkouts stay bound to the old repository. Existing snapshot IDs still resolve there. Use `tidepack log` in the converted checkout to find the rewritten IDs.

The upgrade is local. Existing backups still contain the old repository. Push the new history with `tidepack push <remote>`; S3 remote settings are updated locally to sibling prefixes named with the new repository ID. Use `--destination NAME=s3://bucket/prefix` to specify a separate location. A source at a bucket root requires a destination in another bucket. Check that the destination is empty before the first push. Push each ref you need. Verify the backup by resuming the new repository ID from a separate store and checking its files. Peers need a version 2 capable client to open the converted store or backup. Storage-only servers handle opaque packs and key files. Any separate wire or S3 layout requirements still apply.
