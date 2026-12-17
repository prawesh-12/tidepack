# 0030. One command sets up a workspace, and updates go through the installer

- **Status:** Accepted
- **Date:** 2026-12-17

## Context
New users had to run four commands before Tidepack protected anything: `init`, `hooks install`, a first `snap`, and a plugin install that needed a clone of this repository. People skipped the first snapshot, so the agent's first turn had nothing to go back to. Plugin users on Homebrew or Cargo had no checkout to point `--plugin-dir` at. Upgrading meant remembering which installer was used.

Claude Code and Codex now install plugins from a GitHub repository that holds a marketplace file at its root ([Claude Code marketplaces](https://code.claude.com/docs/en/plugin-marketplaces), [Codex plugins](https://developers.openai.com/plugins/build/plugins)).

## Options considered
| Option | For | Against |
|---|---|---|
| Keep `init` minimal, print the next commands | No surprise writes | Every user must read and type four commands. The first turn is often unprotected |
| A separate `tidepack setup` command | `init` stays as it was | Two commands that sound alike. Users still pick the wrong one |
| **`init` writes the hook for agents that have run here, then takes the first snapshot** | One command protects the first turn | `init` writes to `.claude/settings.local.json` or `.codex/hooks.json` |
| `update` downloads and swaps its own binary | Works for every install route | A security tool gets its own download, signature and replace code, and can fight the package manager that owns the file |
| **`update` runs the installer that put this binary there** | Reuses the checks Homebrew and Cargo already do | Archive installs still update by hand |

## Decision
- `tidepack init` adds the `Stop` hook ([ADR 0014](0014-hooks-on-stop-never-block.md)) to the workspace's own settings for each agent whose home folder (`$CLAUDE_CONFIG_DIR`, `$CODEX_HOME`) exists. It then takes the first snapshot, `initial snapshot`, even of an empty folder. The hook files are written first, so they are part of that snapshot and `status` reads clean. `--no-hooks` skips the hook. A hook that can't be written is a warning, never a failed `init`. Running `init` again in a workspace is safe: it adds a missing hook, takes the first snapshot if there is none, and changes nothing else. Only `--name` and `--recipient`, which need a new store, make a second `init` fail.
- `tidepack update` finds how this binary was installed from its own path: under a Homebrew `Cellar/tidepack-cli/` folder it runs `brew upgrade prawesh-12/tap/tidepack-cli`; in `$CARGO_HOME/bin` with a `tidepack-cli` entry in Cargo's install record it runs `cargo install tidepack-cli --locked`. Anything else exits 1 with reason `not_updatable` and changes nothing. Tidepack never downloads a binary itself.
- The repository root holds `.claude-plugin/marketplace.json` and `.agents/plugins/marketplace.json`, both named `tidepack`, so `claude plugin install tidepack --marketplace prawesh-12/tidepack` and `codex plugin add tidepack@tidepack` work without a clone.
- The plugins gain two skills that run only when the user types them: `setup` runs `tidepack init`, and `undo` previews `tidepack restore`, asks, then restores. Both stay inside the workspace and are reversible: `restore` saves the folder first. Every send, claim, enrollment and `--force` stays a terminal command.

## Consequences
- A new user needs two commands, or one plugin install and `/tidepack:setup`.
- A workspace made by 0.3.0 or earlier has no initial snapshot. `ready` still reports `no_snapshot` for it.
- `init` changes agent settings files in the workspace. They are personal (`settings.local.json`) or project files the user can remove with `tidepack hooks uninstall`.
- Revisit `update` if Tidepack ships through another package manager, or if signed self-update becomes available without home-made verification.
