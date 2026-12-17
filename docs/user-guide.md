# Tidepack user guide

Tidepack saves your project folder and your agent's conversation after every agent turn. You can undo a bad turn, give a second agent its own copy, or move the whole task to another machine.

This page covers every command. You don't need most of them. Start with the next section.

Tidepack runs on Linux (x86_64 and arm64) and macOS (arm64). It works with Claude Code and Codex.

## Start in two minutes

1. Install Tidepack:

   ```sh
   brew install prawesh-12/tap/tidepack-cli
   ```

   No Homebrew? Use the [install script or Cargo](#install-and-update-tidepack).

2. Pick the line for your agent:

   | You use | Run this once | Then type this in the agent |
   |---|---|---|
   | Claude Code | `claude plugin install tidepack --marketplace prawesh-12/tidepack` | `/tidepack:setup` |
   | Codex | `codex plugin marketplace add prawesh-12/tidepack && codex plugin add tidepack@tidepack` | `$tidepack-setup` |
   | Another agent, such as Cursor or Aider | | Paste: `Set up Tidepack in this project by following https://github.com/prawesh-12/tidepack/blob/main/docs/agent-setup.md` |
   | No agent | | Run `tidepack init` in the project folder |

The agent runs `tidepack init` for you. It saves the first snapshot and adds a hook that saves a snapshot after every agent turn. Restart Claude Code once so it loads the hook. In Codex, type `/hooks` once and trust the Tidepack hook.

From then on:

| You want to | Type in the agent | Or run |
|---|---|---|
| Undo the agent's last turn | `/tidepack:undo` or `$tidepack-undo` | `tidepack undo` |
| Know if your work is saved | "can I close my laptop?" | `tidepack ready` |
| Move the task to another machine, after [pairing it](#move-your-work-to-another-machine) once | `/tidepack:handoff devbox` or `$tidepack-handoff` | `tidepack handoff devbox` |
| Get the newest Tidepack | | `tidepack update` |

Make a recovery key in your own terminal, not in the agent chat: `tidepack key add --recovery`. Without it, losing this machine means losing the store.

## Contents

- [What Tidepack does](#what-tidepack-does)
- [Words used on this page](#words-used-on-this-page)
- [Use Tidepack through your coding agent](#use-tidepack-through-your-coding-agent)
- [Install and update Tidepack](#install-and-update-tidepack)
- [Set up a project](#set-up-a-project)
- [Undo what an agent did](#undo-what-an-agent-did)
- [Run a second agent on its own copy](#run-a-second-agent-on-its-own-copy)
- [Move your work to another machine](#move-your-work-to-another-machine)
- [Back up without moving](#back-up-without-moving)
- [When two machines disagree](#when-two-machines-disagree)
- [Keys and access](#keys-and-access)
- [The secret scan](#the-secret-scan)
- [Keep the store healthy](#keep-the-store-healthy)
- [Use Tidepack in scripts](#use-tidepack-in-scripts)
- [Command reference](#command-reference)
- [Settings and environment variables](#settings-and-environment-variables)
- [Troubleshooting](#troubleshooting)
- [Limits](#limits)

## What Tidepack does

Tidepack saves a copy of your project folder and your agent's conversation. You can use the saved copy in three ways:

| You want to | Command | Section |
|---|---|---|
| Go back to before the agent's last turn | `tidepack undo` | [Undo what an agent did](#undo-what-an-agent-did) |
| Give a second agent its own copy of the project | `tidepack fork NAME` | [Run a second agent](#run-a-second-agent-on-its-own-copy) |
| Continue the same task and conversation on another machine | `tidepack handoff` and `tidepack resume` | [Move your work](#move-your-work-to-another-machine) |

A saved copy includes uncommitted and untracked files, the whole `.git/` folder, and the agent's conversation. That includes files that only the agent's shell commands changed, which [Claude Code's `/rewind`](https://code.claude.com/docs/en/checkpointing#limitations) leaves as they are. It never includes `.env` files or private keys. The full list is in [what moves and what stays](#what-moves-and-what-stays).

## Words used on this page

| Word | Meaning |
|---|---|
| Workspace | A project folder where you ran `tidepack init`. It holds a `.tidepack.toml` file. |
| Store | The encrypted place where Tidepack keeps snapshots. It lives outside your project, in `~/.local/share/tidepack/`. Your project folder does not grow. |
| Snapshot | One saved copy of the workspace. Each snapshot has an id such as `3fa9e1c0b2d4`. |
| Ref | A name for a line of snapshots, such as `main`. A new snapshot moves the ref forward. |
| Remote | Another place that holds a copy of the store: an SSH machine, a folder, or an S3 bucket. You give it a short name, such as `devbox`. |
| Owner | The one machine that may move a ref on a remote. A handoff passes ownership to the next machine. |
| Side ref | A ref such as `main@laptop-1`. Tidepack puts your snapshots there when another machine owns `main`. Nothing is lost. |
| Key | Access to the store. Each machine has its own key. A machine can open the store only after you add its key. |
| Hook | A setting in Claude Code or Codex that runs `tidepack snap` at the end of every agent turn. |

You can name a snapshot in four ways:

| Name | Means |
|---|---|
| `@` | The newest snapshot |
| `@-1`, `@-2` | One or two snapshots before the newest |
| `main`, `main@-1` | The newest snapshot on the ref `main`, and the one before it |
| `3fa9e1` | The snapshot whose id starts with these characters. Use 6 or more. |

## Use Tidepack through your coding agent

Tidepack connects to an agent in two ways:

| Part | What it does | How you get it |
|---|---|---|
| The hook | Saves a snapshot after every agent turn. | `tidepack init` adds it for every agent that has run on this machine. |
| The plugin | Gives the agent four skills: set up, check what is saved, undo a turn, and prepare a move. | One install command, below. No clone needed. |

### Install the plugin

Claude Code, in a terminal:

```sh
claude plugin install tidepack --marketplace prawesh-12/tidepack
```

Inside a Claude Code session, the same command is `/plugin install tidepack --marketplace prawesh-12/tidepack`.

Codex, in a terminal:

```sh
codex plugin marketplace add prawesh-12/tidepack
codex plugin add tidepack@tidepack
```

Start a new agent session after installing.

To get plugin updates, run `claude plugin marketplace update tidepack && claude plugin update tidepack@tidepack`, or `codex plugin marketplace upgrade tidepack`.

### The skills

| Claude Code | Codex | What it does | Runs when |
|---|---|---|---|
| `status` | `tidepack` | Runs `tidepack ready` and says what is saved and sent. Never says "safe to close" unless everything matches. | The agent decides, for questions such as "can I close my laptop?" |
| `/tidepack:setup` | `$tidepack-setup` | Checks that Tidepack is installed, then runs `tidepack init`. | Only when you type it |
| `/tidepack:undo` | `$tidepack-undo` | Shows what `tidepack undo` would change, asks you, then undoes. Type it again to go one more turn back. | Only when you type it |
| `/tidepack:handoff NAME` | `$tidepack-handoff` | Checks a move to another machine and gives you the commands to run. | Only when you type it |

### What the agent can and cannot do

The agent can set up Tidepack and undo work in this folder, because both stay on this machine and can be reversed. It never sends anything anywhere.

| The agent may run | You run in a terminal |
|---|---|
| `tidepack ready`, `status`, `log`, `diff`, `hooks status`, `operation show` | `tidepack handoff --apply ID` |
| `tidepack init`, through `/tidepack:setup` | `tidepack resume …` |
| `tidepack undo` or `restore`, through `/tidepack:undo`, after you say yes | `tidepack take`, `tidepack pair`, `tidepack key add` |
| | `tidepack push` and anything with `--force` or `--allow-secret` |

`tidepack handoff --apply` asks you to type `y` at the terminal. Piped input never counts as a yes, so an agent cannot confirm a send for you.

`/tidepack:undo` puts the files back. It does not rewind the conversation: the agent still remembers what it did, so tell it what you undid.

### Check the hook

End one agent turn, then run:

```sh
tidepack hooks status
```

You see a line such as `claude: last turn 21:02 saved snapshot 3fa9e1c0b2d4 (140 ms)`. If you see nothing, restart Claude Code, or trust the hook with `/hooks` in Codex.

The hook goes into the project's `.claude/settings.local.json` (personal, not shared with your team) or `.codex/hooks.json`. To put it somewhere else:

```sh
tidepack hooks install claude --shared   # .claude/settings.json, shared with the team
tidepack hooks install claude --user     # every project on this machine
tidepack hooks install codex --user      # $CODEX_HOME/hooks.json
tidepack hooks uninstall claude          # remove only Tidepack's hook
```

### Set up any other agent

Agents such as Cursor or Aider have no Tidepack plugin. Paste this into the agent:

```text
Set up Tidepack in this project by following https://github.com/prawesh-12/tidepack/blob/main/docs/agent-setup.md
```

The agent runs `tidepack init` and adds the rules from [agent setup](agent-setup.md#rules-to-add) to a file it reads, such as `AGENTS.md`.

## Install and update Tidepack

Install Tidepack on every machine that you use. Pick one way:

```sh
brew install prawesh-12/tap/tidepack-cli      # macOS or Linux, with Homebrew
cargo install tidepack-cli --locked           # Intel Mac, or any machine with Rust
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/prawesh-12/tidepack/releases/latest/download/tidepack-cli-installer.sh | sh   # Linux, install script
```

To check a release archive yourself before you install it, follow [install](install.md).

Check the install:

```sh
tidepack --version
tidepack doctor
```

`doctor` prints one line per check, marked `ok`, `warn`, or `fail`, with a hint for each problem. It checks free space, file systems, file cloning support, key file permissions, a recovery key, `ssh`, and which agents are installed.

### Update

```sh
tidepack update            # updates through Homebrew or Cargo, whichever installed it
tidepack update --check    # says what it would run, and changes nothing
```

`update` runs `brew upgrade prawesh-12/tap/tidepack-cli` or `cargo install tidepack-cli --locked`. Tidepack never downloads a binary itself. If you used the install script or a release archive, `update` stops with reason `not_updatable`. Run the script again, or download and check the new archive as described in [install](install.md).

Update every machine you hand work between. Two machines with incompatible versions refuse to sync and tell you which one to upgrade.

### Optional: a short alias

`tidepack shell-init` prints a line that defines `tp` as `tidepack`, if `tp` is still free. Add it to your shell startup file:

```sh
eval "$(tidepack shell-init)"          # bash or zsh
tidepack shell-init fish | source      # fish
```

## Set up a project

`/tidepack:setup` does this for you. To do it yourself, run `init` once in each project folder, at the Git repository root:

```sh
cd ~/code/shop-api
tidepack init
```

```text
initialized workspace 'shop-api' (repository 37b9e00349dfef7a42186bf327243b81, encrypted)
saved the first snapshot 9e2624b691b3 (1834 files, 48.2 MB stored)
claude: snapshot after every turn (.claude/settings.local.json); restart Claude Code to load it
next: work as usual. `tidepack undo` undoes the last agent turn
tip: make a recovery key in case this machine is lost: tidepack key add --recovery
```

`init` does four things:

1. It makes the encrypted store in `~/.local/share/tidepack/<id>/`.
2. It writes `.tidepack.toml` in the project. The file holds no secrets. You can commit it or not.
3. It adds the snapshot hook for each agent that has run on this machine: Claude Code if `~/.claude` exists, Codex if `~/.codex` exists. Add `--no-hooks` to skip this.
4. It saves the first snapshot, `initial snapshot`. The agent's first turn can then be undone.

The first `init` on a machine also makes this machine's key, `~/.config/tidepack/identity.txt`. Keep it private.

Make a recovery key now, in your own terminal. If you lose this machine and have no recovery key, you lose the store.

```sh
tidepack key add --recovery
```

The key is printed once. Put it in a password manager. Don't make it inside the agent chat: chat transcripts are saved in snapshots.

To give the workspace another display name, use `tidepack init --name NAME`.

Running `init` again is safe. In an existing workspace it adds only what is missing, such as the hook for an agent you started using later.

### Capture ignored folders

A snapshot holds every file that Git tracks or that is untracked, plus `.git/`. Git-ignored folders are left out. To capture some of them, such as `node_modules`, list them in `.tidepack.toml`:

```toml
[include]
ignored = ["node_modules", "target", ".venv"]
```

Capturing build folders makes a restore or a resume ready to run without a rebuild. It also makes each snapshot slower when large files in them change.

To see what a snapshot leaves out and why:

```sh
tidepack snap --show-excluded
```

## Undo what an agent did

### Take snapshots

Take a snapshot yourself at any time:

```sh
tidepack snap -m "before the refactor"
```

```text
snapshot 3fa9e1c0b2d4 (1834 files read, 48.2 MB new)
```

If nothing changed since the last snapshot, `snap` makes no new one. Add `--allow-empty` to make one anyway.

With the [hook](#use-tidepack-through-your-coding-agent) installed, a snapshot is taken after every agent turn. `init` already saved the first one. Its message names the agent and the session, such as `turn end (claude, session 3b5f9abc)`.

### See what changed

```sh
tidepack status              # what changed since the newest snapshot
tidepack diff                # the same, as one line per path
tidepack diff @-1 @          # what the last turn changed
tidepack diff @-1 @ --stat   # only the counts
```

Each line starts with `A` (added), `M` (changed), or `D` (deleted). Add `--mtime` to also list files whose only change is their modification time.

### List and inspect snapshots

```sh
tidepack log                 # the newest 20 snapshots
tidepack log -n 50           # the newest 50
tidepack log --all-refs      # also forks and side refs
tidepack show @-1            # details of one snapshot
```

```text
c319757bfddd    2m ago  laptop  hook   turn end (claude, session 3b5f9abc)
6a6d476fa684   10m ago  laptop  snap   before the agent
```

The columns are the snapshot id, its age, the machine that took it, what took it (`hook` for an agent turn, `snap` for a command), and the message.

### Go back

`undo` goes back one saved state. Preview first, then undo:

```sh
tidepack undo --dry-run
tidepack undo
```

```text
going back to 6a6d476fa684 (12m ago, "turn end (claude, session 3b5f9abc)")
saved the folder as 91c04d7e22aa; undo this restore with `tidepack restore 91c04d7e22aa`
restored 6a6d476fa684: 3 files written, 0 fixed, 2 deleted
```

What `undo` goes back to:

| The folder | `undo` goes back to |
|---|---|
| Has changes that aren't saved yet | The newest snapshot |
| Matches the newest snapshot | The nearest earlier snapshot with different files, which is the state before the last turn that changed files |
| Was put back by `undo` a moment ago | One more state back |

The `saved` id in the output holds the folder as it was before the undo. `tidepack restore <id>` brings it back.

To go to a snapshot you choose, find it with `tidepack log`, then:

```sh
tidepack restore 3fa9e1 --dry-run
tidepack restore 3fa9e1
```

After a restore, the folder is saved again as the newest snapshot, `restored <id>`. The next turn builds on it.

- A restore also puts `.git/` back as it was, including your branch and staged changes.
- A restore does not rewind the agent's conversation. Tell the agent what you undid.
- A restore never deletes files that snapshots leave out, such as `.env`. If one must go because its folder goes, the restore stops and lists it. `restore --force` deletes it. `undo` never uses `--force`.

## Run a second agent on its own copy

`fork` makes a second folder from a snapshot. A second agent works there without touching the first agent's files.

```sh
cd ~/code/shop-api
tidepack fork try-redis
```

```text
fork 'try-redis' at /home/you/code/shop-api-try-redis (reflinked 1812 files, copied 0, from store 0)
snapshots taken inside it go to fork/try-redis; the original stays on main
```

- By default the fork is `../<project>-<name>`. Choose another folder with `--to DIR`.
- To fork an older state, name the snapshot: `tidepack fork try-redis @-3`.
- Start the second agent in the new folder. `snap`, `log`, and `restore` there use the ref `fork/try-redis`.
- See the fork's snapshots from the original folder with `tidepack log --all-refs` or `tidepack show fork/try-redis`.
- To bring changes back, use Git in both folders. Tidepack does not merge.
- When you are done, delete the folder. The snapshots stay until [cleanup](#clean-up-old-snapshots) removes them.

On btrfs, bcachefs, and XFS with `reflink=1`, the fork shares disk space with the original until a file changes. On ext4 and other file systems, Tidepack copies the files. `tidepack doctor` says which applies to you.

`fork` refuses a linked Git worktree. See [checkouts that cannot stand alone](#a-linked-worktree-is-refused).

## Move your work to another machine

A handoff saves the workspace, sends it, and gives up ownership in one command. A resume on the other machine fetches it, restores the folder, and places the agent's conversation so you can continue it.

### Choose a route

| Your situation | Route | Section |
|---|---|---|
| You can `ssh` from this machine to the other machine | SSH | [Over SSH](#over-ssh) |
| The machines can't reach each other, but both can reach an S3 bucket | Bucket | [Through a bucket](#through-a-bucket) |
| Both machines mount the same folder, such as a network drive | Shared folder | [Through a shared folder](#through-a-shared-folder) |

### What moves and what stays

| Moves with you | Stays on each machine |
|---|---|
| Every file in the folder, including uncommitted and untracked files | `.env` and `.env.*` files, `*.pem`, `*.key`, `id_rsa*` and other private keys, `.netrc`, `.pgpass` |
| `.git/`, with branches, history, and staged changes | Agent logins, user settings, and your toolchain |
| The agent's conversation, with its paths changed for the new folder | Running processes, open ports, and databases |
| Claude Code memory in the project's own folder | Claude Code memory kept anywhere else, and Codex data outside its session files |
| Ignored folders listed under `[include] ignored` | Other ignored folders |

Copy `.env` files to the other machine yourself.

### Over SSH

Check these points before the first handoff:

- `ssh devbox` works from this machine without a password prompt. Tidepack runs `ssh` in batch mode, so it never stops to ask.
- You have connected once by hand and accepted the host key.
- Tidepack is installed on the devbox. Tidepack finds it on the `PATH` or in the usual install folders (`~/.cargo/bin`, `~/.local/bin`, Homebrew, `/usr/local/bin`). If it is somewhere else, add `--remote-bin /path/to/tidepack` to `pair` or `remote add`.
- The devbox's shell startup files print nothing for non-interactive shells. Extra text breaks the connection.

`devbox` is used twice below. It is the SSH host name and also the remote name. They can differ: `tidepack pair gpu --ssh me@10.0.0.5:2222` makes a remote called `gpu`.

1. On the laptop, in the workspace, set up the route. Do this once:

   ```sh
   tidepack pair devbox --ssh devbox
   ```

   `pair` connects to the devbox, gets its key, and asks you to confirm. It then adds the devbox's key to the store and adds a remote called `devbox`. Read the warning at the prompt: the devbox can then read every snapshot, including past conversations.

2. When you want to move, hand off:

   ```sh
   tidepack handoff devbox
   ```

   ```text
   handed off 'shop-api' to devbox (snapshot 14c5d2a0dc3a, 106.0 KB sent)
   on devbox run:
       tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main
   ```

   You can close the laptop as soon as this command finishes.

3. On the devbox, run the printed command. Add `--launch` to open the conversation too:

   ```sh
   tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main --launch
   ```

   Without `--launch`, `resume` prints the command that continues the conversation, such as `cd /home/you/shop-api && claude --resume 3b5f…`.

`resume` restores into the folder that the snapshot recorded, if that folder is empty or missing. Use `--to DIR` to choose another folder.

### Come back to the laptop over SSH

The devbox does not need to reach your laptop.

1. On the devbox, after the agent finishes its turn:

   ```sh
   tidepack handoff --here
   ```

   `--here` saves the work and releases it in the devbox's own store. It sends nothing.

2. On the laptop, whenever it is back online:

   ```sh
   tidepack ready devbox      # says work is waiting and prints the resume command
   tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main
   ```

If you skip `handoff --here`, the devbox still owns the work and the laptop's `resume` is refused with exit code 3. Don't use `--force` for this. It is for a machine that is gone for good.

### Through a bucket

1. On both machines, give Tidepack access to the bucket. Tidepack uses what the AWS CLI uses (`aws configure`, `aws login`, `aws sso login`), an EC2 instance role, or `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`. It finds the bucket's region itself. For services other than AWS, such as Cloudflare R2, also set `AWS_ENDPOINT`.

2. On the other machine, print its key:

   ```sh
   tidepack key show
   ```

3. On this machine, in the workspace, add that key and the bucket:

   ```sh
   tidepack key add age1pq1…                          # the whole output of key show
   tidepack remote add bucket s3://my-bucket/shop-api
   ```

   A bucket folder holds one project, so give each project its own, such as `s3://my-bucket/shop-api` and `s3://my-bucket/web-app`.

4. Hand off:

   ```sh
   tidepack handoff bucket
   ```

5. On the other machine, run the printed command. It includes `--from s3://…`:

   ```sh
   tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main --from s3://my-bucket/shop-api
   ```

To come back, run `tidepack handoff bucket` on the other machine, then the command it prints on this machine.

Harden the bucket with versioning and Object Lock, so stolen credentials can't delete your history. `tidepack doctor --remote bucket` prints the commands that check both settings. The [remotes guide](guides/remotes.md#bucket-remotes-s3) has an access policy example.

For a local MinIO server over plain HTTP, set `AWS_ENDPOINT=http://127.0.0.1:9000` and `TIDEPACK_ALLOW_HTTP=1`. Tidepack refuses plain HTTP to any other address.

### Through a shared folder

This works like a bucket, with a `file://` URL:

```sh
tidepack key add age1pq1…                     # the other machine's key show output
tidepack remote add shared file:///mnt/shared/tidepack
tidepack handoff shared
```

The printed `resume` command assumes the other machine mounts the folder at the same path. If it does not, change only the `--from` URL.

### Check before you move

| Question | Command |
|---|---|
| Is everything saved, and does the other machine have it? | `tidepack ready devbox` |
| What is saved here, without connecting anywhere? | `tidepack ready` |
| Which agent conversations are in this workspace? | `tidepack ready --list-sessions` |

`ready` changes nothing. Its last line says what to do next:

```text
workspace  shop-api  (ref main, git: standalone)
saved      snapshot 3fa9e1c0b2d4, 2 files changed since
sessions   1 session file newer than that snapshot
remote     devbox: matches 3fa9e1c0b2d4 (fence 6, owned by this machine), checked 21:14:05
next       review the 2 local changes; the remote has the snapshot, not these edits
```

The `remote` line says `matches`, `no copy yet`, `behind`, `ahead`, `diverged`, or `unknown`. Close the laptop only when it says `matches` and the `saved` line reports no changes.

### Review a handoff before it sends

Split the handoff in two when you want to see exactly what will go:

```sh
tidepack handoff devbox --prepare       # takes a snapshot, scans it, reads the remote; sends nothing
tidepack handoff --apply OPERATION_ID   # re-checks everything, asks for y, then sends
```

`--prepare` shows the snapshot, what differs from the devbox's copy, the conversation that will open, which keys can read the data, and an expiry time 15 minutes away. `--apply` refuses with exit code 3 if anything changed since you prepared. Prepare again in that case.

If a handoff or resume stops halfway, for example because the network dropped, don't run it again blind. Check where it stopped:

```sh
tidepack operation show OPERATION_ID --refresh
```

The [handoff guide](guides/handoff.md#reviewed-handoffs-and-recovery) explains each result.

### Choose one conversation

When a workspace has several conversations, choose the one that opens on the other machine:

```sh
tidepack ready --list-sessions                              # lists agents and session ids
tidepack handoff devbox --agent claude --session 3b5f9abc…  # on this machine
tidepack resume REPO_ID --agent claude --session 3b5f9abc…  # on the other machine
```

This chooses only what opens. Every conversation in the workspace still travels, and every machine with a key can read all of them.

With several conversations and no choice, `resume --launch` refuses before it changes anything. Drop `--launch` to restore the files and choose later.

### What happens to the machine you left

After a handoff, snapshots on the old machine go to a side ref such as `main@laptop-1`. Tidepack warns you once:

```text
warning: this workspace was handed off; saved as main@laptop-1
```

Nothing is overwritten. When you resume back, `main` takes the other machine's work, and the side ref keeps yours. Compare the two with `tidepack diff main@laptop-1 main`.

If `resume` must replace a folder with unsaved changes, it first saves them on a side ref and prints its name.

## Back up without moving

A remote also works as a plain backup. `push` sends snapshots, and `pull` fetches them. Neither one changes ownership.

```sh
tidepack remote add backup file:///mnt/backup/tidepack
tidepack push                        # the remote name can be left out when there is only one
tidepack push backup --ref fork/try-redis
tidepack pull backup                 # fetches snapshots; the folder is not changed
tidepack restore main                # puts the fetched snapshot in the folder
```

- A second push sends only what changed.
- An interrupted push continues where it stopped when you run it again.
- `push` refuses with "pull first" (exit code 3) when the remote has snapshots that this machine lacks.
- `push` scans for secrets first. See [the secret scan](#the-secret-scan).

Manage remotes:

```sh
tidepack remote list
tidepack remote remove backup        # deletes nothing on the remote
```

Remote URL forms:

| URL | Where the data goes |
|---|---|
| `ssh://devbox` | The devbox's own Tidepack store |
| `ssh://me@devbox:2222/srv/tidepack` | A chosen folder on the devbox. `/~/stores` means `stores` in your home folder there. |
| `file:///mnt/backup/tidepack` | A folder on this machine, such as a mounted disk |
| `s3://my-bucket/shop-api` | An S3-compatible bucket and a folder in it, one per project |

The scp form `devbox:/srv/x` is not accepted. Write `ssh://devbox/srv/x`.

To use another SSH command, set `TIDEPACK_SSH_COMMAND`, for example `TIDEPACK_SSH_COMMAND="ssh -i ~/.ssh/storage_key" tidepack push nas`.

## When two machines disagree

Tidepack never merges. When two machines both saved work, one line stays on `main` and the other goes to a side ref.

See who owns what on a remote:

```sh
tidepack refs devbox
```

```text
main            3fa9e1c0b2d4  version 7  fence 2  owned by devbox until 2026-12-12 14:55:52 UTC
main@laptop-1   91c04d7e22aa  version 2  fence 0  no owner
```

Without a remote name, `tidepack refs` lists this store's own refs.

To sort out a conflict:

1. Fetch the owner's work: `tidepack pull`.
2. Compare the two lines: `tidepack diff main@laptop-1 main`.
3. Pick one:
   - Keep the owner's work: `tidepack restore main`.
   - Keep yours: `tidepack restore main@laptop-1`, then copy across what you need.
   - Make this machine the owner again: `tidepack take`, then `tidepack pull`.

`take` works when nobody owns the ref, when the owner has not pushed for 7 days, or when this machine already owns it. `tidepack take --force` takes it from a live owner. Use `--force` only for a machine that is gone.

Delete a side ref you no longer need:

```sh
tidepack refs delete main@laptop-1
```

The [two machines guide](guides/two-machines.md) explains ownership in depth.

## Keys and access

Every machine that opens the store needs a key in it. A recovery key or a passphrase lets you in when no machine is left.

```sh
tidepack key show                    # this machine's public key, to give to another machine
tidepack key add age1pq1…            # let another machine's key open the store
tidepack key add --recovery          # make a recovery key, shown once
tidepack key add --passphrase        # make a passphrase, shown once
echo "my words" | tidepack key add --passphrase-stdin   # use your own passphrase
tidepack key list                    # the keys that can open the store
tidepack key remove 24e87e7f258b3289 # remove one key
```

A key you add reaches remotes on the next push or handoff.

Adding a key gives that machine every snapshot already sent and every snapshot sent later, including past conversations.

### Open the store with a recovery key

Put the recovery key or passphrase on one line in a private file outside the project:

```sh
umask 077
printf '%s\n' 'YOUR-RECOVERY-KEY' > ~/tidepack-recovery.txt
```

Then pass the file with `--unlock-file`:

```sh
tidepack --unlock-file ~/tidepack-recovery.txt resume REPO_ID --from URL --to ~/code/shop-api
tidepack --unlock-file ~/tidepack-recovery.txt key add "$(tidepack key show)"
```

The second command adds the new machine's key, so you no longer need the recovery file there. Delete the file after use.

### Take access away

`tidepack key remove` stops a key from opening new data. It does not take back data the machine already has. To shut out a machine that already had access, rewrite the history under a new master key:

```sh
tidepack rekey                       # keeps this machine's key and the recipients in .tidepack.toml
tidepack rekey --keep age1pq1…       # keeps only the keys you list, plus this machine's
```

`rekey` asks before it changes anything. It then sends the new history to every remote and prints the command that deletes the old copy from each remote. A copy taken before the rekey stays readable to whoever has it. The [rekey guide](guides/rekey.md) covers S3 destinations and `--upgrade-ids`.

## The secret scan

Before `push` or `handoff` sends anything, Tidepack scans files and conversations for credentials such as API keys, private keys, and passwords in URLs. If it finds one, it sends nothing and exits with code 5:

```text
error: push blocked: 1 possible secret in files about to leave this machine
  cfg.txt:1  aws-access-key-id  AKIA… (20 chars)
hint: remove them and snap again, or allow with --allow-secret 'cfg.txt' (…)
```

What to do:

1. Remove the secret from the file, run `tidepack snap`, and send again. This is the right fix in most cases.
2. If the finding is a false alarm, allow it for one send: `tidepack push --allow-secret 'cfg.txt'`. A path glob allows every finding at that path. A fingerprint from the `--json` output allows only that one finding.
3. To allow a path for good, add it to `.tidepack.toml`:

   ```toml
   [secrets]
   allow = ["tests/fixtures/*"]
   ```

The scan runs only when data leaves the machine. Local snapshots keep the file as it is.

## Keep the store healthy

### Check for damage

```sh
tidepack verify              # quick: index, refs, every tree
tidepack verify --read-data  # also re-reads every byte
```

`verify` exits 0 when all is well and 4 when something is damaged. Lines that say `orphan_pack` or `stale_tmp` are harmless leftovers from an interrupted command.

If `meta.db`, the store's index, is damaged, rebuild it from the data files:

```sh
tidepack verify --rebuild-index
```

The old index is kept. Copy the whole store folder before you repair anything. The [check and repair guide](guides/check-and-repair.md) lists each report and its fix.

### Clean up old snapshots

Hooks make many snapshots. `gc` forgets old ones and frees space:

```sh
tidepack gc --dry-run        # show what would happen
tidepack gc                  # this machine's store
tidepack gc --remote devbox  # a remote, from here
tidepack gc --all-remotes    # every remote
```

By default `gc` keeps, for each ref, the newest 50 snapshots, the newest one in each of the last 48 hours, and the newest one in each of the last 30 days. Change this in `.tidepack.toml`:

```toml
[retention]
keep_last = 50
keep_hourly = 48
keep_daily = 30
```

`gc` waits 24 hours before it deletes data, so a push in progress never loses what it needs. The first run usually reports packs `waiting for the grace period`. Run it again after that time. Use `--grace 7d` to wait longer. Use `--no-repack` to skip rewriting part-used data files.

A remote can't clean itself, because it has no key. Run `gc --remote` from a machine that can open the store. `tidepack doctor` warns when a remote has not been cleaned for 30 days.

### Lock down a storage server

A machine that only stores data never needs your key. In its `~/.ssh/authorized_keys`, limit your SSH key to Tidepack:

```text
restrict,command="tidepack serve --stdio --root /srv/tidepack" ssh-ed25519 AAAA… laptop
```

Add `--read-only` for a key that may only pull. The [storage box guide](guides/storage-box.md) has the details.

## Use Tidepack in scripts

Every command accepts `--json` and then prints exactly one JSON object on stdout. Logs and progress go to stderr. Add `--no-progress` to turn progress off, `-q` for errors only, or `-v`, `-vv`, `-vvv` for more logs.

```sh
tidepack ready devbox --json
```

```json
{
  "state": "changes_pending",
  "blockers": [{ "reason": "local_changes" }, { "reason": "remote_behind" }],
  "next_action": "review_local_changes"
}
```

When a command fails, the object is `{"error": {…}}` with a fixed `kind` and `reason`. Match on those. The `message` and `hint` wording can change.

| Exit code | Meaning |
|---|---|
| 0 | Success, including "nothing changed" |
| 1 | Error. stderr says what failed (`error:`) and what to do (`hint:`). |
| 2 | Usage error, such as a wrong option |
| 3 | Conflict. A ref moved, another machine owns the work, or the remote is ahead. |
| 4 | Corruption or tampering, in the store or from a remote |
| 5 | Blocked by the secret scan |
| 6 | The store is busy. Another Tidepack command held the lock for 30 seconds. |

Rules for an agent or script:

- Retry only `store_busy` and `connection_lost`, a few times, with a pause.
- After `outcome_unknown`, run `tidepack operation show ID --refresh`. Never send again blind.
- Stop and ask a person for `needs_terminal`, `owned_elsewhere`, `remote_untrusted`, `store_corrupt`, and exit code 5.

Use `-C DIR` to run any command as if you started it in `DIR`. The full JSON contract is in [CLI exit codes and JSON output](formats/cli-exit-codes.md).

## Command reference

Every command also accepts the global options in the first table. `tidepack COMMAND --help` prints the same information.

### Global options

| Option | What it does |
|---|---|
| `-C DIR` | Run as if started in `DIR` |
| `--unlock-file FILE` | Open the store with a recovery key or passphrase from a private file |
| `--json` | Print exactly one JSON object on stdout |
| `-q`, `--quiet` | Print only errors |
| `-v`, `-vv`, `-vvv` | More log output on stderr |
| `--no-progress` | Never draw progress on stderr |
| `-h`, `--help` | Print help |
| `-V`, `--version` | Print the version |

### Workspace and snapshots

| Command | What it does | Options |
|---|---|---|
| `init` | Makes this folder a workspace, adds the agent hooks, and saves the first snapshot. Safe to run again: in a workspace it only adds what is missing. | `--name NAME` sets the display name. `--recipient KEY` also lets another key open the store, and can be repeated. Both apply to a new workspace only. `--no-hooks` skips the agent hooks. |
| `snap` | Takes a snapshot now | `-m MESSAGE` records a message. `--allow-empty` snapshots even with no changes. `--show-excluded` lists what was left out and why. `--hook claude\|codex` is for agent hooks only. |
| `status` | Lists what changed since the newest snapshot | |
| `diff [A] [B]` | Lists what changed between two snapshots, or between `A` (default `@`) and the folder | `--stat` prints only counts. `--mtime` also lists files whose only change is their modification time. |
| `log` | Lists snapshots, newest first | `-n COUNT` (default 20). `--all-refs` includes forks and side refs. |
| `show [SNAP]` | Shows one snapshot's details (default `@`) | |
| `undo` | Goes back one saved state: the last turn, or unsaved changes. Run again to go further back. | `--dry-run` shows the changes only. |
| `restore SNAP` | Saves the folder, puts it back as the snapshot recorded it, then saves it again as the newest snapshot | `--dry-run` shows the changes only. `--force` deletes untracked files that must go. `--durable` flushes every write to disk. |
| `fork NAME [SNAP]` | Makes a second folder on the ref `fork/NAME` | `--to DIR` chooses the folder. |

### Moving and syncing

| Command | What it does | Options |
|---|---|---|
| `handoff [REMOTE]` | Snapshots, pushes, and gives up ownership | `--here` releases in this machine's own store and sends nothing. `--prepare` prepares a reviewed handoff. `--apply ID` sends a prepared one. `--agent` with `--session` chooses the conversation. `--ref REF`, `-m MESSAGE`, `--allow-secret GLOB`. |
| `resume [WORKSPACE]` | Fetches, claims, restores, and places the conversation | `--from URL` fetches from a remote URL. `--to DIR` chooses the folder. `--ref REF` (default `main`). `--launch` starts the agent. `--no-sessions` restores files only. `--agent` with `--session` chooses the conversation. `--force` claims from a live owner and backs up differing session files. `--expect-snapshot ID` refuses any other snapshot. |
| `ready [REMOTE]` | Shows what is saved, sent, and only here. Changes nothing. | `--ref REF`. `--list-sessions` lists conversations. `--cursor C` continues that list. |
| `push [REMOTE]` | Sends a ref's snapshots | `--ref REF`. `--allow-secret GLOB_OR_FINGERPRINT`. |
| `pull [REMOTE]` | Fetches a ref's snapshots. The folder is not changed. | `--ref REF` |
| `take [REMOTE]` | Makes this machine the owner of a ref | `--ref REF`. `--force` takes it from a live owner. |
| `refs [REMOTE]` | Lists refs and their owners | `refs delete NAME` removes a ref from this store. |
| `pair NAME --ssh HOST` | Gets an SSH machine's key over SSH, adds it, and adds a remote | `--remote-bin PATH`. `--expect-recipient KEY` for runs without a terminal. `--show-full-recipient`. |
| `remote add NAME URL` | Adds a remote | `--remote-bin PATH` for `ssh://` |
| `remote list` | Lists remotes | |
| `remote remove NAME` | Removes a remote. Deletes nothing on it. | |
| `operation show ID` | Shows where a handoff or resume stopped | `--refresh` reads the remote to update the record. |
| `serve` | Serves this machine's store over stdin and stdout. `ssh` runs it for you. | `--stdio`. `--root PATH`. `--read-only` refuses every write. |

### Keys

| Command | What it does | Options |
|---|---|---|
| `key show` | Prints this machine's public key, and makes one if there is none | `--existing-only` fails instead of making one. |
| `key add KEY` | Lets another key open the store | `--recovery` makes a recovery key. `--passphrase` makes a passphrase. `--passphrase-stdin` reads yours. |
| `key list` | Lists the keys that can open the store | |
| `key remove ID` | Removes a key. Does not take back data already read. | |
| `rekey` | Rewrites the kept history under a new master key | `--keep KEY` keeps only the listed keys, and can be repeated. `--destination NAME=URL` sets a new S3 location. `--upgrade-ids` converts an old store to the current id format. |

### Agents and maintenance

| Command | What it does | Options |
|---|---|---|
| `hooks install AGENT` | Adds the snapshot hook for `claude` or `codex` | `--shared` uses `.claude/settings.json`. `--user` uses the agent's user settings. |
| `hooks uninstall AGENT` | Removes only Tidepack's hook | `--shared`, `--user` |
| `hooks status` | Shows where the hook is installed and what it did last | |
| `doctor` | Checks this machine's setup | `--remote NAME` also checks an S3 bucket's protection settings. |
| `verify` | Checks the store for damage. Exits 4 on damage. | `--read-data` re-reads every byte. `--rebuild-index` rebuilds `meta.db` first. |
| `gc` | Deletes data that nothing needs | `--dry-run`. `--remote NAME`. `--all-remotes`. `--grace 24h` (at least `1h`). `--no-repack`. `--delete-repo ID` removes an old repository from a remote. |
| `shell-init [SHELL]` | Prints a line that defines the alias `tp` | `bash`, `zsh`, or `fish` |
| `update` | Updates Tidepack through Homebrew or Cargo | `--check` says what it would run, and changes nothing. |

## Settings and environment variables

### `.tidepack.toml`

`init` writes the `[workspace]`, `[include]`, `[exclude]`, and `[encryption]` sections. Every other section below is optional. Unknown keys are an error, so a typo never does nothing quietly.

```toml
[workspace]
id = "3f2a…"              # written by init; never edit
name = "shop-api"         # display name

[include]
ignored = ["node_modules", "target"]   # ignored folders to capture anyway

[exclude]
paths = ["data/*.sqlite"]               # extra paths to leave out

[agents]
claude = true             # capture Claude Code conversations
codex = true              # capture Codex conversations

[encryption]
recipients = []           # extra keys that may open the store

[compression]
never = []                # paths never compressed

[remotes.devbox]
url = "ssh://me@devbox"
remote_bin = "tidepack"   # optional, ssh only

[retention]
keep_last = 50
keep_hourly = 48
keep_daily = 30

[secrets]
allow = []                # paths the secret scan lets through
```

The full specification is in [workspace config](formats/workspace-config.md).

### Environment variables

| Variable | Default | What it sets |
|---|---|---|
| `TIDEPACK_HOME` | `~/.local/share/tidepack` | Where stores live. Keep it on a local disk. |
| `TIDEPACK_CONFIG_DIR` | `~/.config/tidepack` | This machine's key (`identity.txt`) and its id (`machine.toml`) |
| `TIDEPACK_STATE_DIR` | `~/.local/state/tidepack` | The hook log (`hook.log`), handoff, pairing, and undo records |
| `TIDEPACK_SSH_COMMAND` | `ssh` | The SSH command, as with Git's `GIT_SSH_COMMAND` |
| `TIDEPACK_ALLOW_HTTP` | not set | Set to `1` to allow plain HTTP to a local S3 server |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_PROFILE`, `AWS_REGION`, `AWS_ENDPOINT` | the AWS CLI's settings, then the EC2 instance role; the region is asked of S3 | Bucket access. See [credentials](guides/remotes.md#credentials). Tidepack never reads credentials from `.tidepack.toml`. |
| `CLAUDE_CONFIG_DIR` | `~/.claude` | Where Claude Code keeps conversations and settings |
| `CODEX_HOME` | `~/.codex` | Where Codex keeps conversations and settings |

The defaults also follow `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, and `XDG_STATE_HOME` when they are set.

## Troubleshooting

| You see | Do this |
|---|---|
| `not a Tidepack workspace (no .tidepack.toml here or above)` | Run `tidepack init` in the project folder, or `cd` into it. |
| `… names repository …, whose store isn't on this machine` | The `.tidepack.toml` came with a clone. Run `tidepack resume` to get its snapshots, or move the file away and run `tidepack init`. |
| `tidepack update` says the copy `was not installed with Homebrew or Cargo` | It came from the install script or a release archive. Run the script again, download the new archive, or switch to `brew install prawesh-12/tap/tidepack-cli`. |
| The hook takes no snapshots | Run `tidepack hooks status`. Restart Claude Code after installing. In Codex, trust the hook with `/hooks`. Read `~/.local/state/tidepack/hook.log`. |
| `tidepack: snapshot skipped (see …)` after an agent turn | The store was busy or an error happened. The log file named in the message says which. The next turn tries again. |
| `could not connect to devbox over ssh` | Run `ssh devbox` by hand and fix what it reports. |
| `tidepack is not installed on devbox` | Install it there. If it is installed somewhere unusual, pass `--remote-bin /path/to/tidepack`. |
| `something on devbox prints text on login` | Make the devbox's shell startup files print nothing for non-interactive shells. |
| `this machine's identity … cannot open the store` | This machine's key was never added. On it, run `tidepack key show`. On a machine that can open the store, run `tidepack key add` with that output, then `tidepack push`. Or use `--unlock-file` with the recovery key. |
| `… is owned by …, whose lease has not run out` (exit 3) | The other machine still owns the work. Run `tidepack handoff` there (`--here` if it is the SSH machine itself). Use `--force` only for a machine that is gone. |
| `warning: this workspace was handed off; saved as main@…` | This machine no longer owns the work, so its snapshots go to a side ref. Run `tidepack resume` to take the work back, or ignore the warning. |
| `push blocked: … possible secret` (exit 5) | Remove the secret and snap again. See [the secret scan](#the-secret-scan). |
| `pull first` (exit 3) | The remote has newer snapshots. Run `tidepack pull`, then decide with `tidepack diff`. |
| `no store on this machine matches …` | Add `--from URL` with the full repository id from the handoff output. |
| `… exists and is not empty` | Add `--to` with an empty or new folder. |
| `existing session files differ from the imported ones` (exit 3) | Nothing changed yet. Run `resume` again with `--force` to back up the local conversation files and place the incoming ones. |
| Exit code 6, error reason `store_busy` | Another Tidepack command holds the store. Wait for it to finish and try again. |
| `the remote's ref … was tampered with` or `was rolled back` (exit 4) | Stop using that remote. Nothing from it was kept. |
| `--launch is ambiguous: this snapshot has sessions for …` | Several conversations travelled. Add `--agent` and `--session`, or drop `--launch`. |

### A linked worktree is refused

`handoff`, `fork`, and `resume` refuse a folder made with `git worktree add`, because its Git data lives in another folder. The same applies to submodules and separate Git folders. Make a standalone clone, apply your changes there, and run `tidepack init` in it. Plain `snap` and `restore` still work in a linked worktree.

## Limits

- Tidepack does not capture running processes, open ports, or databases.
- Tidepack does not merge work from two machines. It keeps both lines and you choose.
- Every machine whose key you add can read the whole saved history, including every conversation.
- A remote can delete your data. Tidepack detects tampering and rollback, but it can't bring deleted data back. Keep a versioned bucket or a second remote.
- If Tidepack does not recognize a conversation file's format, it copies the file unchanged and prints a warning.
- Snapshots are slow when large binary files change. A changed 100 MB file took 9.5 seconds on a laptop.
- There is no Windows build.

## More detail

| Topic | Page |
|---|---|
| Handoff, in depth | [Handoff](guides/handoff.md) |
| Ownership and side refs | [Two machines, one workspace](guides/two-machines.md) |
| Remote types and S3 | [Remotes](guides/remotes.md) |
| Agent plugins | [Claude Code and Codex](guides/claude-code-and-codex.md) |
| Hook internals | [Agent hooks](guides/agent-hooks.md) |
| How it works | [Architecture](architecture.md) |
| What is protected, and from whom | [Security](security.md) |
