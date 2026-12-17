<p align="center">
  <img src="docs/assets/tidepack-logo.png" width="150" alt="Tidepack logo" />
</p>

<h1 align="center">Tidepack</h1>

<p align="center">
  <strong>Take your agent with you.</strong>
</p>

<p align="center">
  Snapshot a coding agent's files and its conversation. Undo a bad turn, fork the work for a second agent,<br/>
  or hand it to another machine and continue there. Works with Claude Code and Codex.
</p>

<p align="center">
  <a href="https://github.com/prawesh-12/tidepack/releases/tag/v0.3.0"><img src="https://img.shields.io/github/v/release/prawesh-12/tidepack?label=release" alt="Release" /></a>
  <img src="https://img.shields.io/badge/platform-Linux%20%7C%20macOS-lightgrey" alt="Platform: Linux and macOS" />
  <img src="https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-blue.svg" alt="License: Apache 2.0 or MIT" />
</p>

<p align="center">
  <a href="https://youtu.be/nob1F88N6DY"><img src="docs/assets/tidepack-handoff.gif" width="820" alt="Claude Code is asked if the laptop can be closed and answers: No, don't close it yet. The session is handed to a devbox, where the same page and the same conversation open and Claude carries on. Then a bad turn is undone, and two agents work on two forks at once." /></a>
</p>

<p align="center">
  <a href="https://youtu.be/nob1F88N6DY"><strong>Watch demo</strong></a>
</p>

Tidepack is a command-line tool. Use it when you have to close your laptop in the middle of a task, with uncommitted changes and an agent that already knows the problem:

```sh
# on the laptop
tidepack handoff devbox

# on the devbox
tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main --launch
```

The second command restores your files on the devbox and opens the same conversation there.

