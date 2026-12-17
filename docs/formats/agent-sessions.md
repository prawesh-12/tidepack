# Agent sessions in a snapshot

A snapshot can carry a **sessions tree**: the coding agent's own session files for this workspace, captured the same way code files are (chunked, sealed, deduplicated), so a conversation can continue on another machine at another path. Tidepack copies session files and rewrites only the recorded working-folder fields on import; it never edits an agent's own databases.

## Sessions tree

```text
<sessions tree>            (Snapshot.sessions)
├── manifest.json
├── claude/…               files relative to the Claude Code project folder
└── codex/…                files relative to $CODEX_HOME/sessions/
```

`manifest.json` is stored like any other file (encrypted, deduplicated):

```json
{"v":1,"workspace_path":"/home/alice/ws","agents":[
  {"agent":"claude","version":"2.1.337","format":"known","sessions":[{"id":"3b5f…","files":["3b5f….jsonl","3b5f…/subagents/a.jsonl"]}],"extra":["memory/MEMORY.md"],"last_session_id":"3b5f…"},
  {"agent":"codex","version":"0.174.0","format":"known","sessions":[{"id":"019a…","files":["2026/11/13/rollout-2026-11-13T15-23-01-019a….jsonl"]}],"last_session_id":"019a…"}]}
```

`format` is `"known"` when the agent's format check passed on the captured bytes, else `"unknown"`. `last_session_id` is the session a hook named (`session_id` on the hook's stdin), or otherwise the session whose files were modified most recently.

Capture reads each session file stably (the agent may still be appending) and stores bytes up to and including the last newline; a half-written final line waits for the next snapshot. Unstable or vanished files are left out of that snapshot. `[agents]` in `.tidepack.toml` (`claude = true`, `codex = true` by default) chooses which adapters capture. If nothing changed (same workspace tree and same sessions tree), no snapshot is made.

## Claude Code adapter

| Item | Value |
|---|---|
| Home | `$CLAUDE_CONFIG_DIR` if set, else `~/.claude` |
| Project folder | `<home>/projects/<encoded path>/`, where the encoded path replaces every byte that is not ASCII alphanumeric with `-` (`/home/u/Each_day_work` becomes `-home-u-Each-day-work`) |
| Discover | that folder, plus any `projects/*/` folder whose transcripts record this workspace in a `cwd` field within their first 50 lines |
| Captured | the whole project folder: `<session-id>.jsonl`, `<session-id>/` folders, `memory/` |
| Known-format check | at least one line parses as an object with string `cwd` and `sessionId` |
| Rewrite on import | the top-level `cwd` string of each line that parses as an object, when it equals the old path or starts with `old + "/"`. No other byte changes |
| Import target | `<home>/projects/<encoded new path>/` |
| Resume | `claude --resume <session-id>` in the workspace folder |

## Codex adapter

| Item | Value |
|---|---|
| Home | `$CODEX_HOME` if set, else `~/.codex` |
| Session files | `<home>/sessions/YYYY/MM/DD/rollout-<timestamp>-<uuid>.jsonl`, modified within the last 90 days |
| Discover | files whose first line is `session_meta` with a `payload.cwd` equal to the workspace or inside it |
| Known-format check | the first line is `session_meta` with a string `payload.cwd` |
| Rewrite on import | `payload.cwd` in `session_meta` and `turn_context` lines, and each string in `session_meta.payload.runtime_workspace_roots` with the old prefix. Nothing else |
| Import target | the same relative path under `<home>/sessions/` |
| Resume | `codex resume <id>` in the workspace folder |
| Never written | Codex's own SQLite files (`state_*.sqlite`, thread history, logs) and `session_index.jsonl`. Copying the rollout file alone is enough for `codex resume` to find the session (verified on 0.174.0). |

Rewriting is textual: the JSON string literal for the recorded value is located and replaced with the encoded new value, so every other byte of the line survives exactly: key order, spacing, message text. A path mentioned in message prose is not rewritten; a path that merely shares a text prefix (`/home/alice/ws-other` for old path `/home/alice/ws`) is not under the old path and is left alone.

## Import rules

Existing files at the destination are never lost:

