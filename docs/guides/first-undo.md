# Your first undo

In five minutes you will save a project folder, change it, and put it back with one command. You need Tidepack [installed](../install.md).

## Set up the folder

Run `init` at the root of your project, the folder that holds `.git`:

```sh
cd ~/code/shop-api
tidepack init
```

```text
initialized workspace 'shop-api' (repository 88e966427aa1956ff8cee0260b3601a5, encrypted)
saved the first snapshot 35f0728c006b (31 files, 15.4 KB stored)
claude: snapshot after every turn (.claude/settings.local.json); restart Claude Code to load it
codex: snapshot after every turn (.codex/hooks.json); open Codex and run /hooks to trust it
next: work as usual. `tidepack undo` undoes the last agent turn
tip: make a recovery key in case this machine is lost: tidepack key add --recovery
```

What `init` did:

- Made an encrypted store for snapshots under `~/.local/share/tidepack/`, outside your project.
- Added `.tidepack.toml` to the project. It holds no secrets, so you can commit it.
- Added a [hook](agent-hooks.md) for each agent that has run on this machine, in `.claude/settings.local.json` and `.codex/hooks.json`. The hook saves a snapshot after every agent turn. You can keep these files out of Git.
- Saved the first snapshot.

Make the recovery key now. It is shown only once, so put it in a password manager:

```sh
tidepack key add --recovery
```

## Change something

Let the agent work, or edit a file yourself. Then see what changed:

```sh
tidepack status
```

```text
2 changes since 35f0728c006b
A  src/cache.rs
M  src/main.rs
```

`M` means changed, `A` added, and `D` deleted.

## Go back

Preview first. Nothing changes yet:

```sh
tidepack undo --dry-run
```

```text
going back to 35f0728c006b (2m ago, "initial snapshot")
restoring 35f0728c006b would write 31 files (27.8 KB) and delete 1 path
M  src/main.rs
D  src/cache.rs
```

Then undo:

```sh
tidepack undo
```

```text
going back to 35f0728c006b (2m ago, "initial snapshot")
saved the folder as 9e0869428d24; undo this restore with `tidepack restore 9e0869428d24`
restored 35f0728c006b: 31 files written, 0 fixed, 1 deleted
```

The folder is back as it was. Tidepack saved it first, so `tidepack restore 9e0869428d24` brings your changes back if you change your mind.

## What to know next

- **Run `undo` again to go further back.** Each run goes back one more saved state. When there is no earlier snapshot with different files, it says `there is nothing to undo`.
- **Go to any snapshot.** `tidepack log` lists them. `tidepack restore <id>` goes to one.
- **Save a snapshot yourself** with `tidepack snap -m "before the refactor"`. Do this after your own edits and before the agent starts. A hook saves only at the end of a turn.
- **Every file goes back**, including files that only the agent's shell commands changed and files you never committed to Git.
- **The conversation isn't rewound.** The files go back, but the agent still remembers what it did. Tell it what you undid.
- **`.git/` goes back too**, including your branch and staged changes.
- **Some files are never touched.** `.env` files, private keys, and ignored folders aren't in snapshots, so a restore leaves them alone. If a restore must remove one, for example because the folder that holds a `.env` goes away, it stops before changing anything and lists the files. `tidepack restore <id> --force` deletes them. `undo` never uses `--force`.
- **Check before you undo.** `tidepack diff <id>` lists what differs from a snapshot, and `--dry-run` shows what a restore or undo would change.

## Capture ignored folders

A snapshot holds every file that Git tracks or that is untracked, plus `.git/`. Git-ignored folders are left out. To capture some of them, such as build folders, list them in `.tidepack.toml`:

```toml
[include]
ignored = ["node_modules", "target", ".venv"]
```

`tidepack snap --show-excluded` lists what a snapshot leaves out and why.

## Name a snapshot

| Name | Means |
|---|---|
| `@` | The newest snapshot |
| `@-2` | Two snapshots before the newest |
| `main`, `main@-1` | The newest snapshot on the ref `main`, and the one before it |
| `3fa9e1` | The snapshot whose id starts with these characters. Use 6 or more. |

`tidepack log` lists snapshots with their ids. `tidepack show <name>` shows one.

## Use it in scripts

Every command takes `--json` and then prints exactly one JSON object on stdout, or an error object if it failed. Exit codes are fixed. See [CLI exit codes and JSON](../formats/cli-exit-codes.md).

The [user guide](../user-guide.md#undo-what-an-agent-did) covers every option.
