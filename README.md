<p align="center">
  <img src="docs/assets/tidepack-logo.png" width="150" alt="Tidepack logo" />
</p>

<h1 align="center">Tidepack</h1>

<p align="center">
  <strong>Take your agent with you.</strong>
</p>

<p align="center">
  Tidepack saves your project folder and your coding agent's conversation after every turn.<br/>
  Undo a bad turn, give a second agent its own copy, or continue the task on another machine.
</p>

<p align="center">
  <a href="https://github.com/prawesh-12/tidepack/releases/tag/v0.3.2"><img src="https://img.shields.io/github/v/release/prawesh-12/tidepack?label=release" alt="Release" /></a>
  <img src="https://img.shields.io/badge/platform-Linux%20%7C%20macOS-lightgrey" alt="Platform: Linux and macOS" />
  <img src="https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-blue.svg" alt="License: Apache 2.0 or MIT" />
</p>

<p align="center">
  <a href="https://youtu.be/nob1F88N6DY"><img src="docs/assets/tidepack-handoff.gif" width="820" alt="Claude Code is asked if the laptop can be closed and answers: No, don't close it yet. The session is handed to a devbox, where the same page and the same conversation open and Claude carries on. Then a bad turn is undone, and two agents work on two forks at once." /></a>
</p>

<p align="center">
  <a href="https://youtu.be/nob1F88N6DY"><strong>Watch the demo</strong></a> ·
  <a href="docs/user-guide.md">User guide</a>
</p>

## Table of contents

