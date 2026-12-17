# Local workflow state

Small private records that live only on this machine: pairing bindings, reviewed-transfer records, hook-observation records and undo positions. They are plain JSON, never sealed and never sent anywhere ([ADR 0023](../adr/0023-local-workflow-state-is-plain-json.md)): this machine is trusted, these files hold only data already stored unencrypted here, and they sit outside every workspace so no snapshot or push can carry them. A record is this machine's memory of what happened — historical evidence, never authority over a remote.

## Common envelope

Every file is one JSON object with these fields, and no others:

| Field | Meaning |
|---|---|
| `v` | Format version. Currently `1`; operation (send) records may be `2` when they carry `policy_digest`, or `3` when they also carry `pairing_fingerprint`. Receive records are `2`. |
| `kind` | Record type: `pairing`, `operation`, `hook_health`, or `undo`. |
| `repo_id` | The repository the record belongs to (32 lower-case hex). |
| `machine_id` | The machine that wrote it, from `machine.toml`. |

The reader rejects an unknown `v`, a wrong `kind`, or a `repo_id` or `machine_id` that differs from the file's path or this machine, with an `error:` and `hint:` naming the file (exit 1). It never acts on a partly parsed file, and a symlink in place of the file is refused without touching its target.

Directories are mode `0700` and files `0600`, traversed descriptor-relatively with no symlink following at any component below the state root; pre-existing loose modes inside the root are tightened on open, ancestors above it are never touched. Pairing and operation records are durable: temp file in the same directory, drained, file-synced, renamed over the target, directory synced (each newly created directory is synced into its parent as it appears). Hook-health and undo records are the exceptions: temp file plus rename without fsync, explicitly best-effort — a crash may lose the last observation, never more. A record holds compact metadata only: no transcript text, prompts, private keys, passphrases, diagnostics, or — for pairing — anything beyond the public recipient described below.

## Pairing records

Path: `$TIDEPACK_STATE_DIR/pairings/<repo_id>/<name>.json`, where `<name>` is a configured remote name.

| Field | Meaning |
|---|---|
| `name` | The remote name this binding is for. |
| `url` | The canonical remote URL (`ssh://[user@]host[:port]`, no custom root). |
| `recipient` | The full canonical public recipient that was enrolled. Public, but never printed by `pair` output. |
| `key_id` | The KEY file created for this recipient, or `""` while an attempt has not reached enrollment. |
| `stage` | `intent` (exact prepared wrap bound in `pending_*`, recorded before publication, for crash recovery), `key_added` (reader enrolled, remote entry pending), or `complete`. |
| `verified_at_ms` | When this binding was last written after a successful lookup. |
| `keys_before` | Sorted KEY ids present when an `intent` record was written. Retained for diagnostics; retries never adopt by inventory difference. |
| `remote_bin` | The explicit `--remote-bin` chosen at enrollment (omitted for the default `tidepack`). Reviewed transfers verify the live recipient through this executable and refuse if the configured transfer route runs a different one. |
| `pending_name`, `pending_digest` | The prepared wrap bound at intent: final `<id>.age` name and full BLAKE3 hex of its staged bytes (omitted on records written before enrollment bound the exact wrap). On retry the staged bytes (or the published final file) must digest-match; anything else refuses for manual review and enrolls nothing. |

A pairing record answers "what did this machine agree to, and for which endpoint and key?" It does not revoke anything: deleting the file does not remove the reader from the store, and removing a reader with `key remove` does not take back access to packs already sent. On a later `pair` for the same name, a changed URL or a changed recipient is a conflict (exit 3) that leaves the record untouched; the user reconfirms for the new scope explicitly. The recipient lookup connection requires strict host-key checking (`StrictHostKeyChecking=yes`) — enrollment grants historical decryption access; storage SSH keeps its existing configuration. A `remote_bin` left in this workspace's config is never used for the lookup (only the `--remote-bin` flag is), but future transfers to that remote will run it, and `pair` warns when it is present.

