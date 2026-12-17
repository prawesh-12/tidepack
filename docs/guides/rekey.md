# Rekey: removing access properly

Two problems look alike but need different commands:

| Problem | Command | What it does |
|---|---|---|
| A machine or key should stop getting new data | `tidepack key remove <id>` (ids from `tidepack key list`) | Deletes that key file, so new data is no longer shared with it. Anyone who already knew the master key can still open older data, anywhere they have a copy of the key files. |
| Someone who knew the master key must lose access from now on | `tidepack rekey` | Rewrites the kept history under a brand-new master key. The old key opens nothing written afterwards. |

## Run a rekey

```sh
tidepack rekey                  # keep the recipients in .tidepack.toml, plus this machine's key
tidepack rekey --keep age1pq1…  # keep only these recipients, plus this machine's key
```

On a terminal, `rekey` lists the recipients it will keep and asks before it changes anything. Then it:

1. forgets the snapshots that retention doesn't keep,
2. rewrites every kept snapshot (trees, chunks, sessions, ref owners, and fences) under the new master key, without touching your workspace files,
3. sends the rewritten refs to every configured destination and checks the transfers,
4. switches this checkout to the new repository, destinations, and kept recipients in one config edit.

If the preflight or a transfer fails, the checkout stays bound to its existing repository.

### S3 destinations

Rekey picks an empty sibling prefix. To use another destination you can reach, pass `--destination NAME=s3://bucket/prefix`. A repository at the bucket root needs another bucket.

## Remove the old repository

Rekey prints a cleanup command for each old repository:

- **Upgraded file or SSH storage:** use the remote name and the old repository id.
- **Layout 2 S3:** use the printed **old URL** and the old repository id.
- **Layout 1 S3:** rekey refuses destructive cleanup. Keep the old prefix, or have the bucket administrator remove its repository-owned objects offline. Do that only after you verify the backup and stop older clients.

Run the cleanup again after the grace period to finish removing the old repository. The rules behind it (grace period, upload leases) are in [garbage collection and retention](../formats/gc.md).

The old local store stays on disk until you delete it yourself, after the grace period.

Anyone who copied the old data before the rekey keeps that copy, and no tool can reach it. Rekey protects what is written afterwards.

## Upgrade a repository's object ids

New repositories tell file chunks, trees, and snapshots apart when they compute object ids. Tidepack still opens, writes, verifies, and restores existing version 1 repositories with their original keys and ids.

To convert a checkout to version 2:

```sh
tidepack rekey --upgrade-ids
```

### Before you start

- Allow disk space for both stores.
- Pause other work in that checkout during the conversion.

### What it does

1. Copies every locally kept snapshot and ref into a new repository, including snapshots outside the current retention window.
2. Opens the new store with this machine's identity and verifies its packs and objects.
3. Switches the checkout in one atomic change.

Running it again on a converted checkout reports that it already uses version 2. If it is interrupted before the switch, run it again from the old checkout. An interrupted copy can leave an unreferenced store on disk.

### Keys after the upgrade

The new master key is wrapped for this machine and for the public recipients listed under `[encryption]` in the workspace config.

- Add separately issued machine keys, passphrases, and recovery keys to the new repository again. Their old wraps still open the old repository.
- Other checkouts stay bound to the old repository, and existing snapshot ids still resolve there. Run `tidepack log` in the converted checkout to find the rewritten ids.

### Backups after the upgrade

The upgrade is local. Existing backups still hold the old repository.

1. Push the new history with `tidepack push <remote>`. Push each ref you need.
   - S3 remote settings are updated locally to sibling prefixes named with the new repository id. To choose another location, pass `--destination NAME=s3://bucket/prefix`.
   - A source at a bucket root needs a destination in another bucket.
   - Check that the destination is empty before the first push.
2. Verify the backup: resume the new repository id from a separate store and check its files.

Peers need a client that supports version 2 to open the converted store or backup. Storage-only servers handle opaque packs and key files. Any separate wire or S3 layout requirements still apply.
