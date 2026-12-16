# 0027. A failed `--json` command prints one error object

- **Status:** Accepted
- **Date:** 2026-12-16

## Context

The CLI page promised exactly one JSON object on stdout for every command, but a command that failed printed nothing there. The exit code gave one of six classes and the rest was English on stderr. People read that well. Coding agents and scripts had to match prose to tell "the devbox is unreachable" from "this machine's key is not enrolled", and prose is not a contract: rewording a message could break them.

Exit codes are pinned and too coarse to carry the difference. Adding more of them would change the meaning of existing ones for scripts that already branch on them.

## Options considered

| Option | For | Against |
|---|---|---|
| Keep empty stdout, document it | No change | Callers keep parsing prose |
| More exit codes | Simple to read | Breaks scripts that branch on the pinned six; still no hint text |
| JSON on stderr | Stdout stays empty on failure | Stderr also carries warnings and logs, so it is not parseable |
| One error object on stdout with `--json` | Makes the existing promise true; stable codes; stderr unchanged | A caller that took non-empty stdout for success must check the exit code |

## Decision

With `--json`, a failed command prints `{"schema_version":1,"error":{"kind","reason","exit_code","message","hint"}}` on stdout. `kind` names the exit code. `reason` is a stable code for the specific cause, or `null` when there is none. `message` and `hint` are the same text as on stderr, and are for people: they may be reworded at any time.

It stays one object per command. A command that already printed its result before failing (`verify` with problems, a push blocked by the secret scan, a `gc` with failed remotes) prints nothing more. The hook (`snap --hook`) still prints nothing at all. Exit codes and stderr are unchanged.

## Consequences

- An agent can decide its next move from `kind` and `reason`, without reading prose.
- `reason` values are a contract: they are only ever added. A cause without one reads `null`, and callers must accept values they don't know.
- The object holds the text stderr already showed, so it discloses nothing new. Secrets stay out of it because they stay out of errors.
- What would make us revisit this: callers needing structured detail per cause (an owner, a lease time) that a code can't carry.
