<p align="center">
  <img src="docs/assets/tidepack-logo.png" width="180" alt="Tidepack logo" />
</p>

<h1 align="center">Tidepack</h1>

<p align="center">
  <strong>Snapshot your coding agent's workspace. Undo its edits. Carry on from another machine you control.</strong>
</p>

<p align="center">
  <a href="https://github.com/prawesh-12/tidepack/releases/tag/v0.2.0"><img src="https://img.shields.io/github/v/release/prawesh-12/tidepack?label=release" alt="Release" /></a>
  <img src="https://img.shields.io/badge/platform-Linux%20%7C%20macOS-lightgrey" alt="Platform: Linux and macOS" />
  <img src="https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-blue.svg" alt="License: Apache 2.0 or MIT" />
</p>

<p align="center">
  Tidepack snapshots your workspace files (uncommitted ones too), the build folders you choose, and the agent's
  conversation. Hand all of it to another Linux or macOS machine over SSH, a mounted disk, or an S3 bucket and carry on there.
  Restore a snapshot to undo what an agent did, or fork the workspace so a second agent gets its own copy.
  Storage never sees your files' names or contents.
</p>

<p align="center">
  <a href="https://www.youtube.com/watch?v=8hbaqNB7o7I">
    <img src="docs/assets/tidepack-demo-play.jpg" width="720" alt="Watch the Tidepack demo on YouTube" />
  </a>
</p>

<p align="center">
  <em>Watch the demo (90 seconds)</em>
</p>

