# 0013. Agent sessions: copy files, rewrite only working-folder fields

- **Status:** Accepted
- **Date:** 2026-11-30

## Context
To continue a conversation on another machine, the agent's session must move with the workspace. Claude Code and Codex keep sessions as JSON Lines files, keyed by the workspace's absolute path, which may differ on the new machine. These formats are internal to each agent and change between versions.

## Options considered
| Option | For | Against |
|---|---|---|
| Don't carry sessions | Nothing to break | Loses the main reason to hand off mid-task |
| Rewrite every path found anywhere in the session | Paths in messages point to the new place | Rewriting free text can corrupt it |
| Write into the agent's own databases (for example Codex's SQLite state) | Sessions appear in every list | Writing another program's database risks corrupting it, and its schema changes without notice |
| **Copy session files; rewrite only the recorded working-folder fields** | Small, exact, testable change | A session listing that depends on a database may not show an imported session |

## Decision
- One adapter per agent behind a trait: discover, export, import, and the command to resume.
- **Claude Code:** sessions under `<config dir>/projects/<encoded path>/`, where every character that isn't a letter or digit becomes `-`; `CLAUDE_CONFIG_DIR` is respected. On import, only `cwd` fields that equal or start with the old path are rewritten.
- **Codex:** rollout files under `$CODEX_HOME/sessions/`. On import, only `payload.cwd` in `session_meta` and `turn_context` lines and the workspace-root entries are rewritten ([Codex rollout recorder](https://github.com/openai/codex/blob/main/codex-rs/rollout/src/recorder.rs)).
- Tidepack never writes an agent's database. Files are written via a temp file and a rename, never edited in place, and existing user sessions are never overwritten without `--force` (which backs them up).
- A session whose format doesn't pass the known-format check is copied untouched, with a warning.

## Consequences
- Each supported agent version gets fixture tests. A new agent version may need a new fixture before paths are rewritten.
- If an agent can't find an imported session without a database entry, `resume` says so and tells the user how to continue, rather than editing the database.