1. [What Tidepack does](#what-tidepack-does)
2. [Install](#install)
3. [Set up a project](#set-up-a-project)
4. [Undo what an agent did](#undo-what-an-agent-did)
5. [Give a second agent its own copy](#give-a-second-agent-its-own-copy)
6. [Move to another machine](#move-to-another-machine): [over SSH](#over-ssh), [through S3 or MinIO](#through-s3-or-minio)
7. [Ask your agent](#ask-your-agent)
8. [Command cheat sheet](#command-cheat-sheet)
9. [Safety and security](#safety-and-security)
10. [Limitations](#limitations)
11. [Under the hood](#under-the-hood)
12. [Documentation](#documentation)
13. [Contributing](#contributing) and [license](#license)

## What Tidepack does

- **Undo a bad turn.** Every agent turn is saved, including files the agent changed with shell commands. One command puts the folder back.
- **Run a second agent on its own copy.** Two agents work at once without touching each other's files.
- **Move the task to another machine.** Your files, uncommitted changes, and the agent's conversation go to the other machine over SSH, an S3 bucket such as AWS S3 or MinIO, or a shared drive. The agent carries on there.

It works with Claude Code and Codex, and with other agents through a setup prompt.

**Status: alpha.** Version 0.3.2 runs on Linux (x86_64 and arm64) and macOS (arm64), and was tested end to end with Claude Code over SSH and S3. Expect rough edges, and please [report anything that breaks](https://github.com/prawesh-12/tidepack/issues). Read [what was tested](docs/testing.md) and the [limitations](#limitations) before you rely on it.

## Install

```sh
# Mac with Apple silicon, or Linux with Homebrew
brew install prawesh-12/tap/tidepack-cli

# Linux without Homebrew
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/prawesh-12/tidepack/releases/latest/download/tidepack-cli-installer.sh | sh

# Intel Mac, or any machine with Rust
cargo install tidepack-cli --locked
```

Then run `tidepack doctor` to check the machine. To check a release archive by hand, or to update later, read [install](docs/install.md).

## Set up a project

Pick the row for your agent. Install the plugin once per machine, then run setup once in each project folder:

| You use | Once per machine, in your terminal | Once per project, in the agent |
|---|---|---|
| Claude Code | `claude plugin install tidepack --marketplace prawesh-12/tidepack` | `/tidepack:setup` |
| Codex | `codex plugin marketplace add prawesh-12/tidepack && codex plugin add tidepack@tidepack` | `$tidepack-setup` |
| Another agent, such as Cursor or Aider | Nothing | `Set up Tidepack in this project by following https://github.com/prawesh-12/tidepack/blob/main/docs/agent-setup.md` |
| No agent | Nothing | Run `tidepack init` in your project folder |

Setup makes an encrypted store for the folder, saves the first snapshot, and adds a hook that saves a snapshot after every agent turn. Restart Claude Code once so it loads the hook. In Codex, type `/hooks` once and trust the Tidepack hook.

Then make a recovery key in your own terminal, not in the agent chat. Without it, losing this machine means losing your snapshots:

```sh
tidepack key add --recovery
```

## Undo what an agent did

Type `/tidepack:undo` (Claude Code) or `$tidepack-undo` (Codex) in the agent, or run it yourself:

```sh
tidepack undo --dry-run     # see what undo would change
tidepack undo               # go back one turn; run it again to go further
```

Undo brings back every file, even ones changed only by shell commands or never committed to Git. Tidepack saves the folder first, so you can undo an undo.

→ [Your first undo](docs/guides/first-undo.md)

## Give a second agent its own copy

```sh
tidepack fork experiment    # creates ../<project>-experiment
```

Open the second agent in the new folder. Each copy has its own snapshots.

→ [Parallel agents](docs/guides/parallel-agents.md)

## Move to another machine

Here `devbox` is the other machine. Install Tidepack on both machines. Then pick the route that fits how they connect.

### Over SSH

Use this when `ssh devbox` works from your laptop without a password prompt.

```sh
# on the laptop, once per project
tidepack pair devbox --ssh devbox

# on the laptop, whenever you want to move
tidepack handoff devbox

# on the devbox, run the command that handoff printed; --launch also opens the agent
tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main --launch
```

### Through S3 or MinIO

Use this when the machines can't reach each other, but both can reach an S3-compatible bucket, such as AWS S3 or a MinIO server. No Tidepack server runs anywhere. The bucket only ever holds encrypted data.

```sh
# on both machines: AWS access, the way you already set it up
aws configure          # or `aws login`, `aws sso login`, an EC2 instance role, or AWS_ACCESS_KEY_ID…
export AWS_ENDPOINT=https://minio.example.com      # MinIO or another S3-compatible server only

# on the devbox, once: print its public key
tidepack key show

# on the laptop, once per project: let the devbox open it, and add the bucket
tidepack key add age1pq1…                                  # the key the devbox printed
tidepack remote add bucket s3://my-bucket/shop-api      # one folder per project

# on the laptop, whenever you want to move
tidepack handoff bucket

# on the devbox, run the command that handoff printed (it includes --from s3://…)
```

For a local MinIO over plain HTTP, set `AWS_ENDPOINT=http://127.0.0.1:9000` and `TIDEPACK_ALLOW_HTTP=1`. Plain HTTP to any other address is refused. A shared drive works the same way: use `file:///mnt/shared` instead of the `s3://` URL. Tested with AWS S3 and MinIO.

You can close the laptop as soon as `handoff` finishes. The guide covers bringing the work back, checking before you move, and what moves and what stays.

→ [Move to another machine](docs/guides/handoff.md)

## Ask your agent

With the Claude Code or Codex plugin, the agent checks with Tidepack before it answers:

```text
❯ can i close my laptop? is it all on devbox?

● Skill(tidepack:status)
● No, don't close it yet. Tidepack says your work isn't saved.
```

The plugin's skills never send anything.

→ [Claude Code and Codex](docs/guides/claude-code-and-codex.md)

## Command cheat sheet

| Task | Command |
|---|---|
| Set up this folder | `tidepack init` |
| What changed since the last snapshot? | `tidepack status` |
| Save a snapshot now | `tidepack snap -m "message"` |
| Go back one turn | `tidepack undo` |
| List snapshots, or go to one | `tidepack log`, then `tidepack restore <id>` |
| Make a copy for another agent | `tidepack fork <name>` |
| Let another machine open this project | `tidepack pair devbox --ssh devbox` |
| Is everything saved and sent? | `tidepack ready devbox` |
| Send the task to another machine | `tidepack handoff devbox` |
| Check this machine, or update Tidepack | `tidepack doctor`, `tidepack update` |

Run `tidepack` with no arguments to see every command. Add `--json` to any command for scripts.

→ [User guide](docs/user-guide.md)

## Safety and security

- **Encrypted before it leaves.** File names, contents, and conversations are encrypted on your machine. Storage only ever sees encrypted data.
- **Secrets stay home.** `.env` files and private keys are left out of snapshots. Before anything is sent, Tidepack scans for credentials and stops if it finds one.
- **Nothing is overwritten.** One machine owns the work at a time. If two machines change it, Tidepack keeps both versions for you to choose.
- **Crash-safe and checked.** A finished snapshot survives a crash. Every read is checked for corruption and tampering.

→ [Security and threat model](docs/security.md). To report a vulnerability, follow [SECURITY.md](SECURITY.md).

## Limitations

- Running processes, open ports, and databases aren't captured.
- Edits made on two machines at once aren't merged. Tidepack keeps both, and you choose.
- Every machine you add can read the project's whole saved history.
- Storage can delete your data. Tidepack detects tampering and rollback, but it can't bring deleted data back, so keep a versioned bucket or a second remote.
- A linked Git worktree can't be moved. [Use a standalone clone](docs/guides/handoff.md#checkouts-that-cannot-stand-alone).
- There is no Windows build.

## Under the hood

<p align="center">
  <img src="docs/assets/architecture.png" width="820" alt="Tidepack architecture: workspace folder scanned by tidepack-scan, built by tidepack-engine, stored as sealed packs in tidepack-store, restored by tidepack-restore. tidepack-transport syncs with a remote store over SSH, file, or S3" />
</p>

Tidepack splits files into chunks, compresses and encrypts them, and stores each chunk once. A push sends only the chunks the other side doesn't have: after one file changed, a second push sent 4 to 9 KiB, where rsync sent 49 to 613 KiB.

→ [Architecture](docs/architecture.md) · [Benchmarks](bench/results/2026-12-06-prawesh-asus-vivobook.md) · [Design decisions](docs/adr/README.md)

## Documentation

| I want to | Read |
|---|---|
| Install, check, or update Tidepack | [Install](docs/install.md) |
| Learn every command, starting from zero | [User guide](docs/user-guide.md) |
| Set up an agent that has no plugin | [Agent setup](docs/agent-setup.md) |
| Undo a change | [Your first undo](docs/guides/first-undo.md), [Agent hooks](docs/guides/agent-hooks.md) |
| Run agents side by side | [Parallel agents](docs/guides/parallel-agents.md) |
| Move work between machines | [Move to another machine](docs/guides/handoff.md), [Pairing](docs/guides/pairing.md), [Two machines, one workspace](docs/guides/two-machines.md) |
| Set up storage | [Remotes](docs/guides/remotes.md), [A locked-down storage box](docs/guides/storage-box.md) |
| Look after a store | [Check and repair](docs/guides/check-and-repair.md), [Cleanup and retention](docs/guides/gc-and-retention.md), [Rekey](docs/guides/rekey.md) |
| Use Tidepack from scripts | [Exit codes and JSON output](docs/formats/cli-exit-codes.md) |
| Read the specifications | [File formats and protocol](docs/formats/README.md) |

## Contributing

Contributions are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) covers setup, checks, and testing rules. [CLAUDE.md](CLAUDE.md) and [AGENTS.md](AGENTS.md) hold the full rules for people and agents.

## License

Tidepack is maintained by [prawesh-12](https://github.com/prawesh-12). You can use it under the [Apache License 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option.
