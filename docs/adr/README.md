# Architecture decision records

An ADR (architecture decision record) is a short page that records one design decision: the problem, the options, what was chosen, and what it costs. They explain *why* Tidepack is built the way it is, so a contributor doesn't undo a choice without knowing its reasons. The format follows [Michael Nygard's original proposal](https://cognitect.com/blog/2011/11/15/documenting-architecture-decisions), with an "Options considered" section added.

## Rules
- One decision per ADR. Copy [`0000-template.md`](0000-template.md) and take the next number.
- An accepted ADR isn't edited except to fix typos or add a "Superseded by" line. To change a decision, write a new ADR that supersedes it.
- Link sources inline, next to the sentence that uses them.
- A pull request that makes a new architectural choice (a format, a protocol, a dependency that shapes the design, a safety rule) includes its ADR.

## Index

| # | Decision | Status |
|---|---|---|
| [0001](0001-record-architecture-decisions.md) | Record architecture decisions as ADRs | Accepted |
| [0002](0002-packs-for-bytes-sqlite-for-metadata.md) | Store bytes in append-only pack files and metadata in SQLite | Accepted |
| [0003](0003-keyed-blake3-object-ids.md) | Name every object by a keyed BLAKE3 hash of its plaintext | Accepted |
| [0004](0004-keyed-content-defined-chunking.md) | Keyed content-defined chunking (Chk-PHTE) for big files | Accepted |
| [0005](0005-encryption-always-on-padded.md) | Encryption always on: master key wrapped with age, sealed and padded objects | Accepted |
| [0006](0006-single-writer-single-commit-point.md) | One writer thread and one SQLite commit per snapshot | Accepted |
| [0007](0007-sync-engine-async-transports.md) | Synchronous local engine, async transports | Accepted |
| [0008](0008-what-a-snapshot-captures.md) | What a snapshot captures | Accepted |
| [0009](0009-stat-cache-racy-rule-and-mtimes.md) | Stat cache with git's racy rule; store modification times | Accepted |
| [0010](0010-sync-trees-first-closure-rule.md) | Sync compares trees first; remotes keep the closure rule | Accepted |
| [0011](0011-refs-cas-ownership-fencing.md) | Refs move by compare-and-swap, with ownership and fencing tokens | Accepted |
| [0012](0012-transports-ssh-stdio-and-s3.md) | SSH via `tidepack serve --stdio`; S3 via conditional writes | Accepted |
| [0013](0013-agent-sessions-copy-and-rewrite-cwd.md) | Agent sessions: copy files, rewrite only working-folder fields | Accepted |
| [0014](0014-hooks-on-stop-never-block.md) | Automatic snapshots on the agent's Stop hook, never blocking it | Accepted |
| [0015](0015-gc-grace-leases-fresh-mark.md) | Garbage collection: grace period, fresh re-mark, upload leases | Accepted |
| [0016](0016-remotes-are-untrusted-storage.md) | Every remote is untrusted storage | Accepted |
| [0017](0017-release-supply-chain.md) | Release supply-chain security | Accepted |
| [0018](0018-crash-testing-failpoints-and-lazyfs.md) | Crash testing: crash points, a kill loop and LazyFS | Accepted |
| [0019](0019-s3-ref-rules-run-in-the-client.md) | On S3, the ref rules run in the client process | Accepted |
| [0020](0020-s3-tombstone-delete.md) | S3 garbage collection tombstones before it deletes | Superseded by 0021 |
| [0021](0021-coordinated-remote-cleanup.md) | Coordinate remote cleanup with publication | Accepted |
| [0022](0022-version-object-ids-by-kind.md) | Include object kind in new repository IDs | Accepted |
| [0023](0023-local-workflow-state-is-plain-json.md) | Local workflow state is plain private JSON, not sealed records | Accepted |
| [0024](0024-pairing-trust-is-the-verified-ssh-connection.md) | Pairing trust is the verified SSH connection | Accepted |
| [0025](0025-reviewed-handoff-operations.md) | Reviewed handoff operations are local records bound to expected remote state | Accepted |
| [0026](0026-prepared-key-enrollment.md) | Key enrollment prepares first and binds the exact prepared wrap before publication | Accepted |
| [0027](0027-failed-json-commands-print-an-error-object.md) | A failed `--json` command prints one error object | Accepted |
| [0028](0028-release-in-this-machines-own-store.md) | A machine that is the remote can release in its own store | Accepted |
| [0029](0029-a-store-never-lowers-its-own-fence.md) | A store never lowers its own fence | Accepted |
| [0030](0030-one-command-setup-and-updates.md) | One command sets up a workspace, and updates go through the installer | Accepted |
| [0031](0031-undo-goes-back-and-restore-saves-after.md) | `undo` goes back one saved state, and `restore` saves the folder after it changes | Accepted |
| [0032](0032-find-tidepack-on-the-remote.md) | Find `tidepack` on the remote when the ssh `PATH` misses it | Accepted |
| [0033](0033-aws-credentials-and-region.md) | Take S3 credentials from the AWS CLI and the region from the bucket | Accepted |
