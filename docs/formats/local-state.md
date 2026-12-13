# Local workflow state

Small private records that live only on this machine: pairing bindings now, and reviewed-transfer and hook-observation records as those ship. They are plain JSON, never sealed and never sent anywhere ([ADR 0023](../adr/0023-local-workflow-state-is-plain-json.md)): this machine is trusted, these files hold only data already stored unencrypted here, and they sit outside every workspace so no snapshot or push can carry them. A record is this machine's memory of what happened — historical evidence, never authority over a remote.

## Common envelope

Every file is one JSON object with these fields, and no others:

| Field | Meaning |
|---|---|
| `v` | Format version. Currently `1`. |
| `kind` | Record type: `pairing` today. |
| `repo_id` | The repository the record belongs to (32 lower-case hex). |
| `machine_id` | The machine that wrote it, from `machine.toml`. |

The reader rejects an unknown `v`, a wrong `kind`, or a `repo_id` or `machine_id` that differs from the file's path or this machine, with an `error:` and `hint:` naming the file (exit 1). It never acts on a partly parsed file, and a symlink in place of the file is refused without touching its target.

Directories are mode `0700` and files `0600`, with no symlink following. Writes go to a temp file in the same directory, are drained, synced (for durable records), renamed over the target, and the parent directory is synced. A record holds compact metadata only: no transcript text, prompts, private keys, passphrases, diagnostics, or — for pairing — anything beyond the public recipient described below.

## Pairing records

Path: `$TIDEPACK_STATE_DIR/pairings/<repo_id>/<name>.json`, where `<name>` is a configured remote name.

| Field | Meaning |
|---|---|
| `name` | The remote name this binding is for. |
| `url` | The canonical remote URL (`ssh://[user@]host[:port]`, no custom root). |
| `recipient` | The full canonical public recipient that was enrolled. Public, but never printed by `pair` output. |
| `key_id` | The KEY file created for this recipient, or `""` while an attempt has not reached enrollment. |
| `stage` | `intent` (recorded before enrolling, for crash recovery), `key_added` (reader enrolled, remote entry pending), or `complete`. |
| `verified_at_ms` | When this binding was last written after a successful lookup. |
| `keys_before` | Sorted KEY ids present when an `intent` record was written. On a retry from `intent`, a single new KEY id since then is adopted as this binding's wrap; none means enroll; several means stop and ask for review rather than guess. |

A pairing record answers "what did this machine agree to, and for which endpoint and key?" It does not revoke anything: deleting the file does not remove the reader from the store, and removing a reader with `key remove` does not take back access to packs already sent. On a later `pair` for the same name, a changed URL or a changed recipient is a conflict (exit 3) that leaves the record untouched; the user reconfirms for the new scope explicitly.

## Operation records

Path: `$TIDEPACK_STATE_DIR/operations/<repo_id>/<op_id>.json`, where `<op_id>` is 32 lower-case hex from 16 random bytes. An operation id locates this record; it is not authorization and not a remote receipt. A sibling `.lock` file in the same directory serialises apply and recovery for one repository, always taken before the store lock and never held across a prompt or network wait.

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
| `expected` | `{"kind":"absent"}` or `{"kind":"at","version":N,"fence":N,"snapshot":"…","owner":null\|"<machine id>"}` — the reviewed remote ref state. Receive records carry the tuple read at preflight. |
| `achieved` | `{"version":N,"fence":N}` after an authenticated CAS succeeded, else `null`. |
| `saved_ref` | The side ref a dirty checkout was saved under, when one was. |
| `reason` | A closed code or `null`: `inputs_changed`, `expired`, `declined`, `remote_moved`, `scan_blocked`, `reply_lost`, `conflict`. |

Allowed transitions: `Prepared → Sending` (after confirmation and revalidation, fsynced before any remote write), `Prepared → Expired | Aborted` (expiry, revalidation failure, decline), `Sending → Released` (authenticated CAS success), `Sending → OutcomeUnknown` (transport failure after the CAS may have been sent), `Sending → Aborted` (refused before the CAS), `OutcomeUnknown → Released | Aborted` (only via `operation show --refresh` reconciling against the authority), `Claiming → Claimed | Aborted`, `Claimed → Restored → Imported`. Any other transition is a bug and is refused.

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
