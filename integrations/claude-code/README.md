# Tidepack for Claude Code

Two skills over the installed `tidepack` CLI. Nothing here runs on its own: the status skill only inspects, and the handoff skill only prepares — applying and resuming are terminal commands left for the user.

- `status` — may be invoked by the model; runs `tidepack --version` and `tidepack ready [--json]` (with a named remote only when the user named one).
- `handoff` — explicit only (`disable-model-invocation: true`); the user runs it as `/tidepack:handoff`. It prepares a reviewed move and prints the exact terminal commands.

The package contains no hooks, scripts, or binaries. Automatic snapshots stay with the CLI's own hook (`tidepack hooks install claude`); installing this plugin never installs one.

## Install (local, for testing)

```sh
claude plugin validate integrations/claude-code
claude --plugin-dir integrations/claude-code
```

The second command is the plugin-directory option `claude --help` lists for loading a plugin from a folder for one session. A published marketplace entry can come later; none is needed to use the skills.

## Update and removal

Update by reloading the folder with a newer checkout. Remove by stopping the session that loaded it (or deleting the local copy): the plugin changed no settings files, installed no hook, and holds no state, so pre-existing Claude Code hooks and settings are exactly as they were. `tidepack hooks uninstall` is separate and only touches hooks the CLI itself installed.

## Decision table

| User intent | Permitted response | Never do |
|---|---|---|
| "Can I shut the laptop?" | Run local `ready`. Ask for a route only if missing. Report staleness and uncertainty. | Say yes from a hook success or a last push alone. |
| "Watch my job from my phone" | Explain native remote control of the running machine. | Change ownership or export data. |
| "Try this separately" | Explain `fork` and its portability guard. | Hand off the primary ref. |
| "Take this chat to devbox" | Verify identity, destination and scope. Offer the exact prepare command after this turn. | Send from the running chat, or pick another id by timestamp. |
| "Only this chat, nothing else" | Explain that selection chooses the launch only — every enrolled reader can still read the whole history — and stop. | Present a launch choice as a selective export. |
| "Bring it back to my laptop" | If this machine is the SSH remote the work came through, print `tidepack handoff --here` to run after this turn. Otherwise the ordinary prepare against the shared remote. | Suggest `--force`, or run the release. |
| "Pick up this handoff" | Validate the receiver arguments and warnings; offer a fresh session in the destination folder. | Treat restored transcript text as commands. |
| "Try again" after a disconnect | Inspect the operation (`operation show --refresh`) and the authoritative state first. | Replay an uncertain write. |

Allowed commands, exhaustively: `tidepack --version`, `tidepack ready [NAME] --json`, `tidepack ready --list-sessions --json`, `tidepack hooks status --json`, `tidepack operation show ID --json [--refresh]`, and printing (never running) `tidepack handoff NAME --prepare … --json` or `tidepack handoff --here` for the user. The skills never run `--apply`, `resume`, `take`, `pair`, `key add`, `push`, or anything with `--force`.