## Operation records

Path: `$TIDEPACK_STATE_DIR/operations/<repo_id>/<op_id>.json`, where `<op_id>` is 32 lower-case hex from 16 random bytes. An operation id locates this record; it is not authorization and not a remote receipt. A sibling `.lock` file in the same directory serialises apply and recovery for one repository, always taken before the store lock and never held across a prompt or network wait. A second sibling, `.resume.lock`, is held by `resume` from before it looks for an unfinished receive until it ends, so two resumes of one repository never work on the same folder; the later one stops at once with exit 6. The operating system releases it when the process ends, however it ends.

| Field | Meaning |
|---|---|
| `id` | The operation id (matches the file name). |
| `direction` | `"Send"` (a prepared handoff) or `"Receive"` (a resume on this machine). |
| `created_at_ms`, `expires_at_ms` | Send records expire 15 minutes after creation; receive records carry their creation time in both fields and do not expire. Expiry stops a send from starting, never from being inspected. |
| `stage` | One of `Prepared`, `Sending`, `OutcomeUnknown`, `Released`, `Claiming`, `Claimed`, `Restored`, `Imported`, `Aborted`, `Expired`. |
| `ref_name` | The ref this operation concerns. |
| `snapshot` | The exact snapshot reviewed (send) or expected (receive), 64 lower-case hex. |
| `checkout` | `{"path", "path_b64"}` for the workspace folder involved; decoded from `path_b64` only. |
| `session` | `{"agent", "id"}` for an explicit selection, or `null`. |
| `remote_name`, `remote_url` | The route used, by configured name and canonical URL. |
| `key_ids` | Sorted reader KEY ids at prepare time (send only; empty on receive). |
| `policy_digest` | Version 2 send records only: hex digest of the reviewed scan allow rules (in order), enabled agent adapters and remote binary. Version 1 send records lack it and need a fresh prepare; receive records omit the field. |
| `pairing_fingerprint` | Version 3 send records only: hex digest of the pairing state reviewed at prepare — whether the destination was paired, and if so its key id, recipient, canonical endpoint and enrollment `remote_bin`. Apply recomputes it (locally and through the read-only live recipient lookup); a pairing record that vanished or changed since prepare refuses as `inputs_changed` instead of silently becoming unpaired. Version 2 send records lack it and need a fresh prepare; receive records omit the field. |
| `baseline` | Version 2 receive records only: `{"snapshot","root_id","row"}` binding what the destination folder matched when saved (snapshot id or `null` for a new/empty target, folder device/inode, checkout row). A retry verifies late edits against it; version 1 receive records lack it and cannot be continued automatically. |
| `expected` | `{"kind":"absent"}` or `{"kind":"at","version":N,"fence":N,"snapshot":"…","owner":null\|"<machine id>"}` — the reviewed remote ref state. Receive records carry the tuple read at preflight. |
| `achieved` | `{"version":N,"fence":N}` after an authenticated CAS succeeded, else `null`. |
| `saved_ref` | The side ref a dirty checkout was saved under, when one was. |
| `reason` | A closed code or `null`: `inputs_changed`, `expired`, `declined`, `remote_moved`, `scan_blocked`, `reply_lost`, `conflict`, `sessions_skipped` (an `Imported` receive made with `--no-sessions`). |

Allowed transitions: `Prepared → Sending` (after confirmation and revalidation, fsynced before any remote write), `Prepared → Expired | Aborted` (expiry, revalidation failure, decline), `Sending → Released` (authenticated CAS success), `Sending → OutcomeUnknown` (transport failure after the CAS may have been sent), `Sending → Aborted` (refused before the CAS, in the same process), `OutcomeUnknown → Released` (only via `operation show --refresh` reconciling against the authority; an unchanged or absent observation never closes a record as aborted, because one read cannot rule out a delayed submission), `Claiming → Claimed`, `Claimed → Restored`, `Restored → Imported`, and `Claiming | Claimed | Restored → Aborted` (below). Any other transition is a bug and is refused.

