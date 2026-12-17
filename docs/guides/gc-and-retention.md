# Garbage collection: forgetting old snapshots and freeing space

Snapshots pile up: one for every hook turn and every manual snap. `tidepack gc` forgets the old ones that history no longer needs. It deletes packs that nothing uses, and it does so carefully, because a push in flight may be about to use them.

This guide is the short version. The exact rules are in [garbage collection and retention](../formats/gc.md).

```sh
tidepack gc                 # this store
tidepack gc --dry-run       # show what would happen, change nothing
tidepack gc --remote devbox # a remote, driven from here with your key
tidepack gc --all-remotes   # every remote in .tidepack.toml
```

## What gc keeps

For each ref, gc always keeps the head, plus:

- the newest 50 snapshots (`keep_last`),
- the newest snapshot in each of the last 48 hours (`keep_hourly`),
- the newest snapshot in each of the last 30 days (`keep_daily`),
- anything a remote is known to hold.

Change the defaults in `.tidepack.toml`:

```toml
[retention]
keep_last = 50
keep_hourly = 48
keep_daily = 30
```

Forgotten snapshots disappear from `log` and from `@-N` counting. Their bytes stay until their packs are swept, so nothing is deleted the moment it is forgotten.

## What gc deletes, and when

A pack that no kept snapshot uses becomes a *candidate*. gc deletes it only when all three of these hold:

1. **The grace period has passed.** By default that is 24 hours since the pack was first marked dead. Pass `--grace 7d` to wait longer. Less than 1 hour is refused.
2. **A fresh check agrees.** This gc run marked again and still found the pack dead.
3. **No push is protecting it.** An active upload lease means a push may be about to use the pack, so it stays.

gc also tidies up:

- **Repacking.** Packs that are partly dead are repacked locally: their live objects are copied into new packs, and the old pack becomes deletable. `--no-repack` turns this off.
- **Crash leftovers.** gc removes orphan pack files left by crashes.
- **The database.** gc shrinks `meta.db` and prints the sizes before and after.

### Why the first run often deletes nothing

Because of the grace period, the first `tidepack gc` after a cleanup usually reports packs `waiting for the grace period`, with the time they become deletable. Run gc again after that time. With `--json`, the waiting packs are listed with their ids and mark times.

Remotes also need two gc runs to free space. The first run marks dead packs. A later run, after the grace period, deletes the ones that are still dead.

If a run finds that a ref head moved underneath it, because another machine pushed in the meantime, it keeps everything and lets the next run decide again. That is on purpose: it is what makes gc safe to run while other machines push.

## Clean a remote

A remote (an SSH box, a disk, or a bucket) never holds your key, so it can't clean itself. Run gc against it from any machine that can open the store:

```sh
tidepack gc --remote devbox
tidepack gc --all-remotes   # every remote; unreachable ones are named, exit code 1
```

- Never run gc on the storage box itself. There is no key there, by design.
- If you never clean a remote, nothing is lost. The remote keeps growing.
- `tidepack doctor` warns when a remote that holds packs has had no gc for 30 days, and prints the command to run. Every successful remote gc records when it ran, which is how doctor knows.

## Revoke access for good

Cleanup frees space. It doesn't take access away from anyone. To shut out a key that leaked, see [rekey](rekey.md).
