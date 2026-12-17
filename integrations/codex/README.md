# Tidepack for Codex

Four skills over the installed `tidepack` CLI. Nothing here sends anything: moving work between machines stays a terminal command for the user.

- `tidepack`: may be invoked by the model (`$tidepack`). Runs `tidepack --version` and `tidepack ready [--json]`, with a named remote only when the user named one.
- `tidepack-setup`: explicit only (`policy.allow_implicit_invocation: false` in its `agents/openai.yaml`), as `$tidepack-setup`. Runs `tidepack init`, which saves the first snapshot and adds the per-turn hook.
- `tidepack-undo`: explicit only, as `$tidepack-undo`. Shows what `tidepack undo` would change, asks, then undoes. The folder is saved first, so the undo can itself be undone. Typing it again goes one more turn back.
- `tidepack-handoff`: explicit only, as `$tidepack-handoff`. Prepares a reviewed move and prints the exact terminal commands.

The package contains no hooks, scripts, or binaries. The per-turn hook belongs to the CLI: `tidepack init` adds it, and Codex reviews and trusts it separately with `/hooks`. Installing this plugin never installs or trusts a hook.

## Install

```sh
codex plugin marketplace add prawesh-12/tidepack
codex plugin add tidepack@tidepack
```

The repository root's `.agents/plugins/marketplace.json` lists this folder, so no clone is needed. Start a new Codex session afterwards. To test changes from a checkout, run `codex plugin marketplace add ./` at the repository root instead.

## Update and removal

Update with `codex plugin marketplace upgrade tidepack`, then start a new session. Remove with `codex plugin remove tidepack@tidepack` and `codex plugin marketplace remove tidepack`. The plugin changes no settings files and holds no state. `tidepack hooks uninstall codex` is separate and only touches the hook the CLI installed. Because Codex records hook trust against the hook definition, a changed CLI hook needs the `/hooks` review again. A plugin install is never proof of trust.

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
| "Set up Tidepack here" | Only on the typed setup skill: check the binary, then run `tidepack init --json` and report the snapshot and hooks. | Make a recovery key in the chat. |
| "Undo that" | Only on the typed undo skill: show the `undo --dry-run` result, ask, then undo without `--force`. | Restore without the user's yes, or claim the conversation was rewound. |
| "Try again" after a disconnect | Inspect the operation (`operation show --refresh`) and the authoritative state first. | Replay an uncertain write. |

Allowed commands, exhaustively: `tidepack --version`, `tidepack ready [NAME] --json`, `tidepack ready --list-sessions --json`, `tidepack hooks status --json`, `tidepack operation show ID --json [--refresh]`, `tidepack log`, `tidepack status --json`, `tidepack undo --dry-run --json`, `tidepack restore TARGET --dry-run --json`; on the typed setup skill `tidepack init --json`; on the typed undo skill, after the user says yes, `tidepack undo --json` or `tidepack restore TARGET --json`; and printing (never running) `tidepack handoff NAME --prepare … --json` or `tidepack handoff --here` for the user. The skills never run `--apply`, `resume`, `take`, `pair`, `key add`, `push`, or anything with `--force`.
