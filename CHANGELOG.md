# Changelog

All notable changes to Tidepack are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Before 1.0, a minor bump may change on-disk formats, but only with a
migration: old stores always open. The sync protocol version is
independent of the tool version; two builds with the same protocol
version interoperate.

## [Unreleased]

## [0.3.3] - 2026-12-18

### Fixed

- `resume` with no `--from`, in a workspace with more than one remote
  (such as a backup remote next to the devbox), took the first remote
  that held the work and could refuse with "local ref 'main' is not at
  the selected snapshot". It now picks the remote the latest handoff
  went through.
- `ready` no longer says "nothing to do" when the remote matches but
  another machine owns the work; it says how to get it back.
- `gc`, `rekey` and `doctor` say "1 pack" and "2 packs", not "pack(s)".
- `remote add`, `remote remove` and `pair` save their edit to
  `.tidepack.toml` as a snapshot when it is the only change, so `push`
  sends it and `ready` no longer shows "1 local change" right after a
  push.
- `ready` and `handoff --prepare` mark clock times as UTC, and `ready`
  names the machine that owns the work instead of "another machine".

## [0.3.2] - 2026-12-17

### Fixed

- `tidepack undo` no longer goes back to a snapshot whose files match the
  folder and differ only in modification times. Such an undo wrote no
  files.
- `restore --dry-run` and `undo --dry-run` list the files whose contents
  would go back (`M`, or `A` when re-created), not only deletions. The
  JSON gains `writes`.
- Adding or removing a remote no longer leaves `.tidepack.toml.lock` in
  the workspace. The lock now lives under `$TIDEPACK_STATE_DIR`.
- `handoff` to a folder or bucket says "on the other machine run:"
  instead of naming the storage as if it were a machine.
- Counts read "1 change" and "1 file", not "1 changes" and "1 files".
- `tidepack update` on a copy from the install script prints the command
  that updates it.
- `pair` and handoff over SSH find `tidepack` on the other machine when
  it was installed by the install script or Cargo. Commands run over ssh
  don't see `~/.cargo/bin` on `PATH`, so they used to fail. When it
  really is missing, `pair` now says so instead of "ssh failed".
- `s3://` remotes work with AWS set up the usual way. With no keys in the
  environment, Tidepack takes them from the AWS CLI (`aws configure`,
  `aws login`, `aws sso login`), and it finds the bucket's region
  itself. Before, both cases failed with "the bucket request failed
  (internal)".
- Bucket errors say what went wrong (no credentials, access refused, no
  such bucket) and how to check, under the new reason `bucket_access`.
- Pushing a second workspace to a bucket folder that holds another one
  explains that each workspace needs its own folder. The docs now show
  `s3://my-bucket/<project>`.
- `resume` on a machine where the recorded folder can't be created, such
  as one under another user's home, restores into a folder of the same
  name in the current folder, as `git clone` does. Before, it failed with
  a bare "Permission denied".
- `log` shows `snap` instead of `double_scan`, and handoff snapshots are
  labelled "handoff to NAME".
- `resume`, `handoff --here` and `ready` print plainer lines. `ready`
  says when the remote has a snapshot this machine hasn't fetched.
- `ready` says when another machine owns the work, and how to get it
  back, instead of suggesting a handoff that would be refused.
- `diff` prints "no differences" instead of nothing.
- Claude Code 2.1.351 is a tested version, so `resume` no longer warns
  about it.

## [0.3.1] - 2026-12-17

### Added

- `tidepack update`: upgrade through the tool that installed Tidepack
  (`brew upgrade` or `cargo install`). It never downloads a binary
  itself, and a copy installed another way exits 1 with reason
  `not_updatable` (ADR 0030).
- Install the Claude Code and Codex plugins without cloning this
  repository: `claude plugin install tidepack --marketplace prawesh-12/tidepack`,
  or `codex plugin marketplace add prawesh-12/tidepack` then
  `codex plugin add tidepack@tidepack`.
- Plugin skills `setup` (`/tidepack:setup`, `$tidepack-setup`) and `undo`
  (`/tidepack:undo`, `$tidepack-undo`). Both run only when typed.
- `tidepack undo [--dry-run]`: go back one saved state, the last agent
  turn or unsaved changes. Running it again goes further back (ADR 0031).
- `tidepack` and `tidepack --help` group commands by task and show
  examples and a link to the user guide.
- `docs/user-guide.md`: every command on one page, starting with agents.
  `docs/agent-setup.md`: setup instructions for agents without a plugin.

### Changed

- `tidepack init` adds the snapshot hook for Claude Code and Codex when
  they have run on this machine, then takes the first snapshot, so the
  agent's first turn can be undone. `--no-hooks` skips the hook. `--json`
  gains `snapshot` and `hooks` (ADR 0030).
- Running `tidepack init` again in a workspace adds missing hooks and the
  first snapshot if there is none, instead of failing. `--name` and
  `--recipient` still need a new workspace. `--json` gains `created` and
  `first_snapshot_taken`.
  When `.tidepack.toml` names a store that isn't on this machine, as
  after a clone, `init` says how to fetch it or start fresh (reason
  `no_store`).
- `tidepack restore` also saves the folder after it changes it, as
  `restored <id>`, so the newest snapshot matches the folder and the next
  turn builds on it. `--json` gains `head` (ADR 0031).
- `tidepack diff` with no snapshot compares the newest one with the folder.
- `remote list` with no remotes, and `push` or `handoff` without one, say
  how to add one with `tidepack pair`.

### Fixed

