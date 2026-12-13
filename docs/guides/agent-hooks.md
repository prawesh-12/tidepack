# Automatic snapshots from agent hooks

Snapshot at the end of every agent turn, so every state you might want back exists. Take a baseline snapshot first (`tidepack snap` before the agent starts): `@-1` names the parent of the newest snapshot, so after one captured turn `tidepack restore @-1` returns to that baseline. Without a baseline, the first hook snapshot has no parent to restore to; and if the hook skipped a turn (see `hook.log`), `@-1` spans more than one turn. That includes edits the agent made through its shell, which the agent's own rewind cannot see.

```sh
tidepack hooks install claude
tidepack hooks install codex
tidepack hooks status
```

## What gets installed

Claude Code (Stop event, defaulting to your personal project settings):

```json
{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"tidepack snap --hook claude --quiet","timeout":60}]}]}}
```

| Target | File |
|---|---|
| `hooks install claude` | `.claude/settings.local.json` in the workspace (personal, not shared) |
| `hooks install claude --shared` | `.claude/settings.json` in the workspace |
| `hooks install claude --user` | `<Claude home>/settings.json` (`$CLAUDE_CONFIG_DIR` or `~/.claude`) |
| `hooks install codex` | `.codex/hooks.json` in the workspace |
| `hooks install codex --user` | `$CODEX_HOME/hooks.json` (or `~/.codex/hooks.json`) |

If `tidepack` is not on the agent's `PATH`, the absolute path of the binary you ran `hooks install` with is written instead. Why only `Stop`: it fires when the agent has finished acting, so the folder is consistent; `PostToolUse` fires mid-change many times a turn, and `SessionEnd` has too small a time budget for a big workspace. The hook is not async: the next turn must not start editing while the snapshot is still reading.

After installing for Codex, open Codex and run `/hooks` to review and trust the Tidepack hook; Codex skips untrusted hooks. After installing for Claude Code, restart running Claude sessions so they read the new settings.

## Merging is careful

`hooks install` parses the existing settings file and adds Tidepack's handler to `hooks.Stop`, leaving every other hook and setting as it was (key order included). Re-running it changes nothing. A file that is not valid JSON is refused and left untouched. Before the first change, the original bytes are saved once to `<file>.tidepack-bak`. Writes go through a temp file plus rename.

`hooks uninstall` removes only handlers whose command is Tidepack's, cleaning up containers Tidepack created and leaving the rest as parsed. `hooks status` prints one line per agent and target file: installed, not installed, or file unreadable.

## Hook health

Configuration is not evidence. Alongside the target lines, `hooks status` reports the latest recorded outcome per agent for the current workspace — a captured snapshot, a no-change turn, a ref that kept moving, or a skip (`busy`/`error`) — in human lines and in the `recent_events` JSON field (see [CLI exit codes](../formats/cli-exit-codes.md) and [local state](../formats/local-state.md#hook-health-records)). An event is `historical` when no target for that agent is currently installed. No recorded event means unknown: the hook may never have run, was uninstalled, or its record is absent — `hooks status` never upgrades configuration alone into "turns are captured".

## The hook itself

`tidepack snap --hook <agent>` reads the JSON the agent sends on stdin (working folder, session id), finds the workspace from its `cwd`, and snapshots with the session captured and named in the snapshot message (`turn end (claude, session 3b5f9abc)`). Guarantees:

- It always exits 0 and prints nothing on stdout. Exit code 2, which would block the agent from stopping, is never produced.
- Outside a Tidepack workspace it exits 0 silently, so a `--user` install is harmless everywhere else.
- It waits at most 10 seconds for a busy store, then skips the turn.
- Errors and timings go to `$TIDEPACK_STATE_DIR/hook.log` (one line each, rotated at 1 MiB keeping one old file). With `--quiet` (as installed), the only stderr output ever is one line on failure: `tidepack: snapshot skipped (see <log path>)`.
- If this machine no longer owns the ref (after a handoff), the snapshot goes to the side ref, noted in the log.

The per-turn budget is under 300 ms for small changes with a warm stat cache. A rebuild that rewrites a 100 MB binary is the expensive case: on the reference laptop it took 9.5 s, almost all of it chunking, compressing and sealing the new binary (see [benchmark results](../../bench/results/2026-12-06-prawesh-asus-vivobook.md)). Leave such folders out of `[include].ignored` if you don't want them in every turn's snapshot.