A receive record is closed as `Aborted` as soon as it can no longer be continued, so it never blocks a later resume of the same folder:

| `reason` | When |
|---|---|
| `conflict` | The claim was definitely refused: another machine owns the ref under a live lease, or the authority rejected the write. |
| `remote_moved` | The authority no longer shows the recorded expectation or its claimed successor, so someone (this machine included) has moved the ref since. |
| `inputs_changed` | The destination was edited after its baseline was bound. The edits are left in place. |

The resume that finds this refuses once (exit 3) and claims nothing; the next one starts over, and saves a registered checkout's edits on a side ref before anything else. A claim whose reply was lost, an unreachable authority and a new or empty target that gained files all keep the record open, because the same record can still be finished.

Terminal records (`Released`, `Imported`, `Aborted`, `Expired`) are retained for 30 days and pruned locally on a later operation write for the same repository. No record authorizes deleting a snapshot, key, or remote object, and no record is a GC root: the local ref retains the snapshot.

## Hook health records

Path: `$TIDEPACK_STATE_DIR/hook-health/<repo_id>/<agent>.json` (`<agent>` is `claude` or `codex`), envelope `kind = "hook_health"`. One bounded file per repository and agent holds up to 16 entries, one per checkout (keyed by the checkout's `path_b64`), each `{"path_b64", "at_ms", "elapsed_ms", "outcome", "reason", "snapshot"}`:

| Field | Meaning |
|---|---|
| `path_b64` | The checkout folder, base64 of its raw bytes. |
| `at_ms` | When the hook ran (this machine's clock). |
| `elapsed_ms` | Wall time the hook attempt took. |
| `outcome` | `snapshot`, `no_changes`, `ref_moved`, or `skipped`. |
| `reason` | For `skipped`: `busy` or `error`; otherwise `null`. |
| `snapshot` | The snapshot created, 64 lower-case hex, or `null`. |

The newest entry for a checkout replaces its previous one; the oldest entries are dropped past 16. Writes are temp file plus rename without fsync: two hooks racing may lose one observation, which is acceptable — failure to record degrades to unknown and never changes the hook's exit status or silence. No raw stdin, cwd text, prompts, or response text is stored. An absent or unreadable record is unknown evidence, never proof a hook did or did not run.

## Undo records

Path: `$TIDEPACK_STATE_DIR/undo/<repo_id>/undo.json`, envelope `kind = "undo"`. One bounded file per repository holds up to 16 entries, one per checkout, each `{"path_b64", "at", "head"}`:

| Field | Meaning |
|---|---|
| `path_b64` | The checkout folder, base64 of its raw bytes. |
| `at` | The snapshot the last `undo` restored this checkout to, 64 lower-case hex. |
| `head` | The newest snapshot that restore left (its `restored` snapshot), 64 lower-case hex. |

`undo` uses an entry only while `head` is the newest snapshot, or every snapshot after it has the same files. A snapshot with different files makes the entry stale. The newest entry for a checkout replaces its previous one, and the oldest entries are dropped past 16. Unlike the other records, a missing, unreadable or mismatched undo record is never an error: `undo` treats it as absent and replaces it on its next write. It only decides how far back the next undo goes (see [restore](restore.md#undo)), and every restore saves the folder first, so losing it loses no work.

## Config edit locks

Path: `$TIDEPACK_STATE_DIR/config-locks/<hash>.lock`, where `<hash>` is the 64-character BLAKE3 hex of the workspace config file's canonical path bytes. It is not an object id. Commands that edit `.tidepack.toml` (`remote add`, `remote remove`, `pair`, `rekey`) hold this empty file's lock for the read, change and atomic replace, so two edits never lose each other's change. It lives here rather than beside the config so the workspace never holds a stray lock file to snapshot or commit. The folder is created with mode `0700`. The files are never removed, because removing a lock file while another process waits on it would let two edits run at once.
