# 0032. Find tidepack on the remote when PATH misses it

- **Status:** Accepted
- **Date:** 2026-12-17

## Context
`pair`, `push`, `pull`, `handoff` and `resume` over `ssh://` run `tidepack` on the other machine through `ssh host -- tidepack …`. That command runs in a non-interactive shell, which gets a short `PATH`. On Ubuntu, `~/.bashrc` returns early for non-interactive shells, so the line the install script adds there never runs.

The README's recommended Linux install, the install script, puts `tidepack` in `~/.cargo/bin`. A real test on a fresh Ubuntu 26.04 server showed the result: every new user's first `pair` failed, and the error blamed ssh. The fix offered until now, `--remote-bin /path/to/tidepack`, asks a newcomer to know why it failed.

## Options considered
| Option | For | Against |
|---|---|---|
| Keep `tidepack` on `PATH` only, document `--remote-bin` | No change to the command line | Fails for the default install; the user has to diagnose it |
| Tell users to edit their shell startup files | Fixes all tools at once | More typing, differs per shell, easy to get wrong |
| Run `ssh host -- bash -lc tidepack …` | Uses the login `PATH` | Assumes bash; login scripts that print text break the protocol |
| Look on `PATH`, then in the folders installers use, inside a fixed `sh -c` | Works for every install method we document, any login shell | A longer command line; a new pinned format |

## Decision
With no `remote_bin` set, the remote command is `sh -c '<find>' tidepack <args>`. `<find>` takes `tidepack` from `PATH`, then tries `~/.cargo/bin`, `~/.local/bin`, the two Homebrew prefixes and `/usr/local/bin`, and exits 127 when none exists. The exact text is in [the wire protocol](../formats/wire-protocol.md#starting-serve-over-ssh). An explicit `remote_bin` keeps the old form, `<remote_bin> <args>`.

`pair` reports exit 127 as "tidepack isn't installed on HOST", with the install command and `--remote-bin` as hints, instead of blaming ssh.

## Consequences
- A server set up with any documented install method works with `pair` and `ssh://` remotes, with no extra flags.
- The searched folders all belong to the remote user or the system, the same trust as that user's `PATH`.
- A forced command in `authorized_keys` still replaces the requested command, so locked-down storage boxes behave as before.
- An install method that uses another folder still needs `remote_bin`. Add the folder here if one becomes common.
