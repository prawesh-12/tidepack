# Rekey: removing access properly

Two different problems look alike:

- **This machine no longer needs the repository** — take its key away with `tidepack key remove`. That stops this machine opening the store. Anyone who already knew the master key can still open older data, and can unwrap it anywhere they have a copy of the key files.
- **Someone who knew the master key must lose access from now on** — only `tidepack rekey` does that. It rewrites the kept history under a brand-new master key, so the old key opens nothing written afterwards.

```sh
tidepack rekey                  # keep the recipients in .tidepack.toml, plus this machine's key
tidepack rekey --keep age1pq1…  # keep only these recipients, plus this machine's key
```

`rekey` lists the recipients it will keep and asks before changing anything (on a terminal). It then:

1. forgets snapshots retention doesn't keep,
2. rewrites every kept snapshot — trees, chunks, sessions, ref owners and fences — under the new master key, without touching your workspace files,
3. switches this checkout to the new repository in one config edit,
4. pushes the new repository to every remote and prints, for each, the command that deletes the old repository there once its grace period passes:

```sh
tidepack gc --remote devbox --delete-repo <old repository id printed by rekey>
```

The old store stays on disk until you delete it yourself after the grace period. Anyone who copied the old data before the rekey keeps that copy — no tool can reach it. Rekey protects what is written afterwards.

The gc rules behind the deletion command (grace period, upload leases) are in [garbage collection and retention](../formats/gc.md).
