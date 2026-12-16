# Your first undo

Take a snapshot, let an agent work, and put everything back with one command.

## Set up a workspace

```sh
cd ~/code/shop-api
tidepack init
```

`init` creates an encrypted store for this folder (under `~/.local/share/tidepack/`), a key for this machine if there isn't one yet (`~/.config/tidepack/identity.txt`), and `.tidepack.toml`. Commit `.tidepack.toml` or not, as you like; it holds no secrets.

Make a recovery key now, in case this machine is lost, and keep it somewhere safe. It is shown only once:

```sh
tidepack key add --recovery
```

### Bring along ignored folders

By default a snapshot holds what git would track or that is untracked, plus `.git/` itself. To also capture ignored folders such as `node_modules`, list them in `.tidepack.toml`:

```toml
[include]
ignored = ["node_modules", "target", ".venv"]
```

Secrets such as `.env` and private keys are always left out. `tidepack snap --show-excluded` lists what was left out and why.

## Snapshot, look, undo

```sh
tidepack snap -m "before the refactor"   # snapshot 3fa9e1c0b2d4 (1834 files read, 48.2 MB new)
# … the agent works …
tidepack status                          # what changed since the newest snapshot
tidepack diff @                          # the same, as one line per path
tidepack restore @                       # put the folder back as it was
```

`restore` first snapshots the folder as it is now and prints that snapshot's id, so the restore itself can be undone:

```text
saved the folder as 91c04d7e22aa; undo this restore with `tidepack restore 91c04d7e22aa`
restored 3fa9e1c0b2d4: 3 files written, 0 fixed, 2 deleted
```

Use `--dry-run` to see what a restore would change first. Restore never deletes files that snapshots don't track (ignored or excluded files). If it would have to, for example because a folder holding a `.env` must go, it stops before changing anything and lists them; `--force` deletes them.

Take that first snapshot before the agent starts, and after your own edits. A hook snapshots at the *end* of a turn, so anything you typed that the agent then overwrote was never saved on its own.

To check before you undo, use the id `snap` printed: `tidepack diff <id>`, then `tidepack restore <id> --dry-run`. A full restore also puts `.git/` back as it was, and it does not rewind the agent's chat.

## Naming snapshots

| Name | Means |
|---|---|
| `@` | the newest snapshot |
| `@-2` | two snapshots before it |
| `main`, `main@-1` | a ref, and the snapshot before its newest |
| `3fa9e1` | any snapshot whose id starts with these hex digits (6 or more) |

`tidepack log` lists snapshots with their ids; `tidepack show <name>` shows one.

## Scripts

Every command takes `--json` and then prints exactly one JSON object on stdout, an error object if it failed. Exit codes are fixed; see [CLI exit codes and JSON](../formats/cli-exit-codes.md).
