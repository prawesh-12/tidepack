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
