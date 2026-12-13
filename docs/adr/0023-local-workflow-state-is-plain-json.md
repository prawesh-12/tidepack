# 0023. Local workflow state is plain private JSON

- **Status:** Accepted
- **Date:** 2026-12-14

## Context

Guided workflows need small records that live only on this machine: which public recipient a remote name was paired with, and later which reviewed transfer a local operation id refers to, and what a hook last observed. The obvious existing mechanism is the sealed-record machinery used for ref state and repository config ([encryption](../formats/encryption.md)), which would mean new record types in a pinned format and a cryptographic review of a new use.

The security model already settles the threat question: this machine and its files are trusted, and encryption exists to protect what leaves the machine ([security](../security.md)). These records never leave the machine, live outside every workspace so no snapshot or push can carry them, and hold only data already stored unencrypted here: remote URLs in `.tidepack.toml`, the machine id in `machine.toml`, session prefixes in `hook.log`, and agent transcripts themselves.

## Options considered

| Option | For | Against |
|---|---|---|
| Sealed records (new record types) | Consistent with ref-state handling; encrypted at rest | Changes the pinned encryption format for no new protection; needs crypto review; readers would need the repository key to read local bookkeeping |
| Plain private JSON under the state directory | Small, inspectable, no format change; modes 0700/0600 and atomic rename give the needed integrity against accidents | Anyone with access to this machine's files can read them — but they can already read everything else |

## Decision

Local workflow state is plain, private, versioned JSON files under `$TIDEPACK_STATE_DIR`, owned by one helper module in the CLI crate (`state.rs`). Every file carries the common envelope (`v`, `kind`, `repo_id`, `machine_id`) defined in [local state](../formats/local-state.md); the reader rejects an unknown version, a wrong kind, or a repository or machine that differs from the path and this machine, naming the file. Writes are temp file in the same directory, drain, sync, rename, and parent sync, at modes 0700 (directories) and 0600 (files), with no symlink following.

No new sealed record types, no change to the encryption format, and no store-crate API.

## Consequences

- What gets easier: new local bookkeeping needs no format or crypto change, and a user can read or delete a stale record with ordinary tools.
- What gets harder: nothing protects these files beyond filesystem permissions, so they must stay small, public-or-local data only — never key material, passphrases, prompts, or transcript text.
- What would make us revisit this: a record that ever needs to leave the machine, or a threat model where the local account is untrusted.
