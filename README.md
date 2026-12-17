<p align="center">
  <img src="docs/assets/tidepack-logo.png" width="150" alt="Tidepack logo" />
</p>

<h1 align="center">Tidepack</h1>

<p align="center">
  <strong>Take your agent with you.</strong>
</p>

<p align="center">
  Snapshot a coding agent's files and its conversation. Undo a bad turn, fork it for a second agent,<br/>
  or hand it to another machine and carry on mid-thought. Works with Claude Code and Codex.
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
  <strong><a href="https://youtu.be/nob1F88N6DY">▶ Watch the demo with sound (69 seconds)</a></strong><br/>
  <em>Real recordings of Claude Code and Tidepack on two machines. The waiting is cut out and long ids are covered.</em>
</p>

You're deep in a session: half the change isn't committed, and the agent finally understands the problem. Now you have to close the laptop. Take all of it with you:

```sh
# on the laptop
tidepack handoff devbox

# on the devbox: same files, same conversation
tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main --launch
```

**Status: pre-alpha.** v0.3.0 runs on Linux (x86_64, arm64) and macOS (arm64). See [what was tested end to end](docs/testing.md) and the [limitations](#limitations).

---

## Table of contents

- [What travels, and what stays](#what-travels-and-what-stays)
- [Install](#install)
- [Move a session](#move-a-session)
  - [I can already ssh to the other machine](#i-can-already-ssh-to-the-other-machine)
  - [My machines can't reach each other](#my-machines-cant-reach-each-other)
  - [Before and after you move](#before-and-after-you-move)
- [Built for agents](#built-for-agents)
- [Undo what an agent did](#undo-what-an-agent-did)
- [Give a second agent its own copy](#give-a-second-agent-its-own-copy)
- [What it protects](#what-it-protects)
- [Limitations](#limitations)
- [How it works](#how-it-works)
- [Performance, honestly](#performance-honestly)
- [For scripts](#for-scripts)
- [Security model](#security-model)
- [Documentation](#documentation)
- [Development](#development)
  - [Repository layout](#repository-layout)
- [Contributing](#contributing)
- [License](#license)

---

## What travels, and what stays

| Travels | Stays on each machine |
|---|---|
| Every file in the folder, uncommitted and untracked ones too | `.env` files and private keys, always left out |
| `.git/`, so your branches and history come along | Agent logins, user settings, your toolchain |
| The agent's conversation, with its paths rewritten for the new machine | Running processes, open ports, databases |
| Ignored folders you choose, such as `node_modules` or `target` | Claude Code memory kept [outside the workspace's project folder](docs/guides/handoff.md#which-agent-memory-travels) |

Run `tidepack snap --show-excluded` to see what was left out and why.

---

## Install

```sh
brew install prawesh-12/tap/tidepack-cli      # Homebrew
cargo install tidepack-cli --locked           # or Cargo
```

Install it on both machines, then check each one with `tidepack doctor`.

<details>
<summary>Download and verify a release archive, or build from source</summary>

Get the archive for your platform from the [v0.3.0 release](https://github.com/prawesh-12/tidepack/releases/tag/v0.3.0) and verify it before extracting:

```sh
tarball=tidepack-cli-x86_64-unknown-linux-gnu.tar.xz
sha256sum -c $tarball.sha256
gh attestation verify $tarball --repo prawesh-12/tidepack
tar -xJf $tarball
install -Dm755 tidepack-cli-x86_64-unknown-linux-gnu/tidepack "$HOME/.local/bin/tidepack"
```

The release also carries a CycloneDX software bill of materials and a shell installer. Read the installer before running it.

To build from a checkout, run `cargo install --locked --path crates/tidepack-cli` at the repository root.

</details>

---

## Move a session

### I can already `ssh` to the other machine

Set up once, in the project folder on the laptop:

```sh
tidepack init                        # an encrypted store for this folder
tidepack key add --recovery          # a recovery key, shown once; keep it somewhere safe
tidepack pair devbox --ssh devbox    # lets the devbox open this workspace; asks first
```

Then, whenever you want to move:

```sh
tidepack handoff devbox
# handed off 'courier' to devbox (snapshot 14c5d2a0dc3a, 106.0 KB sent)
# on devbox run:
#     tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main
```

Run the printed command on the devbox. Add `--launch` to open the conversation straight away. Once the handoff finishes, the laptop can sleep.

**Bring it home** when you're done. The devbox never needs to reach your laptop:

```sh
# on the devbox
tidepack handoff --here

# on the laptop
tidepack ready devbox     # says work is waiting, and prints the command to fetch it
tidepack resume 3a89925809f80f5207a732bc3f343d3c --ref main
```

### My machines can't reach each other

Use storage they can both reach. It only ever holds sealed data.

```sh
tidepack remote add bucket s3://my-bucket/workspaces    # or file:///mnt/shared
tidepack handoff bucket
```

The other machine needs its own bucket credentials, and a key that can open the workspace: [add it by hand](docs/guides/handoff.md#before-the-first-handoff) when you can't pair over SSH.

### Before and after you move

- **Can I close the laptop?** `tidepack ready devbox` says what is saved, what was sent, and what is still only here. It changes nothing.
- **What exactly will be sent?** `tidepack handoff devbox --prepare` shows it, and who can read it. Nothing leaves until you approve with `--apply`.
- **Which conversation?** `tidepack ready --list-sessions` lists them. Choose one with `--agent` and `--session`.

More in the [handoff guide](docs/guides/handoff.md), [pairing](docs/guides/pairing.md) and [remotes](docs/guides/remotes.md).

---

## Built for agents

**Ask in plain words.** With the [Claude Code or Codex plugin](docs/guides/claude-code-and-codex.md), the agent checks before it answers:

```text
❯ can i close my laptop? is it all on devbox?

● Skill(tidepack:status)
● No, don't close it yet. Tidepack says your work isn't saved.
```

**The agent prepares, you send.** `/tidepack:handoff devbox` lines up the move and gives you the command. Sending takes a `y` from a person at a terminal, so the agent can't do it for you.

**Easy to script.** Every command takes `--json` and prints one object. `tidepack ready --json` says what state the work is in, what's in the way, and what to do next (shortened here):

```json
{
  "state": "changes_pending",
  "blockers": [{ "reason": "local_changes" }, { "reason": "remote_behind" }],
  "next_action": "review_local_changes"
}
```

Errors carry a fixed `kind` and `reason`, so an agent never has to guess from the wording. See [exit codes and errors](#for-scripts), or load the Claude Code plugin from a checkout of this repository:

```sh
claude --plugin-dir integrations/claude-code
```

---

## Undo what an agent did

Take a snapshot after every agent turn, shell edits included:

```sh
tidepack hooks install claude     # or: codex
```

When a turn goes wrong:

```sh
tidepack log                      # newest first, one line per turn
tidepack diff @-1 @               # what the last turn changed
tidepack restore @-1              # go back; the current folder is saved first
```

This also recovers files that were never committed. Every restore can itself be undone. To take a snapshot by hand, run `tidepack snap -m "before the refactor"`. See [your first undo](docs/guides/first-undo.md) and [agent hooks](docs/guides/agent-hooks.md).

---

## Give a second agent its own copy

```sh
tidepack fork experiment          # ../courier-experiment, with its own line of snapshots
```

On filesystems that can clone files (btrfs, XFS with `reflink=1`, bcachefs) the fork shares disk blocks with the original. Elsewhere the files are copied. See [parallel agents](docs/guides/parallel-agents.md).

---

## What it protects

- **One owner at a time.** A handoff gives up ownership as it sends. If the old machine keeps working, its snapshots go to a side ref such as `main@laptop-1`. Nothing is overwritten and nothing is merged for you.
- **Secrets.** Before anything leaves, a push scans files and conversations for things that look like credentials. If it finds one it sends nothing and exits with code 5.
- **Privacy.** File names, contents and conversations are encrypted on your machine. SSH hosts, disks and buckets only store sealed data.
- **Crashes.** Once `snap` returns, the snapshot survives a crash or power loss. An interrupted push picks up where it stopped.
- **Damage.** Everything read back is checked. `tidepack verify --read-data` checks the whole store.
- **Disk space.** `tidepack gc` deletes only what nothing needs, after a 24-hour wait. See [retention](docs/guides/gc-and-retention.md).
- **A leaked key.** `tidepack rekey` rewrites the kept history under a new master key. See [rekey](docs/guides/rekey.md).

---

## Limitations

- No capture of running processes, open ports, or databases. Agent logins, user settings and the toolchain stay on each machine.
- Choosing a conversation chooses what opens, not what travels: every machine you enroll can read the workspace's whole saved history.
- Claude Code memory stored outside the workspace's own project folder [does not travel](docs/guides/handoff.md#which-agent-memory-travels).
- No merging of concurrent edits. Conflicting lines are kept apart on side refs for you to choose between.
- Linux and macOS only. There is no Windows build for now.
- Storage can delete your data. Tidepack notices tampering and rollback, but keep a versioned bucket or a second remote if that matters to you.
- Agent session formats Tidepack has not seen are copied untouched, with a warning.
- A checkout whose Git metadata lives outside it — a linked worktree (`.git` is a file), a shared common directory, or a `.git` symlink — is refused for `handoff`, `fork` and `resume` (exit 1) rather than arriving with broken Git. Make a standalone clone and re-apply your changes there. Ordinary `snap`, `push`, `pull` and restoring into the original folder are unaffected. Git alternates, submodules, LFS and sparse checkout are not inspected, so those are not verified by the refusal.

---

## How it works

<p align="center">
  <img src="docs/assets/architecture.png" width="820" alt="Tidepack architecture: workspace folder scanned by tidepack-scan, built by tidepack-engine, stored as sealed packs in tidepack-store, restored by tidepack-restore; tidepack-transport syncs with a remote store over SSH, file, or S3" />
</p>

- File contents are chunked, compressed with zstd, sealed, and written into **pack files**. Large files are split with Chk-PHTE, the keyed content-defined chunker from Truong et al., *Breaking and Fixing Content-Defined Chunking* (CCS 2025, [ePrint 2025/558](https://eprint.iacr.org/2025/558)), with parameters stored per repository. See [chunking format](docs/formats/chunking.md). Metadata (refs, the object index, the stat cache) lives in one SQLite database per store, `meta.db`.
- A snapshot becomes real in **one SQLite transaction**, and only after its packs are fsynced and renamed into place. Data goes first and the pointer last, so a crash leaves either the old state or the new one, never half of each.
- Refs move only by **compare-and-swap**. When two machines race, the loser's work goes to a side ref instead of being overwritten.
- Push and pull plan with trees first. They send whole packs when most of a pack is needed and single objects otherwise, and resume from what already landed.

[docs/architecture.md](docs/architecture.md) has the full picture, and [docs/adr/](docs/adr/README.md) records each decision and why it was made.

---

## Performance, honestly

Measured on the reference laptop (i5-12450H, 15 GiB, NVMe ext4, AC power) with `bench/run.sh`. Full tables, competitor runs, and raw JSON are in [bench/results](bench/results/2026-12-06-prawesh-asus-vivobook.md).

| Workspace | First snap | Next snap (1 file) | Store / folder | Second push | Restore to empty | Fork (vs `git worktree`) |
|---|---|---|---|---|---|---|
| Next.js + `node_modules` | 2.7 s | 235 ms | 0.32× | 0.003% | 1.3 s | 1.2 s (vs 19 ms) |
| Rust project + `target/` | 1.4 s | 75 ms | 0.29× | 0.010% | 252 ms | 103 ms (vs 19 ms) |
| Python + `.venv` | 0.9 s | 118 ms | 0.69× | 0.021% | 177 ms | 2.8 s (vs 26 ms) |

Where Tidepack loses: chunking big files runs at 77 MB/s per core against FastCDC's ~2,356 MB/s, because the boundaries are keyed. A hook snap after a 100 MB binary rewrite takes 9.5 s. First snaps trail rsync's raw first transfer, and on filesystems without reflinks a fork is a full copy while `git worktree` shares its object store.

Where it wins: second pushes send kilobytes where rsync resends tens to hundreds of KiB, keyed ids cost nothing measurable over plain BLAKE3, and sealing plus padding adds 3.3% against a 12% bound. The [results file](bench/results/2026-12-06-prawesh-asus-vivobook.md) has the details, including exactly those losses.

---

## For scripts

Every command takes `--json` and then prints exactly one JSON object on stdout. If it fails, that object is `{"error": {…}}` with a stable `kind` and `reason`. Logs go to stderr. Exit codes are fixed:

| Code | Meaning |
|---|---|
| 0 | success, including "nothing changed" |
| 1 | error; stderr says what failed (`error:`) and what to do (`hint:`) |
| 2 | usage error |
| 3 | conflict: the ref moved, or the remote is ahead ("pull first") |
| 4 | corruption or tampering, in the store or from a remote |
| 5 | blocked by the secret scan |
| 6 | the store is busy (locked by another process for 30 s) |

The full contract is in [CLI exit codes and JSON output](docs/formats/cli-exit-codes.md).

---

## Security model

Tidepack treats SSH hosts, mounted disks, and S3-compatible buckets as **untrusted storage**.

- **Always encrypted.** Objects, trees, pack footers, and ref names are sealed with XChaCha20-Poly1305 and Padmé-padded. The repository key is wrapped for each allowed key with [age](https://age-encryption.org), so machines, recovery keys, and passphrases are just age recipients.
- **Keyed ids.** Object ids are keyed BLAKE3. Someone without the key can't confirm that a known file is in your store, and large files are split with a keyed content-defined chunker so chunk boundaries don't leak content either.
- **Post-quantum wraps.** Data keys are 256-bit symmetric, considered safe against quantum computers. New machine identities are hybrid post-quantum by default (ML-KEM-768 with X25519, `age1pq…`), and recovery keys and passphrases use scrypt, which is already post-quantum safe. Legacy X25519 wraps still open, so rekey to add a post-quantum wrap. See [encryption format](docs/formats/encryption.md#post-quantum).
- **Checked on every read.** Every object is hashed and compared with its id. Refs from a remote are authenticated and checked for rollback against what this machine saw last.
- **`serve` never loads a key.** The remote side only stores and returns sealed bytes. It reaches files only through no-follow descriptors, can run `--read-only`, and can be locked to one command in `authorized_keys`. See the [storage box guide](docs/guides/storage-box.md).
- **Restore stays inside the workspace.** Every restore write goes through an `openat`-style root that never follows symlinks.
- **Secrets stay out of the open.** Keys and passphrases never appear in arguments, environment variables, logs, errors, or debug output.

Read [docs/security.md](docs/security.md) for the threat model. To report a vulnerability, see [SECURITY.md](SECURITY.md).

---

## Documentation

- [Architecture](docs/architecture.md), [security](docs/security.md), and [decisions (ADRs)](docs/adr/README.md)
- [Formats](docs/formats/README.md): object encoding, chunking, encryption, packs, `meta.db`, the wire protocol, restore, verify, workspace config, exit codes
- Guides: [handoff](docs/guides/handoff.md), [pairing](docs/guides/pairing.md), [Claude Code and Codex](docs/guides/claude-code-and-codex.md), [agent hooks](docs/guides/agent-hooks.md), [your first undo](docs/guides/first-undo.md), [parallel agents](docs/guides/parallel-agents.md), [remotes](docs/guides/remotes.md), [two machines, one workspace](docs/guides/two-machines.md), [a locked-down storage box](docs/guides/storage-box.md), [checking and repairing a store](docs/guides/check-and-repair.md), [gc and retention](docs/guides/gc-and-retention.md), [rekey](docs/guides/rekey.md)

---

## Development

```sh
cargo build --workspace
cargo nextest run --workspace                              # ordinary tests (or cargo test --workspace)
.github/scripts/test-suite.sh slow                    # ordinary tests, extended properties and slow cases
cargo nextest run -p tidepack-e2e --features failpoints crash_at_each_failpoint
.github/scripts/test-suite.sh docker                  # real sshd and MinIO through Toxiproxy
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo deny check                                           # licences and advisories
```

After cloning, run `git config core.hooksPath .githooks` once. Some ground rules:

- `#![forbid(unsafe_code)]` everywhere. `thiserror` in libraries and `anyhow` only in the CLI.
- Paths and file names are raw bytes, never `String`.
- Byte formats, the SQL schema, protocol messages, and exit codes are pinned in [docs/formats/](docs/formats/README.md). Change the spec first, then the code.
- Tests never touch your real `~/.local/share/tidepack`, `~/.claude`, `~/.codex`, or identity file. Every test that touches a store goes through `TestEnv`.
- A new dependency needs a reason and a licence check (no GPL or AGPL).

[CLAUDE.md](CLAUDE.md) and [AGENTS.md](AGENTS.md) hold the full working rules for contributors, human or agent.

### Repository layout

| Crate | What it does |
|---|---|
| `tidepack-core` | The object model and its hand-written canonical byte encoding |
| `tidepack-chunk` | Keyed content-defined chunking, hashing, and compression |
| `tidepack-store` | Keys and sealing, the pack format, `meta.db`, the single writer, verify |
| `tidepack-scan` | The workspace walk, include and exclude rules, the stat cache |
| `tidepack-engine` | Builds snapshots with parallel reads and bottom-up trees |
| `tidepack-restore` | Safe restore, plan-then-apply, diff, fork |
| `tidepack-transport` | Push and pull over `ssh://`, `file://`, and `s3://`, plus the `serve` protocol (the only async crate) |
| `tidepack-agents` | Captures and imports Claude Code transcripts and Codex rollout files |
| `tidepack-cli` | The `tidepack` binary |
| `tidepack-testkit` | The shared test harness (`TestEnv`, fixtures, fixed test keys) |
| `tests/` | End-to-end tests that run the real binary, including fake and real (Docker) SSH |

---

## Contributing

Contributions are welcome. Start with [CONTRIBUTING.md](CONTRIBUTING.md): setup, checks, testing rules, commit conventions, and how to work with AI agents on this repo. The full rulebook is [CLAUDE.md](CLAUDE.md). For security vulnerabilities, report privately via [SECURITY.md](SECURITY.md) instead of opening an issue.

---

## License

Maintained by [prawesh-12](https://github.com/prawesh-12).

Licensed under either of the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)) or the MIT licence ([LICENSE-MIT](LICENSE-MIT)), at your option.