- `tidepack doctor` reported the agent hook as "not installed" even when
  it was. It now names the agents whose hook is installed, and warns with
  a hint when a workspace has none.

## [0.3.0] - 2026-12-17

### Added

- `tidepack handoff --here`: release the workspace in this machine's own
  store, so a laptop the devbox cannot reach fetches the work back with a
  plain `resume`. Until now the only way home from an `ssh://` machine
  was `--force` (ADR 0028).
- A failed `--json` command prints one error object with a stable `kind`
  and `reason`, instead of nothing (ADR 0027). Exit codes and stderr are
  unchanged. Scripts that took any stdout for success should check the
  exit code.
- `ready` reports `next_action: "resume"` with `resume_argv` when another
  machine handed work off and nobody has picked it up.
- `tidepack ready`: what is saved, what has reached a named remote,
  and what is still only on this machine (read-only inspection).
- `tidepack pair`: enroll a trusted SSH machine as a reader without
  copying its key by hand, with the recipient verified over the SSH
  connection and enrollment resumable after interruption.
- Reviewed handoffs: `handoff --prepare` snapshots and binds the
  exact inputs (destination, readers, scan policy, remote state),
  `handoff --apply` revalidates them after consent and releases
  ownership in the same compare-and-swap, and `operation show`
  inspects or reconciles the local record. Interrupted sends and
  resumes reconcile by reading the authority, never by repeating
  the ownership change.
- `--agent`/`--session` conversation selection on handoff and
  resume, `ready --list-sessions`, and `resume --expect-snapshot`
  for reviewed pickup arguments.
- Claude Code and Codex plugin packages (status and explicit-only
  handoff skills); hook health evidence in `hooks status`.
- Resume preserves a dirty destination checkout: late edits are
  detected against the bound baseline and displaced bytes are kept
  under scanner-excluded `*.tidepack-kept-*` names, never silently
  overwritten.

### Changed

- Handoff, fork and resume refuse checkouts whose `.git` metadata
  lives outside the workspace (linked worktrees) instead of
  capturing a tree that cannot be restored elsewhere.
- Pickup arguments name the full repository id and the exact
  `--from` URL; the lone-repository name fallback is gone.
- `resume --launch` refuses before claiming when no eligible
  conversation exists or several agents would make it ambiguous.
- Private local state (operation and pairing records) is validated
  before use and written descriptor-relative with private modes;
  a damaged receive record refuses resume instead of claiming
  again.

### Fixed

- Large pushes over a slow SSH connection finish. A request used to fail
  two minutes after it was queued, even while data was still moving; it now
  fails only after two minutes in which nothing moved.
- Large pushes and pulls over a slow line finish on S3. Each pack had
  30 seconds to transfer, the client library's default; it now has
  15 minutes, and `AWS_TIMEOUT` sets another limit.
- Using an SSH machine and a second remote for the same project no longer
  makes the machine look tampered with. Syncing with the second remote
  could lower the ownership counter in the machine's own store (ADR 0029).
- `resume --to` and `fork --to` use the folder's real path. A trailing
  slash, `.` or `..` used to be recorded as typed, so the agent could
  not find the restored conversation and a later resume did not
  recognise the checkout.

### Security

- Pairing prepares before it publishes: the exact prepared key wrap is
  bound into the durable intent before publication, so a retry
  completes that wrap or refuses for review — it never adopts a
  key by inventory difference (ADR 0026).
- Reviewed transfers verify the pairing binding against the actual
  destination, freeze the reviewed reader set, and revalidate the
  endpoint and every captured file after consent; a vanished
  repository with prior authenticated observations is rollback
  (exit 4), never a silent fresh start.
- `ready` reports an incomplete session tail as a blocker: equal
  refs alone no longer read as fully saved when the last turn is
  not proven on disk.

### Known limitations

- Selecting a conversation chooses the launch only; every enrolled
  reader can still decrypt the whole snapshot history. Removing a
  reader does not revoke access already granted.
- Linked worktrees are refused, not converted.
- A live Claude Code chat was moved to a Linux server and back over SSH.
  A live Codex chat, and a Mac as either machine, have not been tried
  ([testing](docs/testing.md)).


## [0.2.0] - 2026-12-08

### Added

- First public build of Tidepack: encrypted local snapshots of a
  workspace (files, chosen ignored folders and `.git`), restore with
  diffs, and copy-on-write forks for parallel agents.
- Push and pull over `ssh://`, `file://` and `s3://` remotes with
  owner fencing and side refs, so two machines can share one
  workspace without silently overwriting each other.
- A push-time secret scan that blocks credential-shaped content from
  leaving the machine (exit 5, redacted findings).
- Agent session capture for Claude Code and Codex, handoff/resume
  between machines with sessions placed and working-folder fields
  rewritten, and per-turn automatic snapshots from agent hooks
  (`tidepack hooks install`, `snap --hook`; always exits 0, prints
  nothing on stdout).
- `tidepack gc` with retention pruning, grace-period sweeps, local
  repacking and client-driven remote garbage collection; `tidepack
  rekey` rewrites retained history under a new master key.
- `tidepack shell-init` prints the `tp` alias snippet only when `tp`
  is still free.
- Benchmarks: workload timings against rsync/restic, storage-engine
  comparison, security-cost measurements and a dedupe-threshold study
  under `bench/results/`.

### Security

- Encryption is always on; object ids and chunk boundaries are keyed;
  remotes are untrusted storage and `serve` never holds a key.
- Every object is authenticated and checked against its id on read.
