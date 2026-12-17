# Two machines, one workspace

Work on a laptop, move to a devbox, come back. Tidepack keeps one machine at a time in charge of a workspace's ref, so an agent still running on the machine you left can't overwrite what the other one does. Nothing is merged and nothing is lost: when two machines disagree, the one that isn't in charge has its work kept under a **side ref** such as `main@laptop-1`.

A **ref** is a name, such as `main`, for a line of snapshots. A handoff makes the receiving machine the ref's **owner**, the one machine in charge of it. You rarely need to manage this by hand. Read on when Tidepack reports a side ref, or refuses because another machine owns the work.

## What happens to the machine that isn't in charge

Every change of owner raises the ref's **fence**, a number that only goes up. A machine pushes with the fence it got when it last took the ref. If the ref's fence is higher, the ref was taken (or handed off) since then, and the push is **fenced off**:

```text
error: main was handed off to devbox; this machine's snapshot was saved there as main@laptop-1
hint: nothing is lost. `tidepack pull` gets the new owner's work, `tidepack diff main@laptop-1` compares, and `tidepack take` makes this machine the owner again
```

- The remote's `main` doesn't move. The laptop's snapshot is kept on the remote as `main@laptop-1`, and here too.
- The command exits with code 3, so a script or hook can tell.
- From then on, snapshots on the laptop go to `main@laptop-1`, with a warning, because the laptop knows `main` belongs to the devbox:

  ```text
  warning: this workspace was handed off to devbox; saved as main@laptop-1
  ```

  Repeated snapshots (an agent's hook firing every turn) all go to that one side ref. Push it with `tidepack push --ref main@laptop-1`.
- If the laptop had nothing the remote lacks, nothing is kept and the push only says the ref was handed off.

A fence is a number, not a time: a laptop that slept through the whole thing and wakes up still believing it's in charge is refused all the same.

## After a conflict

1. Run `tidepack pull` to fetch the owner's `main`. Your line stays on its side ref, and the folder isn't changed.
2. Run `tidepack diff main@laptop-1 main` to see what differs between the two lines.
3. Pick one:
   - To keep the owner's work, run `tidepack restore main`.
   - To keep yours, run `tidepack restore main@laptop-1`, then copy across what you need.
   - To take the workspace back, run `tidepack take`, then `tidepack pull`, and carry on.

Side refs stay until garbage collection forgets them. `tidepack log --all-refs` shows every line.

## Seeing who owns what

```sh
tidepack refs devbox
```

```text
main            3fa9e1c0b2d4  version 7  fence 2  owned by devbox until 2026-12-12 14:55:52 UTC
main@laptop-1   91c04d7e22aa  version 2  fence 0  no owner
```

Every record is opened and checked first. A remote that rolled a ref back, or changed one, is refused with exit code 4. Without a remote, `tidepack refs` lists this store's own refs and what it last learned about their owners.

## Owning a ref

A ref on a remote can have an **owner**: the machine whose snapshots and pushes move it. Make this machine the owner:

```sh
tidepack take devbox
```

```text
this machine now owns main on devbox
```

- `take` works when nobody owns the ref, when the owner's lease ran out (7 days without a push), or when this machine owns it already. Each push by the owner that sends new snapshots renews the lease.
- Taking from an owner whose lease is still live needs `--force`, and says whose ref you took:

  ```text
  error: main is owned by devbox, whose lease has not run out
  hint: its lease runs until 2026-12-12 14:55:52 UTC by the remote's clock; `tidepack take --force` takes it anyway, and that machine's later pushes go to a side ref
  ```

- Lease times are decided by the remote's clock only, so machines with clocks that disagree still agree on who owns what.
- A ref nobody ever took has no owner, and every machine pushes to it as before.

## Ready: what is saved, sent and still only here

`tidepack ready [REMOTE]` answers "what is still only on this laptop?" from what it observes. It prints a few lines, or one object with `--json`. The field table is in [CLI exit codes and JSON](../formats/cli-exit-codes.md).

`ready` changes nothing on any remote:

- Without a remote, it opens the store read-only and connects nowhere, however many remotes are configured.
- With a remote, it makes authenticated reads only. It takes no snapshot, and it doesn't push, pull, claim, or create a remote.
- Naming a remote may update this machine's record of the ref it read, which protects against rollback. The output says so when that happens.

```text
workspace  shop-api  (ref main, git: standalone)
saved      snapshot 3fa9e1c0b2d4, 2 files changed since
sessions   1 session file newer than that snapshot
remote     not checked (name one: tidepack ready devbox)
next       take a snapshot or hand off; nothing has left this machine yet
```

With a remote checked and edits still unsaved:

```text
remote     devbox: matches 3fa9e1c0b2d4 (fence 6, owned by this machine), checked 21:14:05
next       review the 2 local changes; the remote has the snapshot, not these edits
```

The remote line can also read:

| Remote line | Means |
|---|---|
| `no copy yet` | The remote doesn't have this ref |
| `behind (has a1b2c3d4e5f6, an older snapshot)` | The remote lacks your newest snapshot |
| `ahead (has 9f8e7d6c5b4a; inspect before handing off)` | The remote has snapshots you don't |
| `diverged (both have snapshots the other lacks)` | Both machines saved work |
| `unknown (unreachable: connection timed out)` | The remote couldn't be checked |

### How the summary state is chosen

`--json` reports `observed_at_ms`, the local clock time when the remote was read, so a later check is never confused with an earlier one. The summary `state` is chosen in this order:

1. An integrity failure, such as a ref that rolled back, was tampered with, or vanished after being seen, exits 4 with an error object instead of a report.
2. No local snapshot: `local_only`.
3. Unsaved file or session changes, or a saved snapshot the remote doesn't have yet (`behind` or `absent`): `changes_pending`, even when the refs agree.
4. Proven divergence: `diverged`.
5. An observed match with no known changes and no unknown facts: `remote_matches`.

A remote that is ahead, or that couldn't be checked, leaves the summary `unknown` with the matching blocker. With no remote named, `local_only` means only local facts were checked. It never claims there is no remote copy.

A completed check exits 0 even when blockers remain. Each blocker also shows in `next_action`: `fix_git_layout`, `snapshot`, `review_local_changes`, `inspect_remote`, `name_a_remote`, `handoff`, `resume`, or `none`. `resume` means another machine handed this work off and nobody has picked it up yet. The `next` line shows the command to run.

## When the devbox is the remote

`ssh://devbox` stores snapshots in the devbox's own store. When the laptop takes `main` there, the devbox's next local snapshot sees it at once and goes to `main@devbox-1`, so a hook firing on the devbox after you moved back to the laptop never moves the laptop's ref.

To move back cleanly, run `tidepack handoff --here` on the devbox first. It releases `main` in the devbox's own store, so the laptop's `resume` needs no `--force`. See [bringing it back](handoff.md#bringing-it-back).