**Status: pre-alpha.** Tidepack v0.2.0 is available for Linux (x86_64, arm64) and macOS (arm64). The local engine, hooks, transports, handoff, and garbage collection work and are tested. See [limitations](#limitations) for what it does not do yet.

```sh
cd ~/code/shop-api
tidepack init
tidepack snap -m "before the refactor"
# … the agent works …
tidepack restore @    # put the files back (the current state is saved first)
tidepack handoff devbox   # send it all to another machine and pick it up there
```

---

## Table of contents

- [Features](#features)
  - [Snapshots and undo](#snapshots-and-undo)
  - [Agent hooks](#agent-hooks)
  - [Several agents, several machines](#several-agents-several-machines)
  - [Transports](#transports)
  - [Safety and upkeep](#safety-and-upkeep)
- [How it works](#how-it-works)
- [Limitations](#limitations)
- [Install](#install)
- [A short tour](#a-short-tour)
  - [Snapshot and undo](#snapshot-and-undo)
  - [Automatic snapshots from hooks](#automatic-snapshots-from-hooks)
  - [A second agent in parallel](#a-second-agent-in-parallel)
  - [Another machine](#another-machine)
  - [First handoff in 5 minutes](#first-handoff-in-5-minutes)
  - [Cleaning up and checking a store](#cleaning-up-and-checking-a-store)
- [Performance, honestly](#performance-honestly)
- [For scripts](#for-scripts)
- [Security model](#security-model)
- [Documentation](#documentation)
- [Development](#development)
- [Contributing](#contributing)
- [License](#license)

---

## Features

### Snapshots and undo

- Snapshots cover tracked and untracked files, `.git/`, and any ignored folders you list in `.tidepack.toml` (such as `node_modules`), plus the agent's own session files for the workspace.
- Restore is byte-identical, modes and symlinks included, and every restore saves the current folder first, so it can itself be undone.
- Once `snap` returns, the snapshot survives a crash or power loss. Packs are written and fsynced before the one transaction that makes a snapshot exist.
- Secrets such as `.env` files and private keys are always left out. `tidepack snap --show-excluded` lists what was left out and why.

### Agent hooks

- Install a per-turn hook once (`tidepack hooks install claude` or `codex`) and every finished agent turn is snapshotted automatically, shell edits included.
- The hook always exits 0 and stays quiet. Skipped turns are logged to `hook.log`, where you can see why.

### Several agents, several machines

- `tidepack fork experiment` gives a second agent its own copy of the workspace, sharing disk blocks on filesystems that support clones (btrfs, XFS with `reflink=1`, bcachefs).
- One machine owns a ref at a time. Ownership is enforced by a fence number and a lease, not by clocks, so a stale machine cannot overwrite the owner's work. Conflicts land on side refs and are never merged.
- `tidepack handoff devbox` plus `tidepack resume` moves the files and the agent conversation to another machine. `tidepack handoff --here` on that machine lets you fetch the work back, even when it can't reach your laptop.
- `tidepack ready devbox` says what is saved, what has been sent, and what is still only on this machine. It changes nothing.
- `tidepack pair devbox --ssh devbox` lets a machine you can already SSH to open this workspace, without copying a key by hand.
- `tidepack handoff devbox --prepare` shows exactly what would be sent and who can read it. Nothing leaves until you approve it in a terminal with `--apply`.
- Small [Claude Code and Codex plugins](docs/guides/claude-code-and-codex.md) answer "can I close my laptop?" and prepare a move. They never send anything themselves.

### Transports

- `ssh://` remotes run your own `ssh` with `BatchMode=yes` and host-key checking on. The remote side (`tidepack serve --stdio`) never loads a key.
- `s3://` remotes need no Tidepack server anywhere. Ref updates are conditional writes, verified on AWS S3 and MinIO. Cloudflare R2 checks are still pending.
- `file://` remotes work on a mounted disk.
- Interrupted pushes resume. Pulls never overwrite your line: if both machines moved, yours is kept on a side ref.

### Safety and upkeep

- Everything stored is sealed with XChaCha20-Poly1305, Padmé-padded, and wrapped for each allowed key with [age](https://age-encryption.org). Object ids are keyed BLAKE3, so storage cannot confirm a known file is in your store.
- Every object read is hashed and checked against its id. Corruption or tampering is reported, never used silently.
- A push scans what is about to leave for credential shapes and blocks (exit 5) if it finds one. It sends nothing and never prints the secret.
- `tidepack verify` checks packs, trees, and refs. `--read-data` also re-reads every object.
- `gc` deletes packs only after a grace period, a fresh re-check, and no push in flight. `tidepack rekey` rewrites the kept history under a new master key.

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

## Install

With Homebrew:

```sh
brew install prawesh-12/tap/tidepack-cli
```

Or with Cargo, using the published lockfile:

```sh
cargo install tidepack-cli --locked
```

Or download the archive for your platform from the [v0.2.0 release](https://github.com/prawesh-12/tidepack/releases/tag/v0.2.0) and verify it before extracting:

```sh
tarball=tidepack-cli-x86_64-unknown-linux-gnu.tar.xz
sha256sum -c $tarball.sha256
gh attestation verify $tarball --repo prawesh-12/tidepack
tar -xJf $tarball
install -Dm755 tidepack-cli-x86_64-unknown-linux-gnu/tidepack "$HOME/.local/bin/tidepack"
```

The release also carries a CycloneDX software bill of materials and a shell installer. Read the installer before running it.

To build from a checkout, run `cargo install --locked --path crates/tidepack-cli` at the repository root. Run `tidepack doctor` to check your installation. For an SSH handoff, install Tidepack on both machines so the remote can run `tidepack serve --stdio`.

---

## A short tour

### Snapshot and undo

```sh
tidepack init
tidepack key add --recovery   # a recovery key, shown once; keep it somewhere safe
tidepack snap -m "before the refactor"
tidepack log                  # newest first
tidepack diff @               # what changed since the newest snapshot
tidepack restore @ --dry-run  # what a restore would change
tidepack restore @            # do it
```

`init` creates an encrypted store under `~/.local/share/tidepack/`, a key for this machine at `~/.config/tidepack/identity.txt` if there isn't one, and a `.tidepack.toml` that holds no secrets. To capture ignored folders such as `node_modules` or `target`, list them under `[include] ignored` in that file. Snapshots are named by `@` (newest), `@-N`, a ref name such as `main`, or the first 6 or more hex digits of an id. A snapshot also carries the agent's session files, trimmed to the last complete line so the conversation can be placed on another machine later. Tidepack never writes an agent's own databases. See [agent sessions](docs/formats/agent-sessions.md).

### Automatic snapshots from hooks

```sh
tidepack hooks install claude   # or: tidepack hooks install codex
# … the agent works …
tidepack restore @-1            # back to the snapshot before the newest one
```

### A second agent in parallel

```sh
tidepack fork experiment        # ../shop-api-experiment, on ref fork/experiment
```

Where the filesystem can clone files, the fork shares disk blocks with the original and is fast and small. Elsewhere files are copied. See [parallel agents](docs/guides/parallel-agents.md).

### Another machine

```sh
tidepack remote add devbox ssh://devbox
tidepack push   # only what is new is sent; an interrupted push resumes
tidepack pull
tidepack restore main
```

Remote URLs look like `ssh://[user@]host[:port][/path]`, `file:///abs/path` for a mounted disk, or `s3://bucket/prefix` for a bucket. Before anything leaves, a push scans for credential shapes, including inside captured agent transcripts, and blocks with exit code 5 if it finds one. It prints only a secret's first four characters and its length, and an allowed finding is still reported, so nothing passes silently. Let a false positive through for one push with `tidepack push --allow-secret 'path/glob'`, or for good under `[secrets] allow` in `.tidepack.toml`. See the [secret scan](docs/formats/secret-scan.md), [remotes](docs/guides/remotes.md), and [bucket layout](docs/formats/s3-layout.md).

Bucket credentials come from the usual `AWS_*` environment, never from `.tidepack.toml`. Plain-HTTP endpoints are refused except loopback test servers with `TIDEPACK_ALLOW_HTTP=1`. `tidepack doctor --remote <name>` prints the bucket hardening checks. Harden the bucket with versioning and Object Lock.

If both machines made snapshots since they last synced, `pull` keeps this machine's line on a side ref such as `main@laptop-1` and moves `main` to the remote's. Nothing is lost and nothing is merged. `tidepack diff main@laptop-1 main` shows the two lines, and you choose which to keep.

When you move between machines, one at a time owns the workspace. Run `tidepack take devbox` on the machine you are moving to, and `tidepack refs devbox` to see who owns what. Every change of owner raises the ref's fence number, so a machine you left behind is refused by that number, not by anyone's clock. Its snapshots are kept on a side ref, and the command exits 3. `take` refuses a live lease (7 days, renewed by pushes) unless you add `--force`. See [two machines, one workspace](docs/guides/two-machines.md).

### First handoff in 5 minutes

```sh
# on the laptop, in the workspace (you can already `ssh devbox`, and Tidepack is installed there):
tidepack pair devbox --ssh devbox        # let the devbox open this workspace; asks first
tidepack handoff devbox
# handed off 'shop-api' to devbox (snapshot 3fa9e1c0b2d4, 2.1 MB sent)
# on devbox run:
#     tidepack resume 7c1e0d9a4b2f48e6a1c3d5e7f9b0a2c4 --ref main
```

```sh
# on the devbox:
tidepack resume 7c1e0d9a4b2f48e6a1c3d5e7f9b0a2c4 --ref main
# resumed 'shop-api' at /home/me/code/shop-api (snapshot 3fa9e1c0b2d4)
# cd /home/me/code/shop-api && claude --resume 3b5f…
claude --resume 3b5f…                    # or: tidepack resume shop-api --launch
```

Bring it home when you're done. The laptop does not need to be reachable from the devbox:

```sh
# on the devbox, in the folder:
tidepack handoff --here

# on the laptop:
tidepack resume 7c1e0d9a4b2f48e6a1c3d5e7f9b0a2c4 --ref main
```

`pair`, `ready` and `--here` are new in v0.3.0. With v0.2.0, or for a machine you can't log in to, [add its key by hand](docs/guides/handoff.md#before-the-first-handoff).

The handoff snaps (with the agent's session), secret-scans, pushes only what is new, and releases ownership in the same compare-and-swap that moves the ref. Resuming pulls, claims the ref, restores the folder at whatever path this machine uses, and places the session with its recorded paths rewritten. The printed receiver command carries the full repository id and `--ref`; for a `file://` remote it assumes the other machine mounts the same path (change only the `--from` URL if not), for `s3://` the other machine needs its own bucket credentials, and for custom SSH storage it prints a `RECEIVER_URL` template to replace with a URL the receiver can reach. See [handoff](docs/guides/handoff.md).

### Cleaning up and checking a store

```sh
tidepack verify                       # quick: index, refs, and every tree
tidepack verify --read-data           # also re-reads and checks every byte
tidepack gc --dry-run                 # show what cleanup would do
tidepack gc                           # forget old snapshots, delete what nothing uses
tidepack gc --remote devbox           # clean a remote from here (run again after grace to sweep)
```

Retention keeps every ref head, the newest 50 snapshots, the newest in each of the last 48 hours and each of the last 30 days (tune under `[retention]` in `.tidepack.toml`). A pack nothing uses is deleted only after a 24 h grace period, a fresh re-check in the same run, and no push still in flight, so `gc` is safe to run while other machines push and hook snapshots land. `tidepack doctor` warns when a remote has not been cleaned in 30 days. To revoke a key someone knew, `tidepack rekey` rewrites the kept history under a new master key. See [gc and retention](docs/guides/gc-and-retention.md), [rekey](docs/guides/rekey.md), and [checking and repairing a store](docs/guides/check-and-repair.md).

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
