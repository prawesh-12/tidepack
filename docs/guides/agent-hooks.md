# Automatic snapshots from agent hooks

A hook makes Claude Code or Codex run `tidepack snap` at the end of every agent turn. Every state you might want back is then saved, including files the agent changed through shell commands.

## Install the hook

`tidepack init` adds the hook for each agent that has run on this machine, that is, each agent whose home folder exists (`$CLAUDE_CONFIG_DIR`, `$CODEX_HOME`). It also saves the first snapshot, so the agent's first turn can be undone.

For a workspace made with `init --no-hooks`, by Tidepack 0.3.0 or earlier, or before you first used an agent, run `tidepack init` again. It adds only what is missing. To name one agent:

```sh
tidepack hooks install claude
tidepack hooks install codex
```

Then let the agent load it:

- **Claude Code:** restart running sessions, so they read the new settings.
- **Codex:** open Codex, run `/hooks`, and trust the Tidepack hook. Codex skips hooks you haven't trusted.

## Check that it works

End one agent turn, then run:

```sh
tidepack hooks status
```

It prints one line per agent and settings file (installed, not installed, or unreadable) and the last thing the hook did in this workspace: saved a snapshot, found no changes, found another snapshot being saved at the same moment, or skipped the turn because the store was busy or an error happened. The same data is in the `recent_events` field of `--json`.

Installed settings alone don't prove that turns are saved. If no event is recorded, the hook may never have run. An event marked `historical` comes from a hook that is no longer installed. The record format is in [local state](../formats/local-state.md#hook-health-records).

A workspace made by Tidepack 0.3.0 or earlier has no first snapshot. Run `tidepack snap` before the agent starts, or the first turn has nothing to go back to. If the hook skipped a turn, `tidepack undo` goes back over more than one turn. `hook.log` records skipped turns.

## Where the hook goes

| Command | File |
|---|---|
| `hooks install claude` | `.claude/settings.local.json` in the workspace. Personal, not shared with your team. |
| `hooks install claude --shared` | `.claude/settings.json` in the workspace |
| `hooks install claude --user` | `settings.json` in Claude Code's home (`$CLAUDE_CONFIG_DIR` or `~/.claude`) |
| `hooks install codex` | `.codex/hooks.json` in the workspace |
| `hooks install codex --user` | `$CODEX_HOME/hooks.json` (or `~/.codex/hooks.json`) |

For Claude Code, the entry looks like this:

```json
{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"tidepack snap --hook claude --quiet","timeout":60}]}]}}
```

If `tidepack` is not on the agent's `PATH`, the full path of the binary you ran is written instead.

### Why the `Stop` event

- `Stop` fires when the agent has finished acting, so the folder is in a consistent state.
- `PostToolUse` fires many times per turn, in the middle of a change.
- `SessionEnd` gives too little time to save a large workspace.

The hook is not async. The next turn must not start editing while the snapshot is still reading files.

### Your settings are kept

- `hooks install` adds Tidepack's entry to `hooks.Stop` and leaves every other hook and setting as it was, key order included. Running it again changes nothing.
- A settings file that isn't valid JSON is refused and left untouched.
- Before the first change, the original file is saved once to `<file>.tidepack-bak`. Writes go through a temporary file and a rename.
- `hooks uninstall` removes only Tidepack's entries, and the containers Tidepack created for them.

## What the hook does

`tidepack snap --hook <agent>` reads the JSON the agent sends on stdin, which names the working folder and the session. It finds the workspace from that folder and saves a snapshot with the session in it. The snapshot message names both, such as `turn end (claude, session 3b5f9abc)`.

- It always exits 0 and prints nothing on stdout. It never exits 2, which would stop the agent from finishing its turn.
- Outside a Tidepack workspace it does nothing and exits 0, so a `--user` install is harmless in other projects.
- It waits at most 10 seconds for a busy store, then skips the turn.
- Errors and timings go to `$TIDEPACK_STATE_DIR/hook.log`, one line each. The log rotates at 1 MiB and keeps one old file.
- With `--quiet`, as installed, the only output is one line on stderr when a turn is skipped: `tidepack: snapshot skipped (see <log path>)`.
- If this machine no longer owns the work, after a handoff, the snapshot goes to a separate ref, and the log says so.

## Cost per turn

A turn with small changes takes under 300 ms once the file-status cache is warm. A rebuild that rewrites a 100 MB binary is the expensive case. On the reference laptop it took 9.5 s, almost all of it spent splitting, compressing, and encrypting the new binary. See the [benchmark results](../../bench/results/2026-12-06-prawesh-asus-vivobook.md). Leave such folders out of `[include] ignored` if you don't need them in every snapshot.
