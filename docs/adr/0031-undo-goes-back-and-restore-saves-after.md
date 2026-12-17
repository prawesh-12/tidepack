# 0031. `undo` goes back one saved state, and `restore` saves the folder after it changes

- **Status:** Accepted
- **Date:** 2026-12-17

## Context
People reach for Tidepack after an agent turn goes wrong. [Claude Code's `/rewind`](https://code.claude.com/docs/en/checkpointing#limitations) leaves files that only shell commands changed as they are, so users want one command that puts the whole folder back. `tidepack restore @-1` works, but people have to learn selectors first, and `@-1` means something different after the first restore.

A first `undo` that only restored the newest snapshot's parent had a deeper flaw. `restore` saved the folder before it changed and never after, so the newest snapshot stopped matching the folder. The next hook snapshot then took the pre-restore state as its parent, and a second `undo` returned to the state the first one left.

## Options considered
| Option | For | Against |
|---|---|---|
| Teach `restore @-1` only | Nothing new | Selectors are the first thing people get wrong, and `@-1` moves after a restore |
| `undo` walks back through the log and compares the folder with each snapshot | No new state | One full folder comparison per snapshot, and still wrong while the head is a pre-restore save |
| **`restore` saves the folder after it changes, and `undo` keeps a small local note of where it went** | The head always matches the folder. Repeated undos keep going back. One folder comparison per undo | One more snapshot per restore, and a new local record kind |
| Move the ref back to the restored snapshot | No extra snapshot | The undone work drops out of `log`, and the next push is no longer a fast-forward of what the remote holds |

## Decision
- A plain `restore` saves the folder after the change as `restored <short id>`, so the newest snapshot matches the folder and the next snapshot builds on it. A failed save after the restore is a warning, never a failed restore.
- `tidepack undo [--dry-run]` restores one saved state back: the newest snapshot when the folder has unsaved changes, otherwise the nearest earlier snapshot whose files differ. Hooks save a snapshot after turns that change no files, so taking the plain log parent would often restore identical files.
- `undo` records the snapshot it went to and the head its restore left in a best-effort [undo record](../formats/local-state.md#undo-records). A snapshot with different files makes the record stale.
- The plugins' undo skills preview with `tidepack undo --dry-run`, ask, then run `tidepack undo`.

## Consequences
- Each restore adds up to two snapshots. Both hold only trees already in the store, so they cost little space.
- A lost or damaged undo record loses no work: the next undo returns to the state the last undo saved, and `restore <saved>` still goes anywhere.
- `undo` does not rewind the agent's conversation. The guides say so.
