# Handoff: moving a workspace and its conversation to another machine

`handoff` snapshots the workspace (including agent session files), pushes what's new to a remote, and gives up ownership in the same compare-and-swap that moves the ref. There is no moment where the remote has the new snapshot but this machine still owns the workspace. `resume` on the other machine pulls it, claims ownership, restores the folder (at any path), places the agent session with its recorded paths rewritten, and prints the command that continues the conversation.

```sh
# on the laptop, in the workspace:
tidepack handoff devbox
```

```text
handed off 'shop-api' to devbox (snapshot 3fa9e1c0b2d4, 2.1 MB sent)
on devbox run:
    tidepack resume shop-api
```

Coming back is the same two commands in the other direction, and only the changed pieces travel.

## Before the first handoff

The other machine needs a key that can open the store. On the machine that will resume, run `tidepack key show`, and on this machine add that recipient:

```sh
tidepack key add age1pq1…   # the other machine's `key show` output
```

KEY files added this way reach the remote on the next push. If the other machine resumes first with a key that was never added, it stops with a message explaining how to fix it (copy the identity file, use the recovery key, or add a passphrase key from a machine that can open the store).

## Resuming

```sh
tidepack resume shop-api                  # find the store on this machine by name
tidepack resume shop-api --from s3://my-bucket/workspaces
tidepack resume shop-api --to ~/code/shop-api-copy
tidepack resume shop-api --launch         # resume, then run the agent's resume command
```

How `resume` finds things:

- With `--from <url>`, it learns the repository id from the remote (the bucket's config object, a folder listing, or the id given as the workspace argument for `ssh://`), creates a local store from the remote's sealed config and key files when this machine has none, then pulls.
- Without `--from`, it searches this machine's stores by workspace name (or repository id prefix). If the workspace you run it in (or any remote this store has synced with) holds the ref, that remote is the source of truth; otherwise this machine's own store is the source. That is the case where the machine you are resuming on *is* the ssh remote. Several matches are listed with their ids; name one to choose.
- The folder is `--to` if given, else this repository's existing checkout on this machine, else the folder recorded in the snapshot when it doesn't exist or is empty. Anything else is an error asking for `--to`.
- The ref is claimed before anything is restored. If another machine owns it under a live lease, resume refuses (exit 3) and names that machine; `--force` takes it anyway, and `--force` also backs up (rather than refuses) session files that differ on this machine.
- If the folder is an existing checkout, its current state is snapped first, exactly as `restore` saves before restoring.
- Sessions are imported unless `--no-sessions` is given: files land where the agent expects them under the new path, recorded working folders are rewritten, and one line per agent is printed, such as:

```text
cd /home/bob/shop-api && claude --resume 3b5f…
```

`--launch` replaces the Tidepack process with that command (all stores closed first). Without a known-format session there is nothing to launch.

## While you're away

After a handoff, snapshots on the machine you left go to a side ref such as `main@laptop-1` (you'll be told once). Nothing is lost and nothing is merged: when you resume back, `main` takes the other machine's line and your side ref keeps yours, ready to diff.

When resume replaces a registered checkout with unsaved changes, it first records those changes on a side ref of the checkout’s previous ref. The command prints the saved name and includes it in the JSON field `saved_ref`. A clean checkout needs no recovery ref. After resume, the checkout follows the requested ref.

If an agent session file changed in the last ten seconds, `handoff` warns that the agent may still be running; the snapshot holds complete lines only.

## When something goes wrong

| Message | What to do |
|---|---|
| `… is owned by …, whose lease has not run out` (exit 3) | That machine is working. Wait, or `tidepack resume --force` to take over anyway. |
| `no store on this machine matches …` | Pull it first: `tidepack resume <name> --from <url>`. |
| `this machine's identity … cannot open the store` | Add this machine's key (see above), copy the identity file, or unlock with the recovery key. |
| `… exists and is not empty` (choosing a folder) | Pass `--to <empty-or-new-dir>`. |
| session files differ on import | Resume stopped after restoring; re-run with `--force` to back the local copies up to `<name>.tidepack-bak-<time>` and place the snapshot's. |
