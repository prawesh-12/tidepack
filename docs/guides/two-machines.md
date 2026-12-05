# Two machines, one workspace

Work on a laptop, move to a devbox, come back. Tidepack keeps one machine at a time in charge of a workspace's ref, so an agent still running on the machine you left can't overwrite what the other one does. Nothing is merged and nothing is lost: when two machines disagree, the one that isn't in charge has its work kept under a **side ref** such as `main@laptop-1`.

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

1. `tidepack pull` brings the owner's `main`. Your line stays on its side ref; the folder isn't changed.
2. `tidepack diff main@laptop-1 main` shows what differs between the two lines.
3. Pick one:
   - keep the owner's work: `tidepack restore main`;
   - keep yours: `tidepack restore main@laptop-1`, then copy across what you need;
   - take the workspace back: `tidepack take`, `tidepack pull`, then carry on.

Side refs stay until garbage collection forgets them. `tidepack log --all-refs` shows every line.

## Seeing who owns what

```sh
tidepack refs devbox
```

```text
main            3fa9e1c0b2d4  version 7  fence 2  owned by devbox until 2026-12-12 14:55:52 UTC
main@laptop-1   91c04d7e22aa  version 2  fence 0  no owner
```

Every record is opened and checked first: a remote that rolled a ref back, or changed one, is refused (exit code 4). Without a remote, `tidepack refs` lists this store's own refs and what it last learned about their owners.

## When the devbox is the remote

`ssh://devbox` stores snapshots in the devbox's own store. When the laptop takes `main` there, the devbox's next local snapshot sees it at once and goes to `main@devbox-1`, so a hook firing on the devbox after you moved back to the laptop never moves the laptop's ref.
