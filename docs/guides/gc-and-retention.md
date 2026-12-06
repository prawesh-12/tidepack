# Garbage collection: forgetting old snapshots and freeing space

Snapshots pile up: every hook turn, every manual snap. `tidepack gc` forgets the old ones history no longer needs and deletes packs nothing uses — carefully, because a push in flight may be about to use them. The exact rules are in [garbage collection and retention](../formats/gc.md); this guide is the short version.

```sh
tidepack gc                 # this store
tidepack gc --dry-run       # show what would happen, change nothing
tidepack gc --remote devbox # a remote, driven from here with your key
tidepack gc --all-remotes   # every remote in .tidepack.toml
```

## What gc keeps

For each ref, gc always keeps the head, plus:

- the newest 50 snapshots (`keep_last`)
- the newest snapshot in each of the last 48 hours (`keep_hourly`)
- the newest snapshot in each of the last 30 days (`keep_daily`)
- anything a remote is known to hold

Change the defaults in `.tidepack.toml`:

```toml
[retention]
keep_last = 50
keep_hourly = 48
keep_daily = 30
```

Forgotten snapshots disappear from `log` and from `@-N` counting, but their bytes stay until their packs are swept. Nothing is deleted the moment it is forgotten.

## What gc deletes, and when

A pack that no kept snapshot uses becomes a *candidate*. It is deleted only when all of these hold:

1. **Grace period passed** — 24 hours by default since it was first marked dead (`--grace 7d` to wait longer; under 1 h is refused).
2. **A fresh re-check agrees** — this gc run marked again and still found it dead.
3. **No push is protecting it** — an active upload lease means a push may be about to reference it, so it stays.

Half-dead packs are *repacked* locally: their live objects are copied into fresh packs and the old pack becomes deletable. `--no-repack` turns that off. Afterwards gc also removes orphan pack files left by crashes and shrinks `meta.db`, printing sizes before and after.

Because of the grace period, the first `tidepack gc` after a cleanup usually reports packs `waiting for the grace period` with the time they become deletable. Run gc again after that time. With `--json` the waiting packs are listed with their ids and mark times.

Remotes need two gc runs to free space: the first run marks dead packs, a later run (after the grace period) deletes the ones still dead. A run that finds a ref head moved underneath it — another machine pushed meanwhile — keeps everything and lets the next run re-decide. That is deliberate: it is what makes gc safe to run while other machines push.

## Cleaning a remote

A remote (an SSH box, a disk, a bucket) never holds your key, so it cannot clean itself. Run gc against it from a machine that can open the store:

```sh
tidepack gc --remote devbox
tidepack gc --all-remotes   # every remote; unreachable ones are named, exit code 1
```

Nothing is lost if you never do: the remote just keeps growing. `tidepack doctor` warns when a remote holding packs has had no gc in 30 days and prints the command to run. Every successful remote gc records when it ran, which is how doctor knows.

On the storage box itself you never run gc — there is no key there, by design. Any machine with a key for the repository can drive it.

## Revoking access for good: `rekey`

Removing someone's key file stops them opening *new* snapshots only if they never knew the master key. To truly revoke, rewrite history under a new master key:

```sh
tidepack rekey                       # keeps this machine's key and the config's recipients
tidepack rekey --keep age1pq1…       # keep only these recipients (plus this machine's)
```

`rekey` confirms the recipient list, rewrites every kept snapshot under the new key, switches this checkout over, and pushes the new repository to every remote — printing the `tidepack gc --remote <name> --delete-repo <old id>` command that removes the old repository from each remote once its grace period passes. Anyone who copied the old data before the rekey keeps that copy; rekey protects what is written afterwards. See [rekey](rekey.md).
