# Tidepack for Codex

Two skills over the installed `tidepack` CLI. Nothing here runs on its own: the status skill only inspects, and the handoff skill only prepares — applying and resuming are terminal commands left for the user.

- `tidepack` — may be invoked by the model (`$tidepack`); runs `tidepack --version` and `tidepack ready [--json]` (with a named remote only when the user named one).
- `tidepack-handoff` — explicit only (`policy.allow_implicit_invocation: false` in its `agents/openai.yaml`); the user invokes it as `$tidepack-handoff`. It prepares a reviewed move and prints the exact terminal commands.

The package contains no hooks, scripts, or binaries. Automatic snapshots stay with the CLI's own hook (`tidepack hooks install codex`), which Codex reviews and trusts separately; installing this plugin never installs or trusts a hook.

## Install (local, for testing)

Copy the package in, then merge this entry into your personal marketplace (`local`) — create the parent directory first, and never truncate an existing `marketplace.json`: the merge below replaces only any previous `tidepack` entry and leaves unrelated plugins intact:

```sh
mkdir -p "$HOME/.codex/plugins"
cp -R integrations/codex "$HOME/.codex/plugins/tidepack"
python3 - <<'PYEOF'
import json, pathlib
path = pathlib.Path.home() / ".agents/plugins/marketplace.json"
path.parent.mkdir(parents=True, exist_ok=True)
data = json.loads(path.read_text()) if path.exists() else {}
data.setdefault("name", "local")
entry = {
    "name": "tidepack",
    "version": "0.3.0",
    "description": "Check what is saved and move this task to another machine with the tidepack CLI.",
    "source": {"source": "local", "path": "./.codex/plugins/tidepack"},
}
data["plugins"] = [p for p in data.get("plugins", []) if p.get("name") != "tidepack"] + [entry]
path.write_text(json.dumps(data, indent=2) + "\n")
PYEOF
MP_NAME=$(python3 -c 'import json,pathlib; p=pathlib.Path.home()/".agents/plugins/marketplace.json"; print(json.loads(p.read_text()).get("name", "local") if p.exists() else "local")')
codex plugin add "tidepack@$MP_NAME"
```

Codex discovers the packaged root manifest at `plugin.json`. The status skill appears in the model's skill list; the handoff skill stays hidden from implicit invocation and runs only when you invoke `$tidepack-handoff` explicitly.

## Update and removal

Update by replacing the copied folder and reinstalling:

```sh
rm -rf "$HOME/.codex/plugins/tidepack"
mkdir -p "$HOME/.codex/plugins"
cp -R integrations/codex "$HOME/.codex/plugins/tidepack"
MP_NAME=$(python3 -c 'import json,pathlib; p=pathlib.Path.home()/".agents/plugins/marketplace.json"; print(json.loads(p.read_text()).get("name", "local") if p.exists() else "local")')
codex plugin add "tidepack@$MP_NAME"
```

Then start a new Codex session so it loads the updated package. Remove with `codex plugin remove "tidepack@$MP_NAME"`, then delete `"$HOME/.codex/plugins/tidepack"` and remove only the `tidepack` entry from `"$HOME/.agents/plugins/marketplace.json"` (filter `plugins` by name; unrelated entries must survive — delete the file itself only if it is now empty and you created it for Tidepack): the plugin changed no settings files, installed no hook, and holds no state, so pre-existing Codex hooks and settings are exactly as they were. `tidepack hooks uninstall` is separate and only touches hooks the CLI itself installed. Because Codex records hook trust against the hook definition's hash, an updated CLI hook needs the `/hooks` review again — a plugin install is never proof of trust.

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