**Status: pre-alpha.** Version 0.3.0 runs on Linux (x86_64 and arm64) and macOS (arm64). Read [what was tested](docs/testing.md) and the [limitations](#limitations) before you rely on it.

---

## Table of contents

- [What moves and what stays](#what-moves-and-what-stays)
- [Install](#install)
- [Move to another machine](#move-to-another-machine)
  - [Over SSH](#over-ssh)
  - [Back to the laptop](#back-to-the-laptop)
  - [Through a bucket or a shared drive](#through-a-bucket-or-a-shared-drive)
  - [Check before you move](#check-before-you-move)
- [Let your agent use it](#let-your-agent-use-it)
- [Undo what an agent did](#undo-what-an-agent-did)
- [Give a second agent its own copy](#give-a-second-agent-its-own-copy)
- [How your work is protected](#how-your-work-is-protected)
- [Limitations](#limitations)
- [Use it in scripts](#use-it-in-scripts)
- [Performance](#performance)
- [How it works](#how-it-works)
- [Security](#security)
- [Documentation](#documentation)
- [Contributing](#contributing)
- [License](#license)

---

## What moves and what stays

| Moves with you | Stays on each machine |
|---|---|
| Every file in the folder, including uncommitted and untracked files | `.env` files and private keys |
| `.git/`, with your branches and history | Agent logins, user settings, and your toolchain |
| The agent's conversation, with its paths rewritten for the new machine | Running processes, open ports, and databases |
| Ignored folders that you choose, such as `node_modules` or `target` | Claude Code memory kept [outside the workspace's project folder](docs/guides/handoff.md#which-agent-memory-travels) |

To see what was left out and why, run `tidepack snap --show-excluded`.

---

## Install

Install Tidepack on both machines with Homebrew or Cargo:

```sh
brew install prawesh-12/tap/tidepack-cli
cargo install tidepack-cli --locked
```

Then run `tidepack doctor` on each machine to check its setup.

<details>
<summary>Download a release archive, or build from source</summary>

Download the archive for your platform from the [v0.3.0 release](https://github.com/prawesh-12/tidepack/releases/tag/v0.3.0). Verify it before you extract it:

```sh
tarball=tidepack-cli-x86_64-unknown-linux-gnu.tar.xz
sha256sum -c $tarball.sha256
gh attestation verify $tarball --repo prawesh-12/tidepack
tar -xJf $tarball
install -Dm755 tidepack-cli-x86_64-unknown-linux-gnu/tidepack "$HOME/.local/bin/tidepack"
```

The release also has a shell installer and a CycloneDX software bill of materials. Read the installer before you run it.

To build from a checkout, run this command at the repository root:

```sh
cargo install --locked --path crates/tidepack-cli
```

</details>

---

## Move to another machine

### Over SSH

1. Set up the project folder on the laptop. You do this once:

   ```sh
   tidepack init                        # creates an encrypted store for this folder
   tidepack key add --recovery          # shows a recovery key once, so save it
   tidepack pair devbox --ssh devbox    # lets the devbox open this workspace
   ```

2. Hand off the workspace when you want to move:

   ```sh
   tidepack handoff devbox
   # handed off 'courier' to devbox (snapshot 14c5d2a0dc3a, 106.0 KB sent)
   # on devbox run:
   #     tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main
   ```

3. Run the printed command on the devbox. Add `--launch` to open the conversation as well.

You can close the laptop as soon as the handoff finishes.

### Back to the laptop

The devbox does not need to reach your laptop. Release the work on the devbox, and then fetch it from the laptop:

```sh
# on the devbox
tidepack handoff --here

# on the laptop
tidepack ready devbox     # prints the resume command when work is waiting
tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main
```

### Through a bucket or a shared drive

If your machines can't reach each other, use storage that both can reach:

```sh
tidepack remote add bucket s3://my-bucket/workspaces    # or file:///mnt/shared
tidepack handoff bucket
```

The other machine needs its own access to that storage. It also needs a key that can open the workspace, which you can [add by hand](docs/guides/handoff.md#before-the-first-handoff).

### Check before you move

| Question | Command |
|---|---|
| Is everything saved and sent? | `tidepack ready devbox` |
| What will a handoff send, and who can read it? | `tidepack handoff devbox --prepare` |
| Which conversations are in this workspace? | `tidepack ready --list-sessions` |

`--prepare` sends nothing. To send what it showed you, run `tidepack handoff --apply` with the id that it printed. To choose one conversation, add `--agent` and `--session` to `handoff`.

For more detail, read the guides to [handoff](docs/guides/handoff.md), [pairing](docs/guides/pairing.md), and [remotes](docs/guides/remotes.md).

---

## Let your agent use it

The [Claude Code and Codex plugins](docs/guides/claude-code-and-codex.md) teach the agent to check with Tidepack before it answers:

```text
❯ can i close my laptop? is it all on devbox?

● Skill(tidepack:status)
● No, don't close it yet. Tidepack says your work isn't saved.
```

To try the Claude Code plugin, run this command in a checkout of this repository. For Codex, read the [install guide](docs/guides/claude-code-and-codex.md#install).

```sh
claude --plugin-dir integrations/claude-code
```

In Claude Code, `/tidepack:handoff devbox` checks the move and gives you the commands to run. The skill never sends anything itself. `tidepack handoff --apply` asks a person at the terminal to type `y` before it sends.

---

## Undo what an agent did

Install the hook once in a workspace. Tidepack then takes a snapshot after every agent turn:

```sh
tidepack hooks install claude     # or codex
```

When a turn goes wrong, look at what changed and go back:

```sh
tidepack log                      # lists snapshots, newest first
tidepack diff @-1 @               # shows what the last turn changed
tidepack restore @-1              # saves the current folder, then goes back
```

A restore also brings back files that you never committed to Git. Because Tidepack saves the folder first, you can undo a restore too.

To take a snapshot yourself, run `tidepack snap -m "before the refactor"`. Read more in [your first undo](docs/guides/first-undo.md) and [agent hooks](docs/guides/agent-hooks.md).

---

## Give a second agent its own copy

```sh
tidepack fork experiment          # creates ../courier-experiment
```

The fork has its own snapshots, so two agents can work at the same time without touching each other's files. On btrfs, bcachefs, and XFS with `reflink=1`, the fork shares disk space with the original. On other filesystems, Tidepack copies the files. Read more in [parallel agents](docs/guides/parallel-agents.md).

---

## How your work is protected

- **One machine owns the work.** A handoff gives up ownership when it sends. If the old machine keeps working, its snapshots go to a separate line of work, such as `main@laptop-1`. Tidepack never overwrites or merges them for you.
- **Pushes stop on secrets.** Tidepack scans files and conversations for credentials before it sends them. If it finds one, it sends nothing and exits with code 5.
- **Storage sees only encrypted data.** Your machine encrypts file names, contents, and conversations before they leave it.
- **Snapshots survive a crash.** Once `tidepack snap` returns, the snapshot survives a crash or a power cut. An interrupted push continues from what already arrived.
- **Every read is checked.** Tidepack compares each object with its id. To check the whole store, run `tidepack verify --read-data`.
- **Cleanup waits.** `tidepack gc` deletes only data that nothing uses, and by default it waits 24 hours first. Read more in [cleanup and retention](docs/guides/gc-and-retention.md).
- **Keys can be replaced.** If a key leaks, `tidepack rekey` encrypts the kept history under a new master key. Read more in [rekey](docs/guides/rekey.md).

---

## Limitations

- Tidepack doesn't capture running processes, open ports, or databases.
- Tidepack doesn't merge edits made on two machines at once. It keeps both versions, and you choose.
- Every machine that you enroll can read the workspace's whole saved history. Choosing a conversation changes only what opens.
- Storage can delete your data. Tidepack detects tampering and rollback, but it can't bring deleted data back. Keep a versioned bucket or a second remote.
- `handoff`, `fork`, and `resume` refuse a linked Git worktree, because its Git data lives in another folder. [Use a standalone clone instead](docs/guides/handoff.md#checkouts-that-cannot-stand-alone).
- If Tidepack doesn't recognize the format of a conversation, it copies the file unchanged and prints a warning.
- There is no Windows build.

---

## Use it in scripts

Every command accepts `--json` and prints one JSON object on stdout. Logs go to stderr. For example, `tidepack ready devbox --json` reports the state of the work and what to do next. This output is shortened:

```json
{
  "state": "changes_pending",
  "blockers": [{ "reason": "local_changes" }, { "reason": "remote_behind" }],
  "next_action": "review_local_changes"
}
```

When a command fails, the object is `{"error": {…}}` with a fixed `kind` and `reason`. The exit codes are also fixed:

| Code | Meaning |
|---|---|
| 0 | Success, including "nothing changed" |
| 1 | Error. stderr says what failed (`error:`) and what to do (`hint:`) |
| 2 | Usage error |
| 3 | Conflict. The ref moved, or the remote is ahead |
| 4 | Corruption or tampering, in the store or from a remote |
| 5 | Blocked by the secret scan |
| 6 | The store is busy. Another process held the lock for 30 seconds |

The full contract is in [CLI exit codes and JSON output](docs/formats/cli-exit-codes.md).

---

## Performance

These numbers come from version 0.1.0 on a laptop with an i5-12450H, 15 GiB of memory, and an ext4 NVMe disk.

| Workspace | First snapshot | Next snapshot (1 file changed) | Restore to an empty folder | Fork |
|---|---|---|---|---|
| Next.js with `node_modules` | 2.7 s | 235 ms | 1.3 s | 1.2 s |
| Rust project with `target/` | 1.4 s | 75 ms | 252 ms | 103 ms |
| Python with `.venv` | 0.9 s | 118 ms | 177 ms | 2.8 s |

After one file changed, a second push sent 4 to 9 KiB. rsync sent 49 to 613 KiB for the same change.

Tidepack is slow on large binaries. A snapshot after a 100 MB binary changed took 9.5 s. A first snapshot also takes longer than a plain rsync copy, and a fork takes longer than `git worktree`.

The [full results](bench/results/2026-12-06-prawesh-asus-vivobook.md) include restic, store sizes, and the raw data.

---

## How it works

<p align="center">
  <img src="docs/assets/architecture.png" width="820" alt="Tidepack architecture: workspace folder scanned by tidepack-scan, built by tidepack-engine, stored as sealed packs in tidepack-store, restored by tidepack-restore; tidepack-transport syncs with a remote store over SSH, file, or S3" />
</p>

1. Tidepack scans the folder and splits file contents into chunks.
2. It compresses each chunk with zstd, encrypts it, and writes it to a pack file.
3. After the pack files are safely on disk, one SQLite transaction records the snapshot. A crash leaves either the old state or the new one.
4. A push sends only the data that the remote doesn't have.

A ref is a name, such as `main`, that points to the newest snapshot in a line of work. If two machines move the same ref, the second one's work goes to a separate ref.

Read the [architecture](docs/architecture.md) for the full design and the [decision records](docs/adr/README.md) for the reasons behind it.

---

## Security

Tidepack treats every SSH host, disk, and bucket as untrusted storage. Encryption is always on.

- **Encryption:** XChaCha20-Poly1305 seals all data. [age](https://age-encryption.org) wraps the master key for each machine or recovery key that you allow.
- **Post-quantum keys:** new machine keys combine ML-KEM-768 with X25519.
- **Object ids:** ids are keyed BLAKE3 hashes, so storage can't test whether you have a known file.
- **Remote side:** `tidepack serve` never loads a key. You can [lock it to one command](docs/guides/storage-box.md) in `authorized_keys`.
- **Restore:** a restore never writes outside the workspace or follows a symlink.

The [threat model](docs/security.md) lists what storage can still see and the known limits. To report a vulnerability, follow [SECURITY.md](SECURITY.md).

---

## Documentation

| I want to… | Guide |
|---|---|
| Move work between machines | [Handoff](docs/guides/handoff.md), [Pairing](docs/guides/pairing.md), [Two machines, one workspace](docs/guides/two-machines.md) |
| Set up storage | [Remotes](docs/guides/remotes.md), [A locked-down storage box](docs/guides/storage-box.md) |
| Work with agents | [Claude Code and Codex](docs/guides/claude-code-and-codex.md), [Agent hooks](docs/guides/agent-hooks.md), [Parallel agents](docs/guides/parallel-agents.md) |
| Undo a change | [Your first undo](docs/guides/first-undo.md) |
| Look after a store | [Check and repair](docs/guides/check-and-repair.md), [Cleanup and retention](docs/guides/gc-and-retention.md), [Rekey](docs/guides/rekey.md) |
| Read the specifications | [File formats and protocol](docs/formats/README.md) |

---

## Contributing

Contributions are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) covers setup, checks, and testing rules. [CLAUDE.md](CLAUDE.md) and [AGENTS.md](AGENTS.md) hold the full rules for people and agents. The [architecture page](docs/architecture.md#components) lists what each crate does.

---

## License

Tidepack is maintained by [prawesh-12](https://github.com/prawesh-12). You can use it under the [Apache License 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option.