| Existing file at the target | Action |
|---|---|
| absent | write it |
| identical to the (rewritten) incoming file | skip |
| a strict prefix of the incoming file (the log grew elsewhere) | publish the incoming file and retain the original inode under a recovery name |
| a differing regular file | stop, report every such path, and write nothing. With `--force`, publish the incoming file and retain the displaced inode under a recovery name. |
| a directory, a symlink, or anything else that is not a readable regular file | stop, report every such path, and write nothing. `--force` cannot replace it. |

For each replacement, Tidepack reserves a unique sibling ending in `.tidepack-bak-<unix ms>` (adding a random suffix on collision), syncs the incoming file, and atomically exchanges the two names. The recovery name then designates the original file, including its permissions and any subsequent writes through already-open handles. Its name remains discoverable after interruption. A retry of an identical import skips the file. Session export excludes recovery files. The CLI reports recovery paths. A filesystem without atomic exchange refuses the replacement and leaves the original in place. New files are published without replacing an existing name.

Writes go to a temporary name beside the target and rename into place; files are never edited in place, and the snapshot's copies are never modified. All conflicts are checked before anything is written.

## Selecting a conversation

A selection is an agent (`claude` or `codex`) plus an exact session id (`[A-Za-z0-9_-]{1,128}`; no prefixes, labels, file names, timestamps, or adapter order). It chooses which conversation `--launch` continues — it never filters what travels or what the receiver can read: the whole sessions tree, every enabled agent's history and project memory included, is captured and enrolled readers can decrypt all of it. Selection is metadata on the move, not a narrower export.

- `handoff --agent A --session ID` passes the choice as the capture preference (it becomes that agent's `last_session_id` in the manifest) and re-validates it against the captured manifest before anything is scanned or pushed. A choice that is not in the captured manifest, belongs to a disabled adapter, or duplicates an id inside one agent is refused before publication.
- `resume --agent A --session ID` validates the pair against the incoming snapshot's manifest before ownership is claimed. Only that pair is offered for launch.
- With no choice, one launchable session (a known-format `last_session_id` on exactly one enabled adapter) may launch under `--launch`. Several launchable sessions across adapters make `--launch` ambiguous: resume refuses before claiming, naming the masked candidates, unless a choice is given. Several sessions inside one agent are not ambiguous; `last_session_id` remains that agent's preference.
- A selected session whose recorded format is `unknown` cannot launch. Unknown-format files are still restored untouched, and files-only recovery stays available. An untested but known-shaped version launches only under an explicit choice, with the existing untested-version warning.
- `--no-sessions` cannot combine with a selection or `--launch` (usage error). A snapshot with no sessions restores as files only; an explicit selection against it is refused.
- Capture stores complete lines only: a half-written final line is left out and can never become the confirmed latest turn. A session file modified within the last ten seconds is reported as settling, never as proof the last message is on disk. `ready` reports `session.settling` and `session.partial_tail` for what it observed, and while either holds (with a snapshot present) readiness is blocked (`session_settling`/`session_partial_tail`): equal refs alone do not prove the last turn is saved. `ready --list-sessions` (local only, 20 per page, `--cursor` continuation over a list sorted by `(agent, id)`) shows exact ids, last-write times, and usable/settling/unknown-format state — no titles, paths, prompts, or excerpts — for choosing locally.

Destination conflicts are classified before claiming (create, identical, strict-prefix growth, conflict, unsupported), using the same rewrite rules as the import itself and the captured files rather than the manifest, so a missing or malformed manifest cannot skip the check. All enabled adapters are checked before anything is written, and each publication rechecks its target. A known conflict in normal mode refuses before any claim or write; `--force` keeps the existing backup-and-publish behavior for a differing regular file. An unsupported destination refuses before any claim or write in both modes.

## Unknown formats and versions

Agent formats are internal to each agent and change between versions; fixtures in `crates/tidepack-agents/tests/fixtures/agents/` pin the recorded shapes (Claude Code 2.1.337 and 2.1.351, Codex 0.174.0).

- Agent not installed on the importing machine: files are imported anyway (the user may install it later), with a warning.
- Version not in the fixtures but the known-format check passes: paths are rewritten, with an "untested version" warning.
- Known-format check fails: files are copied untouched, with a warning, and no resume command is offered for that agent.

Transcripts often contain secrets an agent printed from other files; the [secret scan](secret-scan.md) covers session files before every push.
