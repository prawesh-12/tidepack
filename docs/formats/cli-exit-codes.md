# CLI exit codes and JSON output

Scripts and agent hooks depend on these.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | success, including "no changes" |
| 1 | error; stderr says what failed (`error:`) and what to do (`hint:`) |
| 2 | usage error (unknown command or flag, bad arguments) |
| 3 | conflict: the ref moved, the machine is fenced off, or isn't the owner; a push the remote is ahead of ("pull first"); an incoming session destination that differs from or cannot hold the imported file |
| 4 | corruption: bytes in the store failed a check, or a remote sent data or a ref that failed one (tampered, rolled back, incomplete) |
| 5 | blocked by the secret scan |
| 6 | store busy: another process held the store lock for 30 s (here, or on the remote), or another `resume` of the same repository is running on this machine |

## JSON

With `--json`, every command prints exactly one JSON object on stdout and nothing else, whether it succeeds or [fails](#errors); logs and warnings go to stderr. The one exception is the hook, `snap --hook`, which never prints on stdout. Field names are snake_case and are only ever added, never renamed or removed.

- Ids are 64 lower-case hex characters.
- Times are milliseconds since the Unix epoch (`created_at_ms`).
- A path is an object: `{"path": "src/main.rs", "path_b64": "c3JjL21haW4ucnM="}`. `path` is for reading (control characters and bytes that aren't UTF-8 appear as `\xHH`); `path_b64` is the exact bytes.
- Capture methods: `hook`, `double_scan`, `fs_snapshot`, `fuzzy`.
- Changes: `added`, `deleted`, `modified`, `mode_changed`, `type_changed`, `symlink_changed`.

### Errors

A command that fails prints this object on stdout and the same text as `error:` and `hint:` lines on stderr ([ADR 0027](../adr/0027-failed-json-commands-print-an-error-object.md)):

```json
{"schema_version":1,"error":{"kind":"conflict","reason":"owned_elsewhere","exit_code":3,"message":"main is owned by devbox, whose lease has not run out","hint":"…"}}
```

| Field | Type | Meaning |
|---|---|---|
| `kind` | string | Names the exit code: `error` (1), `usage` (2), `conflict` (3), `corrupt` (4), `secret_blocked` (5), `busy` (6). |
| `reason` | string or `null` | A stable code for the cause, from the table below. `null` when the cause has none. Codes are only ever added, so accept ones you don't know. |
| `exit_code` | integer | The process's exit code. |
| `message`, `hint` | string, string or `null` | For people. The wording can change in any release; never match on it. |

Branch on the exit code or `kind` first, then on `reason`. A command that printed its result before failing prints no second object: `verify` with problems (exit 4), a [push blocked by the secret scan](secret-scan.md) (exit 5), and `gc` or `rekey` with failed remotes (exit 1) keep their own shapes below.

| `reason` | What happened | What helps |
|---|---|---|
| `bad_arguments` | Unknown command or flag, or a malformed value | Fix the command once |
| `no_workspace` | No `.tidepack.toml` here or above | Run it in the workspace, or `tidepack init` |
| `no_remote` | The named remote isn't configured, or none is | `tidepack remote list` |
| `several_remotes` | More than one remote and none named | Name one |
| `no_store` | This workspace's store isn't on this machine | Pull or resume it from a remote |
| `no_snapshot` | The ref has no snapshot here | `tidepack snap` |
| `key_not_enrolled` | No key on this machine opens the store | Enroll this machine's key from one that can |
| `not_portable` | The checkout's Git metadata is outside it | Make a standalone clone |
| `needs_terminal` | Consent is needed and there is no terminal | Give the command to a person to run |
| `plan_expired` | The prepared handoff is older than 15 minutes | Prepare again |
| `inputs_changed` | Files, sessions, readers or the route changed since review | Prepare again and review |
| `session_not_found` | The chosen conversation isn't in the snapshot | `tidepack ready --list-sessions` |
| `session_ambiguous` | `--launch` matches several conversations | Choose with `--agent` and `--session` |
| `ssh_failed` | `ssh` could not connect or log in | Try `ssh HOST` by hand |
| `remote_tidepack_missing` | The host has no `tidepack` on its PATH or in the usual install folders | Install it, or set `--remote-bin` |
| `bucket_access` | The bucket refused this machine's AWS credentials, or they are missing | `aws sts get-caller-identity`; check the bucket name |
| `noisy_login` | The host's shell prints text on login | Quiet its startup files |
| `connection_lost` | The connection timed out or broke | Run it again; pushes continue where they stopped |
| `protocol_mismatch` | The two sides run incompatible versions | Upgrade the older one |
| `wrong_repository` | The remote holds a different workspace under this id | Check the URL |
| `remote_empty` | The remote has no copy, or not this ref | Push from the machine that has it |
| `remote_ahead` | The remote has snapshots this machine lacks | Pull first |
| `ref_moved` | The ref changed while the command ran | Look at it again, then retry |
| `owned_elsewhere` | Another machine owns the ref and its lease is live | Let it hand off; don't force |
| `handed_off` | This machine no longer holds the ref | Pull, then compare your side ref |
| `synced_elsewhere` | `handoff --here` on a ref that a remote decides | Hand off to that remote |
| `outcome_unknown` | A change was sent and its answer was lost | `tidepack operation show ID --refresh`; never repeat it blindly |
| `recorded_remotely` | The remote took the change but recording it here failed | `tidepack pull`, then inspect the operation |
| `remote_untrusted` | The remote rolled back, was tampered with, or sent bad data | Stop and keep the evidence |
| `store_corrupt` | The local store failed a check | `tidepack verify` |
| `store_busy` | Another process holds the lock | Wait and retry |
| `not_updatable` | `tidepack update` found no Homebrew or Cargo install for this binary | Update it the way it was installed |
| `update_failed` | The installer that `tidepack update` ran failed or could not start | Read the installer's output on stderr |

## Command results

Examples:

```json
{"snapshot":"3fa9…","created":true,"files":1834,"files_read":12,"bytes_read":48211,"new_bytes_stored":20114,"method":"double_scan","unstable":[],"elapsed_ms":143,"side_ref":null}
{"snapshot":"3fa9…","created":false}
{"snapshots":[{"id":"…","parent":"…","created_at_ms":1764500000000,"machine":"laptop","method":"hook","message":"…"}]}
{"a":"…","b":null,"changes":[{"path":"src/main.rs","path_b64":"c3JjL21haW4ucnM=","change":"modified"}]}
{"restored":"…","saved":"…","head":"…","files_written":3,"bytes_written":5120,"files_fixed":0,"symlinks_written":0,"folders_created":0,"paths_deleted":2}
{"packs":3,"objects":120,"snapshots":5,"trees":40,"refs":2,"problems":[],"ok":true}
```

`snap`'s `side_ref` names the side ref the snapshot went to because another machine owns the workspace's ref ([ownership](wire-protocol.md#ownership)), else `null`.

`restore`'s `saved` is the snapshot taken before the folder changed. `head` is the snapshot taken after, which now matches the folder (see [restore](restore.md#after-a-restore)). `restore --dry-run --json` prints `{"target", "dry_run": true, "files_to_write", "bytes_to_write", "writes", "deletions", "out_of_scope_losses"}` and changes nothing. `writes` lists the files whose contents would go back: changed since the target, or missing and re-created. `deletions` lists the paths only the folder has. Each path is `{"path", "path_b64"}`. `undo --json` prints the same object as `restore`, and `undo --dry-run --json` prints restore's dry-run object.

`verify`'s problem types are listed in [verify](verify.md).

`fork --json` prints `{"fork", "ref", "path", "snapshot", "reflinked", "copied", "from_store", "symlinks", "folders"}`.

`push --json` prints `{"remote", "url", "ref", "snapshot", "up_to_date", "version", "snapshots", "packs_sent", "whole_packs", "objects_sent", "bytes_sent", "trees_visited", "allowed_secrets"}`. A push blocked by the secret scan (exit 5) prints `{"blocked": true, "findings": [...], "allowed_secrets": [...]}` instead, each finding `{"path", "path_b64", "line", "rule", "preview", "length"}` with the secret redacted to its first four characters and its length; see [secret scan](secret-scan.md).

`pull --json` prints `{"remote", "url", "ref", "snapshot", "outcome", "side_ref", "snapshots", "objects_fetched", "bytes_fetched"}`, where `outcome` is `up_to_date`, `created`, `fast_forward` or `diverged`, and `side_ref` names the ref this machine's own head was kept under when it diverged (else `null`).

`take --json` prints `{"remote", "url", "ref", "snapshot", "version", "fence", "owner_name", "previous_owner_name"}`. Against an owner whose lease is live, without `--force`, it exits 3 and names the owner and when the lease runs out.

`pair NAME --ssh HOST [--remote-bin BIN] [--expect-recipient RECIPIENT] [--show-full-recipient] --json` prints `{"schema_version":1,"name","url","key_id","state":"paired"|"unchanged","next_action":"ready"}`. The enrollment lookup runs `tidepack key show --json` on the host over an SSH connection with strict host-key checking (it may initialize an identity there, as pairing is explicit); reviewed-transfer revalidation instead runs `key show --existing-only --json` through the enrollment `--remote-bin` bound in the pairing record, so prepare writes nothing on the receiver, and a transfer route whose configured `remote_bin` differs from the enrollment one refuses; a `remote_bin` retained in this workspace's config is never used for that lookup (only the `--remote-bin` flag applies there), and `pair` warns when one is retained because future transfers will run it. Without `--expect-recipient` (the exact canonical recipient string), pairing asks for terminal confirmation first. Enrollment prepares before it publishes (see [local state](local-state.md#pairing-records) and [ADR 0026](../adr/0026-prepared-key-enrollment.md)): the wrap is prepared privately, its exact identity is bound into the intent record, and only then published, so an interrupted pairing completes that exact wrap or refuses for review — never a key adopted by inventory. `state` is `"unchanged"` when the binding already existed complete (the expected-recipient check still runs first).

`refs --json` prints `{"remote", "refs": [{"name", "snapshot", "version", "fence", "owner", "owner_name", "lease_expires_ms"}]}`, sorted by name. Without a remote it lists this store's own refs, `remote` is `null` and so is every `lease_expires_ms`. `owner` is a machine's random id; `lease_expires_ms` is by the remote's clock. `refs delete <name> --json` prints `{"deleted": "<name>"}` after removing one local ref (refused for the ref this workspace is on, and for names that do not exist); snapshots it pointed at stay until gc.

`handoff --json` prints `{"remote", "url", "ref", "snapshot", "bytes_sent", "released", "fence", "side_ref", "resume_command", "repository", "resume_argv", "needs_location"}`. The release rides on the push's own compare-and-swap, so a successful handoff has `released: true` and the fence raised by exactly one. `repository` is the full id as 32 lower-case hex characters. `resume_argv` is the receiver's argument vector after the binary name — `["resume", "<repository>", "--ref", "<ref>", "--from", "<url>"]`, with the `--from` pair omitted when `ssh://` names the receiver's own default store — and `resume_command` is that vector rendered as one shell line with the binary name first. When the remote is custom SSH storage with no receiver-reachable URL known, `resume_argv` is `null`, `needs_location` is `true`, and `resume_command` is a display template holding the literal `RECEIVER_URL` in place of `--from`'s value; the template is never executable. In every other case `needs_location` is `false`. See [Restore and diff](restore.md#independent-checkouts) for the checkout layouts `handoff` refuses before sending anything (exit 1).

`handoff --here [--ref REF] [-m MSG] [--agent A --session ID] [--allow-secret …] --json` releases the ref in this machine's own store instead of on a remote, for a machine that *is* the other one's `ssh://` remote ([ADR 0028](../adr/0028-release-in-this-machines-own-store.md)). It sends nothing and prints the fields above with `remote` and `url` `null`, `bytes_sent` 0 and `needs_location` `false`; `resume_argv` has no `--from`, for a machine that already holds this workspace. Running it again with nothing new reports the same release and changes nothing. It exits 3 when another machine owns the ref, when this machine already released it and has newer work, or when this store has synced the ref with a remote (reason `synced_elsewhere`). It conflicts with a remote name, `--prepare` and `--apply`.

`resume --json` prints `{"workspace", "operation_id", "saved_ref", "repository", "ref", "snapshot", "folder", "commands", "sessions_written", "warnings", "launch_argv", "session_choice"}`, where `folder` is a path object, `operation_id` names the receive record this attempt created or continued (`null` when there was nothing to claim), `saved_ref` names the side ref a dirty destination was preserved on (`null` when clean), `commands` holds the validated resume suggestions — only the explicit choice when one was given, otherwise one per launchable agent preference (for example `claude --resume <id>`) — and `sessions_written` lists the session-tree paths placed. `--force` backs up differing regular session files and forces an ownership claim past a live lease; it never authorizes deleting excluded workspace files or replacing an unsupported session destination, which refuse in both modes. The destination is verified against its saved baseline before claiming and again before replacement: a late edit refuses (exit 3) with the edit and the saved snapshot intact, and a post-claim refusal still names the operation to inspect. `launch_argv` is the one argument vector `--launch` would exec (the explicit `--agent`/`--session` choice when given, else the single launchable session), or `null` when there is nothing unambiguous to launch; `session_choice` echoes the validated `{"agent", "id"}` selection or is `null`. With `--launch`, the process is replaced by `launch_argv` after printing, so no JSON follows it. Selecting a session chooses the launch only — see [agent sessions](agent-sessions.md#selecting-a-conversation) for what the receiver can read.

`ready --list-sessions [--cursor CURSOR] --json` is local-only (never combined with a remote) and prints `{"schema_version", "sessions": [{"agent", "id", "last_write_ms", "state"}], "next_cursor"}`, sorted by `(agent, id)`, at most 20 per page. `state` is `usable`, `settling` (written within ten seconds) or `unknown_format`. `next_cursor` is `"<offset>:<agent>:<id>"` for the last row shown, or `null` at the end; a cursor whose row is no longer at that offset exits 1 asking for a fresh listing. No titles, paths, prompts or excerpts appear.

`ready [REMOTE] [--ref REF] --json` ({schema_version: 1}):

| Field | Type | Meaning |
|---|---|---|
| `schema_version` | 1 | |
| `state` | string | One of `local_only`, `changes_pending`, `remote_matches`, `diverged`, `unknown`, derived in the order described under [ready observations](../guides/two-machines.md#ready-what-is-saved-sent-and-still-only-here). |
| `ref` | string | The ref checked; the checkout's own ref unless `--ref` names another (a side ref may be named for reading). |
| `workspace.git` | string | `none`, `standalone`, `git_file`, `shared_common_dir` or `git_unsupported`, from the live root layout (see [restore](restore.md#independent-checkouts)). |
| `workspace.changed_files` | integer or `null` | Paths differing from the local head snapshot. `null` when there is no head snapshot, or the head moved twice during the check. |
| `local.snapshot` | 64-hex or `null` | The local head, or `null` when the ref has no snapshot. |
| `local.created_at_ms` | integer or `null` | |
| `session.files_newer_than_snapshot` | integer or `null` | Captured-candidate session files modified after the head snapshot. `null` when no agent is enabled, there is no head snapshot, or the head moved twice during the check. |
| `session.settling` | boolean | Any captured-candidate session file was modified within the last ten seconds. A settling file may still gain its last line, so (with a snapshot present) it is a `session_settling` blocker and keeps the state out of `remote_matches`, exactly like a partial tail. |
| `session.partial_tail` | boolean | Any captured-candidate session file does not end with a newline, so its last line is incomplete on disk. |
| `remote` | object or `null` | `null` when no remote was named. A named remote is read with authentication checks only: nothing is created, uploaded, claimed or released. |
| `remote.name` | string | The configured remote name, never its URL. |
| `remote.state` | string | One of `absent`, `matches`, `behind`, `ahead`, `diverged`, `unknown`. |
| `remote.snapshot`, `remote.version`, `remote.fence` | 64-hex / integer or `null` | Set when a remote head was read; otherwise `null`. |
| `remote.owner` | string | One of `self`, `other`, `unowned`, `unknown`. |
| `remote.reason` | string or `null` | `null` unless `remote.state` is `unknown`: one of `unreachable`, `auth_failed`, `busy`, `protocol_mismatch`, `repo_mismatch`, `remote_head_not_local` (the remote head is not in this store, so its ancestry cannot be checked without fetching). |
| `observed_at_ms` | integer | This machine's clock when the remote was read (also set for a local-only check). |
| `blockers` | array of `{"reason"}` | At most one entry per reason: `not_portable`, `no_snapshot`, `local_changes`, `session_newer`, `session_partial_tail` (a candidate session file ends mid-line, so the last turn is not proven on disk; this alone keeps the state out of `remote_matches` even when the refs are equal), `session_settling` (a candidate session file was written within ten seconds and may still gain its last line; same effect), `remote_behind`, `remote_ahead`, `remote_diverged`, `remote_unknown`, `owned_elsewhere` (another machine owns the ref on the remote, so a handoff from here is refused; `next_action` is `inspect_remote` when this machine has a newer snapshot). `remote_behind` covers both `behind` and `absent`: a saved snapshot the remote does not have yet. |
| `next_action` | string | One of `snapshot`, `review_local_changes`, `handoff`, `resume`, `inspect_remote`, `name_a_remote`, `fix_git_layout`, `none`. `resume` means the remote's ref was handed off, nobody has claimed it, and it holds a snapshot this machine lacks: the work is waiting to be picked up. |
| `resume_argv` | array or `null` | With `next_action` `resume`, the arguments after the binary name that pick the work up; otherwise `null`. |

No file names, URLs, owner machine names or session ids appear in this object. `ready` exits 0 for every completed observation, blockers included; a remote given as a URL instead of a configured name is a usage error (exit 2). Naming a remote may update this machine's anti-rollback record of that ref (never anything on the remote); naming none opens the store read-only and connects nowhere. A ref that rolled back, was tampered with, or vanished after being seen exits 4 with the [error object](#errors) and no observation, like every other command.

`handoff REMOTE --prepare [--ref REF] [-m MSG] [--agent A --session ID] --json` writes no remote state: it snapshots if needed, scans the exact outgoing scope, reads the authenticated remote ref without creating anything, and persists a local [operation record](local-state.md#operation-records). It prints `{"schema_version":1,"operation_id","state":"prepared","ref","snapshot","session","remote":{…},"blockers":[…],"expires_at_ms","next_action":"apply"}` (the `remote` object is the `ready` shape; `session` is the validated choice or `null`). It also discloses the reviewed scope: `readers` is `{"total","ids","paired","paired_key_id"}` naming every enrolled KEY wrap id (full recipients are never printed; `paired` is reported only when the pairing binding still verifies against this destination and its enrolled key — a stale binding refuses the prepare), and `sessions_total`/`sessions_other` count the captured conversations. Live session evidence is reported as `session_settling`/`session_partial_tail` booleans plus a `warnings` array of the same reason strings: a partial tail means the snapshot holds complete lines only and the last turn may not be on disk yet, so guided workflows must stop on it instead of offering apply. Apply refuses with exit 3 if the enrolled key set, the endpoint, the workspace or any enabled captured session file changed since prepare (all revalidated after consent, before anything is sent), and publishes exactly the wraps prepare froze through the validated route. A scan block leaves no usable plan. `--prepare` conflicts with `--apply` and `--allow-secret`.

`handoff --apply OP_ID --json` loads that record (an unknown, malformed, expired, or terminal id is refused before any network write), revalidates the reviewed bytes and scan, compares the authenticated remote ref with the reviewed expectation, asks for terminal confirmation, then pushes with the expected version carried into the final compare-and-swap that also releases ownership. It never takes a fresh snapshot. Success prints the one-shot handoff fields plus `operation_id` and pickup arguments that also carry `--expect-snapshot <64 hex>`. Inputs that changed exit 3 with reason `inputs_changed`; a remote that moved exits 3; a lost reply exits 1, leaves the record `OutcomeUnknown`, and reports reason `outcome_unknown`, to act on only through `operation show`. `--apply` conflicts with every other handoff flag.

`operation show OP_ID [--refresh] --json` prints `{"schema_version":1,"operation_id","direction","stage","snapshot","ref","expected","achieved","expires_at_ms","reason","refreshed","observed","next_action"}` from local evidence; `observed` is `null` unless `--refresh` ran, then it is the authenticated authority tuple or `{"state":"absent"}`. Refresh may reconcile `Sending`/`OutcomeUnknown` to `Released` (or `Claiming` to `Claimed`) by reading alone when the exact successor is present; an unchanged, absent or later authority leaves the outcome uncertain and never aborts the record, and a failed read changes nothing. `next_action` is one of `apply`, `prepare`, `wait` (the record is dated in the future; check the clock), `refresh` (a send whose outcome is uncertain), `resume` (an unfinished receive, or an aborted one to start over) and `none`. Without `--refresh` it never touches the network. Without `--json` it prints the same facts as labeled lines. It works from outside any workspace (the record is found in local state by id, its store opened by repository id) and never creates an identity, store or checkout to do so. `resume --json` also carries `operation_id` when a receive record exists, and recoverable resume failures name it in the hint.

`resume --expect-snapshot <64 hex>` (from reviewed pickup arguments) compares the id with the snapshot the pull selected before either claim branch; a mismatch exits 3 before claiming or restoring. The flag is additive: receivers without it simply do not check.

`hooks install --json` prints `{"agent", "file", "scope", "installed": true, "changed"}`; `hooks uninstall --json` the same with `"installed": false`; `hooks status --json` prints `{"targets": [{"agent", "scope", "file", "state"}], "recent_events": [{"agent", "checkout": {"path", "path_b64"}, "at_ms", "elapsed_ms", "outcome", "reason", "snapshot", "historical"}]}` with `state` one of `installed`, `not installed`, `file unreadable`. `recent_events` holds the latest recorded hook outcome per agent for the current workspace only (empty outside one); `outcome` is `snapshot`, `no_changes`, `ref_moved` or `skipped` (with `reason` `busy` or `error`), `snapshot` is a 64-hex id or `null`, `elapsed_ms` is how long that capture took, and `historical` is true when no target for that agent is currently installed. Human lines label the entry a *last observation* with its date, time and age, plus the historical note when applicable. Absence of an event is unknown evidence, never proof a hook ran or failed. `snap --hook` never prints JSON and never prints on stdout at all: it writes one line to `$TIDEPACK_STATE_DIR/hook.log` and always exits 0 (see [automatic snapshots](../guides/agent-hooks.md)).

`gc --json` prints `{"forgotten", "packs_deleted", "packs_repacked", "bytes_freed", "waiting": [{"pack", "marked_ms"}], "dry_run", "meta_db_before", "meta_db_after"}`. `gc --remote <name> --json` prints `{"remote", "candidates", "marked", "deleted", "kept": [{"pack", "reason"}], "bytes_freed", "repo_deleted"}` with counts; `gc --all-remotes --json` prints `{"remotes": […those objects…], "failures"}` and exits 1 when any remote could not be cleaned. `gc --remote <name> --delete-repo <id> --json` prints the same remote object plus `url` and `repository`. See [gc and retention](gc.md).

`rekey --json` prints `{"old_repository", "new_repository", "snapshots_copied", "recipients_kept", "remotes_pushed", "failures"}`, and exits 1 when some remotes could not be updated (the checkout has still switched to the new repository; the warnings name the remotes to push by hand).

`shell-init --json` prints `{"shell", "script"}`; without `--json` it prints just the script (shell code defining `tp` only when `tp` is still free), meant for `eval "$(tidepack shell-init)"`.

`init [--name NAME] [--recipient RECIPIENT]… [--no-hooks] --json` prints `{"repository","name","path","created","snapshot","first_snapshot_taken","hooks"}`. In a new workspace `created` is `true` and `snapshot` is the full id of the first snapshot, `initial snapshot`, which init always takes. In a folder that is already a workspace, init creates no store and leaves `.tidepack.toml` alone: `created` is `false`, `snapshot` is the newest snapshot, and `first_snapshot_taken` says whether this run took the first one because there was none. `--name` or `--recipient` on an existing workspace exits 1, and so does a `.tidepack.toml` that names a store this machine doesn't have (reason `no_store`). `hooks` has one entry per agent whose home folder exists (none with `--no-hooks`): `{"agent":"claude"|"codex","file","installed","changed","error"}`. A hook that could not be written has `installed: false` and its cause in `error`; init still exits 0 ([ADR 0030](../adr/0030-one-command-setup-and-updates.md)).

`update [--check] --json` prints `{"method":"homebrew"|"cargo"|"manual","binary","command","updated","version_before","version_after"}`. `command` is the installer command as a list, `null` for `manual`. With `--check` nothing runs, `updated` is `false` and `version_after` is `null`. Without `--check`, `manual` fails with reason `not_updatable`, and a failing or missing installer fails with `update_failed`. The installer's own output goes to stderr.

A push that is fenced off (the ref was handed off since this machine last held it) exits 3; its error names the side ref the snapshot was kept under, if one was needed.

`remote list --json` prints `{"remotes": [{"name", "url", "remote_bin"}]}`.

`doctor --json` prints `{"checks": [{"name", "status", "detail", "hint"}]}`, where `status` is `ok`, `warn` or `fail`, `hint` may be `null`, and the names, in order, are: `version`, `store_space`, `filesystems`, `reflink`, `case_sensitivity`, `identity_file`, `store_permissions`, `key_wrapping`, `core_dumps`, `remotes`, `remote_gc`, (with `doctor --remote <name>` on an `s3://` remote: `bucket_hardening` with the two `aws s3api` commands to check versioning and Object Lock), `ssh`, `claude_code`, `codex`, `hooks`, `inotify`. `doctor` exits 1 when any check fails.
