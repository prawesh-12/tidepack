# Handoff: moving a workspace and its conversation to another machine

`handoff` snapshots the workspace (including agent session files), pushes what's new to a remote, and gives up ownership in the same compare-and-swap that moves the ref. There is no moment where the remote has the new snapshot but this machine still owns the workspace. `resume` on the other machine pulls it, claims ownership, restores the folder (at any path), places the agent session with its recorded paths rewritten, and prints the command that continues the conversation.

```sh
# on the laptop, in the workspace:
tidepack handoff devbox
```

```text
handed off 'shop-api' to devbox (snapshot 3fa9e1c0b2d4, 2.1 MB sent)
on devbox run:
    tidepack resume 7c1e0d9a4b2f48e6a1c3d5e7f9b0a2c4 --ref main
```

The printed command is exact for a fresh receiver: the full repository id, the ref, and — for a `file://` remote, which assumes the same absolute mount on the other machine (change only the `--from` URL if not), or an `s3://` remote, which needs its own credentials there — the sender's URL. When the remote is custom SSH storage with no receiver-reachable URL known, the command is a template holding `RECEIVER_URL`; replace that one word with a URL the receiver can reach the store at, and never run the template as printed. A name-only `resume` works only where this machine already has the store.

To come home again, see [bringing it back](#bringing-it-back).

## Before the first handoff

The other machine needs a key that can open the store. If you can ssh to it as a normal login, [pair](pairing.md) fetches and enrolls its key for you: `tidepack pair devbox --ssh devbox`. Otherwise, on the machine that will resume, run `tidepack key show`, and on this machine add that recipient:

```sh
tidepack key add age1pq1…   # the other machine's `key show` output
```

KEY files added this way reach the remote on the next push. If the other machine resumes first with a key that was never added, it stops with a message explaining how to fix it (copy the identity file, use the recovery key, or add a passphrase key from a machine that can open the store).

## Resuming

```sh
tidepack resume shop-api                  # find the store on this machine by name
tidepack resume shop-api --from s3://my-bucket/workspaces
tidepack resume shop-api --to ~/code/shop-api-copy
tidepack resume shop-api --launch         # resume, then run the agent's resume command
```

How `resume` finds things:

- With `--from <url>`, it learns the repository id from the remote (the bucket's config object, a folder listing, or the id given as the workspace argument for `ssh://`), creates a local store from the remote's sealed config and key files when this machine has none, then pulls. A full repository id given this way must match a repository under that remote exactly — even when only one is there — so a copied pickup command can never silently select a different workspace that shares the root. A workspace name or an unambiguous id prefix still selects one where this machine can open the store; several matches are listed with their ids.
- Without `--from`, it searches this machine's stores by workspace name (or repository id prefix). If the workspace you run it in (or any remote this store has synced with) holds the ref, that remote is the source of truth; otherwise this machine's own store is the source. That is the case where the machine you are resuming on *is* the ssh remote. Several matches are listed with their ids; name one to choose.
- The folder is `--to` if given, else this repository's existing checkout on this machine, else the folder recorded in the snapshot when it doesn't exist or is empty. Anything else is an error asking for `--to`.
- The ref is claimed before anything is restored. If another machine owns it under a live lease, resume refuses (exit 3) and names that machine; `--force` takes it anyway, and `--force` also backs up (rather than refuses) session files that differ on this machine.
- If the folder is an existing checkout, its current state is snapped first, exactly as `restore` saves before restoring.
- Sessions are imported unless `--no-sessions` is given: files land where the agent expects them under the new path, recorded working folders are rewritten, and one line per agent is printed, such as:

```text
cd /home/bob/shop-api && claude --resume 3b5f…
```

`--launch` replaces the Tidepack process with that command (all stores closed first). Without a known-format session there is nothing to launch.

To choose exactly which conversation continues, first list this machine's candidates with `tidepack ready --list-sessions`, then pass the pair on both sides: `tidepack handoff devbox --agent codex --session <id>` prints pickup arguments carrying the choice, and `tidepack resume <repo> --agent codex --session <id>` launches only that conversation. Selecting a session does not limit what the receiver can read: the whole sessions tree (every enabled agent's history and project memory) still travels, and every enrolled key can still decrypt it. With several known-format sessions and no choice, `--launch` refuses as ambiguous before claiming anything; drop `--launch` to restore the files and choose later.

### Which agent memory travels

For Claude Code, the workspace's own project folder travels, including its `memory/`. Memory kept anywhere else does not, and nothing warns you:

- a custom `autoMemoryDirectory` setting, or a project folder renamed with `CLAUDE_CODE_PROJECT_DIR_NAME`;
- a workspace that is a subfolder of a larger Git repository: Claude Code files memory under the repository's root, so run `tidepack init` at that root instead.

Your user-level files (`~/.claude/CLAUDE.md`, `~/.claude/rules/`, skills, settings, logins) and everything in Codex outside its session files stay on each machine by design. Copy memory you need by hand after reading it. The agent also deletes old transcripts on its own schedule; a snapshot keeps its copy until [retention](gc-and-retention.md) forgets it.

### Checkouts that cannot stand alone

A linked Git worktree keeps its Git metadata in the main repository: its root `.git` is a file pointing outside the checkout. Handing that off (or forking it, or resuming an older snapshot that recorded it) would deliver files whose Git immediately breaks once the original machine is gone, so `handoff`, `fork` and `resume` refuse it with exit 1 before anything is sent, claimed, or created:

```text
error: this checkout's Git metadata is outside it (.git is a file: a linked worktree, submodule or separate git dir)
hint: make a standalone clone, re-apply your changes there, and run `tidepack init` in it; nothing was sent or claimed
```

The same refusal covers a `.git` directory that shares a common directory with another checkout and a `.git` symlink. Classification looks at the root `.git` entry itself (on disk for `handoff`, in the recorded snapshot for `fork` and `resume`) and never runs Git or follows the link. Ordinary `snap`, `push` and `pull`, and `restore` into the original folder, are unaffected — a linked worktree is still fine to back up on the machine that holds its metadata. Git alternates, submodules, LFS and sparse checkout are not inspected.

## Reviewed handoffs and recovery

For a move you want reviewed before anything is sent, prepare and apply are separate commands bound to one exact snapshot:

```sh
tidepack handoff devbox --prepare          # snapshot + scan + read remote; sends nothing
tidepack handoff --apply <operation-id>    # in a terminal; revalidates, then sends and releases
```

Prepare shows the snapshot, what differs from the devbox copy, the eligible conversation, the readers, the observed remote version/fence/owner, and the 15-minute expiry. Apply re-checks the folder and session bytes against that snapshot, re-scans, compares the remote ref with the reviewed expectation, and asks once on the terminal. If anything reviewed changed — files, session bytes, the remote ref — apply refuses (exit 3) and releases nothing; prepare again. Recent edits made after apply's own check are reported locally, never silently included. If the CAS refuses after encrypted packs were uploaded, those bytes stay on the remote (they were already authorised); the ref simply does not move.

Each side keeps a local operation record, inspectable any time with `tidepack operation show <id>` (add `--refresh` to reconcile against the remote authority by reading it):

| Last durable evidence | What `operation show --refresh` may do next |
|---|---|
| `Prepared`, still valid | Apply may proceed after revalidation and confirmation. |
| `Sending`, authority unreachable | Stays unknown. Print the id, wait, check again. Never retry blind. |
| `Sending`, authority unchanged or absent | Stays unknown: one read cannot rule out a delayed submission. Prepare a fresh handoff if you abandon this one; the old record stays non-terminal and is never pruned. |
| `Sending`, exact released successor seen | Report the release and mirror it locally. Do not send another release. |
| `Sending`, same snapshot but different fence/owner | Show the observed ownership; the outcome stays ambiguous. |
| `Claiming`, expected successor owned here | Recheck locally before continuing with the restore and import. |
| `Restored`, import incomplete, same owner | Finish only the remaining imports, rechecking conflicts. No second claim. |
| `Aborted` | The attempt is over. Prepare again (sender) or run `tidepack resume` again (receiver). |
| `Released` / `Imported` | Historical record only; repeating the command mutates nothing. |

The receiver's printed pickup command from a reviewed handoff also carries `--expect-snapshot`, so a receiver whose ref head moved in the meantime refuses (exit 3) instead of claiming a snapshot nobody reviewed.

## Bringing it back

Which command you use depends on where the store is, because that is where the owner is decided.

| How you sent it | On the other machine, when you're done | Back on the first machine |
|---|---|---|
| `ssh://` to that machine | `tidepack handoff --here` | `tidepack resume <id>` |
| A remote both machines can reach: `s3://`, a shared `file://` mount, or an SSH storage host | `tidepack handoff <remote>` | the command it prints |

The first row needs nothing from your laptop: it can be asleep, behind NAT, or run no SSH server. `--here` snapshots the work, scans it for secrets, and releases it in that machine's own store. It sends nothing. The laptop fetches it later over the same SSH route it used to send:

```sh
# on the devbox, after the agent finishes its turn:
tidepack handoff --here

# on the laptop, whenever it is back online:
tidepack ready devbox                     # says work is waiting, with the command below
tidepack resume 7c1e0d9a4b2f48e6a1c3d5e7f9b0a2c4 --ref main
```

Without `--here`, the devbox still owns the workspace and the laptop's `resume` is refused (exit 3). Run `--here` there rather than reaching for `--force`: force is for a machine that is gone for good, and anything it had not saved stays behind.

`--here` refuses with `synced with …` when this machine syncs the ref with another remote. That remote decides the owner, so hand off to it by name.

Only the changed pieces travel in either direction.

## While you're away

After a handoff, snapshots on the machine you left go to a side ref such as `main@laptop-1` (you'll be told once). Nothing is lost and nothing is merged: when you resume back, `main` takes the other machine's line and your side ref keeps yours, ready to diff.

When resume replaces a registered checkout with unsaved changes, it first records those changes on a side ref of the checkout’s previous ref. The command prints the saved name and includes it in the JSON field `saved_ref`. A clean checkout needs no recovery ref. After resume, the checkout follows the requested ref.

If an agent session file changed in the last ten seconds, `handoff` warns that the agent may still be running; the snapshot holds complete lines only.

## When something goes wrong

| Message | What to do |
|---|---|
| `… is owned by …, whose lease has not run out` (exit 3) | That machine hasn't handed the work off. Run `tidepack handoff` there (`--here` if it is the SSH remote itself), then resume. `tidepack resume --force` takes over anyway, for a machine that is gone. |
| `an earlier resume (…) was closed: …` (exit 3) | The ref moved on since that attempt. Nothing was claimed; run `tidepack resume` again to start over. |
| `the destination changed after …` (exit 3) | The folder was edited while resume worked. Your edits are still there; stop the editor and run `tidepack resume` again, which saves them on a side ref first. |
| `this checkout's Git metadata is outside it …` (exit 1) | The checkout depends on Git metadata on another folder or machine. Make a standalone clone, re-apply your changes there, and run `tidepack init` in it. |
| `no repository <id> under …` or `no repository matching '…' under …` | Nothing under that `--from` root is the repository asked for. Check the full id and the URL (for `file://`, that the other machine mounts the same path). |
| `no store on this machine matches …` | Pull it first with the full repository id from the handoff output: `tidepack resume <repository-id> --from <url>`. |
| `this machine's identity … cannot open the store` | Add this machine's key (see above), copy the identity file, or unlock with the recovery key. |
| `… exists and is not empty` (choosing a folder) | Pass `--to <empty-or-new-dir>`. |
| `existing session files differ from the imported ones` (exit 3) | Nothing was claimed or restored. Re-run with `--force` to back the local copies up to `<name>.tidepack-bak-<time>` and place the snapshot's. |
