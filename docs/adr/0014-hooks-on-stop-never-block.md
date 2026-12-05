# 0014. Automatic snapshots on the agent's Stop hook, never blocking it

- **Status:** Accepted
- **Date:** 2026-11-30

## Context
Users want to undo exactly one agent turn, including changes made through the shell that the agent's own rewind misses. A snapshot taken while the agent is mid-change would be half old, half new. Claude Code and Codex both run hooks at defined moments ([Claude Code hooks](https://code.claude.com/docs/en/hooks), [Codex hooks](https://developers.openai.com/codex/hooks)).

## Options considered
| Option | For | Against |
|---|---|---|
| `PostToolUse` | Very fine-grained | Fires many times per turn, in the middle of related edits |
| `SessionEnd` | Once per session | Too coarse; Claude Code gives it a very short time budget |
| Async hook | Never slows the agent | The next turn may start editing while the snapshot reads, so it's no longer per-turn |
| **`Stop`, synchronous, always exits 0** | Fires when the agent has finished acting, so the folder is consistent | Adds snapshot time to the end of each turn |

## Decision
- `tidepack hooks install claude|codex` adds a `Stop` handler running `tidepack snap --hook <agent> --quiet`. It merges into existing settings JSON, keeping the user's key order, and refuses to touch a file that isn't valid JSON.
- The hook **always exits 0 and prints nothing on stdout**. In Claude Code, exit code 2 from a Stop hook would stop the agent from finishing, so it's never used. If the store is busy for more than 10 seconds, that turn's snapshot is skipped and logged.
- Each snapshot records how it was taken. Hook snapshots skip the consistency check because the agent has stopped. Manual `tidepack snap` uses a double-scan consistency check instead, because the agent may be writing.

## Consequences
- `tidepack restore @-1` undoes one turn.
- A broken store or a slow disk can cost a snapshot, never an agent turn.
- Codex users must trust the hook with `/hooks` before it runs; the install command says so.
