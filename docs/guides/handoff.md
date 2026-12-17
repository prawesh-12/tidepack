# Move a workspace to another machine

`tidepack handoff` sends your project folder and the agent's conversation to another machine. `tidepack resume` on that machine restores the folder and opens the conversation, so the agent carries on where it stopped.

The examples call your machines **laptop** and **devbox**.

| Your machines | Read |
|---|---|
| You can `ssh devbox` from the laptop | [Over SSH](#over-ssh) |
| They can't reach each other, but both can reach a bucket or a shared drive | [Through a bucket or a shared drive](#through-a-bucket-or-a-shared-drive) |
| The work is on the devbox and you want it back | [Bringing it back](#bringing-it-back) |

## Before the first handoff

- Install Tidepack on both machines. See [install](../install.md).
- Set up the project on the laptop with `tidepack init`.
- The devbox needs a key that can open the project's store:
  - **If you can `ssh` to it with a normal login,** [pair](pairing.md) fetches and adds its key for you. The [SSH route](#over-ssh) starts with that.
  - **Otherwise,** run `tidepack key show` on the devbox, then add its output on the laptop:

    ```sh
    tidepack key add age1pq1…   # the devbox's `key show` output
    ```

A key added by hand reaches the remote with the next push. If the devbox runs `resume` with a key that was never added, it stops and explains the fixes: copy the identity file, use the recovery key, or add a passphrase key from a machine that can open the store.

## Over SSH

Check these first:

- `ssh devbox` works from the laptop without a password prompt. Tidepack runs `ssh` in batch mode, so it never stops to ask.
- You have connected once by hand and accepted the devbox's host key.
- Tidepack is installed on the devbox. Tidepack finds it on the `PATH` or in the usual install folders (`~/.cargo/bin`, `~/.local/bin`, Homebrew, `/usr/local/bin`). If it is somewhere else, add `--remote-bin /path/to/tidepack` to `pair`.
- The devbox's shell startup files print nothing for non-interactive shells. Extra text breaks the connection.

**1. Pair the devbox, once per project.** On the laptop, in the project folder:

```sh
tidepack pair devbox --ssh devbox
```

Pairing fetches the devbox's key over SSH and asks you to confirm. It then adds a remote called `devbox`. Read more in [pairing](pairing.md).

**2. Hand off.** On the laptop:

```sh
tidepack handoff devbox
```

```text
handed off 'shop-api' to devbox (snapshot 3fa9e1c0b2d4, 2.1 MB sent)
on devbox run:
    tidepack resume 7c1e0d9a4b2f48e6a1c3d5e7f9b0a2c4 --ref main
```

You can close the laptop as soon as `handoff` finishes.

**3. Resume.** On the devbox, run the printed command. Add `--launch` to open the conversation too:

```sh
tidepack resume 7c1e0d9a4b2f48e6a1c3d5e7f9b0a2c4 --ref main --launch
```

Sending and giving up ownership happen in one atomic update on the remote. There is no moment when the remote has the new snapshot but the laptop still owns the work.

## Through a bucket or a shared drive

Give both machines access to the storage first:

- **S3:** create the bucket, then give both machines AWS access: `aws configure` or `aws login`, an EC2 instance role, or `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`. See [remote credentials](remotes.md#credentials).
- **Shared drive:** mount it on both machines. If the paths differ, change the `--from` URL in the command that `handoff` prints.

**1. Add the devbox's key by hand,** as in [before the first handoff](#before-the-first-handoff).

**2. Add the storage as a remote.** On the laptop:

```sh
tidepack remote add bucket s3://my-bucket/shop-api    # one folder per project; or file:///mnt/shared
```

**3. Hand off, then resume.** On the laptop, run `tidepack handoff bucket`. On the devbox, run the command it printed. That command includes `--from` with the storage's URL.

## Check before you move

| Question | Command |
|---|---|
| Is everything saved and sent? Can I close the laptop? | `tidepack ready devbox` |
| What will a handoff send, and who can read it? | `tidepack handoff devbox --prepare` |
| Which conversations are in this project? | `tidepack ready --list-sessions` |

`--prepare` sends nothing. See [reviewed handoffs](#reviewed-handoffs-and-recovery).

## What moves and what stays

| Moves with you | Stays on each machine |
|---|---|
| Every file in the folder, including uncommitted and untracked files | `.env` files and private keys |
| `.git/`, with your branches and history | Agent logins, user settings, and your installed tools |
| The agent's conversation, with its paths changed for the new machine | Running processes, open ports, and databases |
| Ignored folders that you choose, such as `node_modules` or `target` | Claude Code memory kept [outside the project folder](#which-agent-memory-travels) |

Copy `.env` files to the other machine yourself. To see what was left out and why, run `tidepack snap --show-excluded`. If both machines keep working on the same project, read [two machines, one workspace](two-machines.md).

## The printed resume command

Run the command `handoff` prints as it is. It names the exact repository and ref, and, when the devbox needs it, where to fetch from:

- **`file://` remote:** the command assumes the other machine mounts the folder at the same path. If it doesn't, change only the `--from` URL.
- **`s3://` remote:** the other machine needs its own bucket credentials.
- **Custom SSH storage with no address the receiver can reach:** the command is a template that holds the word `RECEIVER_URL`. Replace that word with a URL the receiver can reach the store at. Never run the template as printed.

A `resume` with only a workspace name works only where this machine already has the store.

## Resume on the other machine

```sh
tidepack resume shop-api                  # find the store on this machine by name
tidepack resume shop-api --from s3://my-bucket/shop-api
tidepack resume shop-api --to ~/code/shop-api-copy
tidepack resume shop-api --launch         # resume, then start the agent
```

### Where `resume` gets the work

- **With `--from <url>`,** it learns the repository id from the remote: the bucket's config object, a folder listing, or, for `ssh://`, the id you gave. If this machine has no store for it, it creates one from the remote's sealed config and key files, then pulls.
  - A full repository id must match a repository under that remote exactly, even when only one is there. A copied command can never pick a different workspace that shares the same root.
  - A workspace name or an id prefix that matches only one repository also works where this machine can open the store. Several matches are listed with their ids.
- **Without `--from`,** it searches this machine's stores by workspace name or repository id prefix.
  - If the workspace you run it in, or any remote this store has synced with, holds the ref, that remote is the source of truth. When several do, such as a backup remote next to the one you hand off through, the one the latest handoff went through wins.
  - Otherwise this machine's own store is the source. That is the case when the machine you resume on *is* the SSH remote.
  - Several matches are listed with their ids. Name one to choose.

### Where it restores

The folder is the first of these that applies:

1. `--to`, if you gave it.
2. This repository's existing checkout on this machine.
3. The folder recorded in the snapshot, if it doesn't exist or is empty.
4. A folder of the same name in the current folder, when the recorded one can't be created on this machine (for example, it is under another user's home). This is what `git clone` does.

Anything else is an error that asks for `--to`. If the folder is an existing checkout, `resume` saves its current state first, as `restore` does.

### Ownership

`resume` takes ownership of the ref before it restores anything. If another machine owns the ref and its lease hasn't run out, `resume` refuses with exit code 3 and names that machine. `--force` takes it anyway. `--force` also backs up session files that differ on this machine, instead of refusing.

### The conversation

`resume` places the agent's session files unless you pass `--no-sessions`. Files land where the agent expects them under the new path, and recorded working folders are changed to match. It prints one line per agent, such as:

```text
cd /home/bob/shop-api && claude --resume 3b5f…
```

`--launch` runs that command in place of Tidepack, after every store is closed. With no session in a known format, there is nothing to launch.

### Choose one conversation

When a workspace has several conversations, choose the one that continues:

1. List this machine's conversations with `tidepack ready --list-sessions`.
2. Hand off with the choice: `tidepack handoff devbox --agent codex --session <id>`. The printed pickup command carries it.
3. Resume with the same choice: `tidepack resume <repo> --agent codex --session <id>`.

The choice limits only what opens. Every enabled agent's history and project memory still travel, and every machine with a key can decrypt all of it.

With several known-format sessions and no choice, `--launch` refuses before it claims anything. Drop `--launch` to restore the files and choose later.

## Bringing it back

Which command you use depends on where the store is, because that is where the owner is decided.

| How you sent it | On the other machine, when you're done | Back on the first machine |
|---|---|---|
| `ssh://` to that machine | `tidepack handoff --here` | `tidepack resume <id>` |
| A remote both machines can reach: `s3://`, a shared `file://` mount, or an SSH storage host | `tidepack handoff <remote>` | The command it prints |

The first row needs nothing from your laptop. It can be asleep, behind NAT, or run no SSH server. `--here` saves the work, scans it for secrets, and releases it in the devbox's own store. It sends nothing. The laptop fetches it later over the same SSH route it used to send:

```sh
# on the devbox, after the agent finishes its turn:
tidepack handoff --here

# on the laptop, whenever it is back online:
tidepack ready devbox                     # says work is waiting, with the command below
tidepack resume 7c1e0d9a4b2f48e6a1c3d5e7f9b0a2c4 --ref main
```

- Without `--here`, the devbox still owns the work, and the laptop's `resume` is refused with exit code 3. Run `--here` there rather than `--force`. Force is for a machine that is gone for good, and anything that machine didn't save stays behind.
- `--here` refuses with `synced with …` when this machine syncs the ref with another remote. That remote decides the owner, so hand off to it by name.
- Only the changed pieces travel, in either direction.

## While you're away

- After a handoff, snapshots on the machine you left go to a separate ref such as `main@laptop-1`. Tidepack tells you once. Nothing is lost and nothing is merged. When you resume back, `main` takes the other machine's line, and the separate ref keeps yours, ready to compare.
- When `resume` replaces a registered checkout that has unsaved changes, it first saves those changes on a separate ref of the checkout's previous ref. It prints the name and puts it in the JSON field `saved_ref`. A clean checkout needs no such ref. After `resume`, the checkout follows the requested ref.
- If an agent session file changed in the last ten seconds, `handoff` warns that the agent may still be running. The snapshot holds complete lines only.

## Which agent memory travels

For Claude Code, the workspace's own project folder travels, including its `memory/`. Memory kept anywhere else doesn't, and nothing warns you:

- A custom `autoMemoryDirectory` setting, or a project folder renamed with `CLAUDE_CODE_PROJECT_DIR_NAME`.
- A workspace that is a subfolder of a larger Git repository. Claude Code files memory under the repository's root, so run `tidepack init` at that root instead.

Your user-level files stay on each machine by design: `~/.claude/CLAUDE.md`, `~/.claude/rules/`, skills, settings, and logins. So does everything in Codex outside its session files. Copy memory you need by hand after reading it.

The agent also deletes old transcripts on its own schedule. A snapshot keeps its copy until [retention](gc-and-retention.md) forgets it.

## Reviewed handoffs and recovery

To review a move before anything is sent, split it into two commands bound to one exact snapshot:

```sh
tidepack handoff devbox --prepare          # saves, scans, reads the remote; sends nothing
tidepack handoff --apply <operation-id>    # in a terminal; checks again, then sends and releases
```

**`--prepare`** shows the snapshot, what differs from the devbox's copy, the conversation that will open, the keys that can read it, the remote's version, fence, and owner, and an expiry 15 minutes away.

**`--apply`** checks the folder and session files against that snapshot again, scans again, compares the remote ref with what you reviewed, and asks once at the terminal.

- If anything you reviewed changed (files, session files, or the remote ref), `--apply` refuses with exit code 3 and releases nothing. Prepare again.
- Edits made after `--apply`'s own check are reported locally, never included without your knowledge.
- If the remote refuses the final compare-and-swap after encrypted packs were uploaded, those packs stay on the remote, because you already allowed them. The ref doesn't move.

The pickup command from a reviewed handoff also carries `--expect-snapshot`. A receiver whose ref moved in the meantime refuses with exit code 3 instead of claiming a snapshot nobody reviewed.

### When a handoff or resume stops halfway

Each side keeps a local operation record. Inspect it at any time with `tidepack operation show <id>`. Add `--refresh` to read the remote and reconcile the record:

| Last saved state | What `operation show --refresh` may do next |
|---|---|
| `Prepared`, still valid | `--apply` may go ahead after it checks again and you confirm. |
| `Sending`, remote unreachable | Stays unknown. Note the id, wait, and check again. Never retry blind. |
| `Sending`, remote unchanged or absent | Stays unknown, because one read can't rule out a delayed write. If you give up on it, prepare a fresh handoff. The old record stays open and is never pruned. |
| `Sending`, the exact released state seen | Reports the release and records it locally. Doesn't send another release. |
| `Sending`, same snapshot but a different fence or owner | Shows the observed ownership. The outcome stays unclear. |
| `Claiming`, the expected state owned here | Checks locally again before it continues with the restore and import. |
| `Restored`, import incomplete, same owner | Finishes only the remaining imports, checking for conflicts. No second claim. |
| `Aborted` | The attempt is over. Prepare again on the sender, or run `tidepack resume` again on the receiver. |
| `Released` or `Imported` | A record of the past only. Running the command again changes nothing. |

## Checkouts that cannot stand alone

A linked Git worktree keeps its Git data in the main repository. Its root `.git` is a file that points outside the checkout. Once the original machine is gone, Git in the moved copy would break. So `handoff`, `fork`, and `resume` refuse it with exit code 1 before anything is sent, claimed, or created:

```text
error: this checkout's Git metadata is outside it (.git is a file: a linked worktree, submodule or separate git dir)
hint: make a standalone clone, re-apply your changes there, and run `tidepack init` in it; nothing was sent or claimed
```

- The same refusal covers a `.git` folder that shares a common folder with another checkout, and a `.git` symlink.
- Tidepack looks only at the root `.git` entry: on disk for `handoff`, and in the recorded snapshot for `fork` and `resume`. It never runs Git or follows the link.
- `snap`, `push`, `pull`, and `restore` into the original folder still work. A linked worktree is fine to back up on the machine that holds its Git data.
- Git alternates, submodules, LFS, and sparse checkout are not inspected.

## When something goes wrong

| Message | What to do |
|---|---|
| `… is owned by …, whose lease has not run out` (exit 3) | That machine hasn't handed the work off. Run `tidepack handoff` there (`--here` if it is the SSH remote itself), then resume. `tidepack resume --force` takes over anyway, for a machine that is gone. |
| `an earlier resume (…) was closed: …` (exit 3) | The ref moved on since that attempt. Nothing was claimed. Run `tidepack resume` again to start over. |
| `the destination changed after …` (exit 3) | The folder was edited while `resume` worked. Your edits are still there. Stop the editor and run `tidepack resume` again, which saves them on a separate ref first. |
| `this checkout's Git metadata is outside it …` (exit 1) | The checkout depends on Git data in another folder or on another machine. Make a standalone clone, apply your changes there, and run `tidepack init` in it. |
| `no repository <id> under …` or `no repository matching '…' under …` | Nothing under that `--from` root is the repository you asked for. Check the full id and the URL. For `file://`, check that the other machine mounts the same path. |
| `no store on this machine matches …` | Fetch it first with the full repository id from the handoff output: `tidepack resume <repository-id> --from <url>`. |
| `this machine's identity … cannot open the store` | Add this machine's key (see [before the first handoff](#before-the-first-handoff)), copy the identity file, or unlock with the recovery key. |
| `… exists and is not empty` (choosing a folder) | Pass `--to` with an empty or new folder. |
| `existing session files differ from the imported ones` (exit 3) | Nothing was claimed or restored. Run it again with `--force` to back up the local files to `<name>.tidepack-bak-<time>` and place the snapshot's. |
