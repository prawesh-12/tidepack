# Tidepack

Tidepack snapshots your workspace files, the build folders you choose, and your Claude Code or Codex sessions. Use the `tidepack` CLI to restore a snapshot, fork it for a second agent, or hand it off through an SSH host, a mounted disk, or an S3-compatible bucket.

Think of it as an undo button and a suitcase for agent work. Snapshot before the agent starts, roll back any turn in one command, give a second agent its own copy, and push the whole thing to another machine, all without the storage ever seeing your files.

```sh
tidepack init                         # make this folder a workspace, with an encrypted store
tidepack snap -m "before the refactor"
# … the agent works …
tidepack status                       # what changed since the newest snapshot
tidepack restore @                    # put everything back (the current state is saved first)
tidepack push devbox                  # send the snapshots to another machine
```

For agents that stay running, install the per-turn hook instead of snapshotting by hand:

```sh
tidepack hooks install claude         # or: tidepack hooks install codex
# … the agent works …
tidepack restore @-1                  # undo its last turn, shell edits included
```

> **Status: pre-alpha.** The local engine, restore, fork, verification, push/pull over `ssh://`, `file://` and `s3://`, the secret scan, agent session capture, handoff and resume, ownership between machines, and garbage collection work and are tested (see [What works today](#what-works-today)). There are no release binaries yet, and the on-disk formats may still change before `v0.1.0`.

## What Tidepack promises

1. **Durable.** Once `snap` returns, the snapshot survives a crash or power loss.
2. **Exact.** A restore gives back byte-identical files, modes and symlinks.
3. **Checked.** Every object is authenticated and checked against its id when read. Corruption or tampering is reported, never used silently.
4. **No silent overwrites.** A push never moves a ref that someone else moved since you last read it. Conflicts end up on side refs, never merged.
5. **Safe to clean up.** `gc` never deletes data that a snapshot, or a push in progress, still needs.
6. **Private.** Everything stored is encrypted with your key. Storage can't read your files, their names or your folder layout, and can't change or roll back your data without Tidepack noticing.

What it doesn't do:

- capture running processes, open ports or databases
- merge concurrent edits
- run on Windows (Linux and macOS only, for now)
- stop storage from deleting your data (it notices; keep a versioned bucket or a second remote)
- understand agent session formats it hasn't seen (it copies them untouched and warns)

## What works today

| Area | Commands | State |
|---|---|---|
| Workspaces and snapshots | `init`, `snap`, `log`, `show`, `status`, `diff` | Works |
| Restore | `restore` (`--dry-run`, `--force`, `--durable`) | Works; saves the folder first so every restore can be undone |
| Keys | `key show`, `key add` (age recipient, `--recovery`, `--passphrase`), `key list`, `key remove` | Works |
| Checking a store | `verify` (`--read-data`, `--rebuild-index`) | Works; crash and power-loss tested |
| Parallel agents | `fork`, `doctor` | Works; uses copy-on-write clones where the filesystem has them |
| Remotes | `remote add/list/remove`, `push`, `pull`, `serve --stdio` over `ssh://` and `file://` | Works; interrupted pushes resume |
| Ownership between machines | `take`, `refs`; fencing, leases and side refs | Works; a stale machine can't overwrite the owner's work |
| Secret scan before a push | `push --allow-secret <glob>`, `[secrets] allow` in `.tidepack.toml` | Works; blocks the push (exit 5), sends nothing, never prints the secret |
| `s3://` remotes | `remote add`, `push`, `pull`, `doctor --remote` over HTTPS | Conditional writes verified on AWS S3 (`ap-south-1`, 2026-12-08) and MinIO. Cloudflare R2 check pending. |
| Agent sessions (Claude Code, Codex) | captured by every `snap` (disable per agent in `[agents]`), imported with working-folder fields rewritten | Works; capture and placement are tested per recorded version |
| Hand-off and resume on another machine | `handoff`, `resume [--from] [--to] [--launch]` | Works over `ssh://`, `file://` and `s3://`; sessions placed and paths rewritten |
| Automatic snapshots from agent hooks | `hooks install/uninstall/status`, `snap --hook` | Works for Claude Code and Codex; always exits 0, logs to `hook.log` |
| Garbage collection and rekey | `gc`, `gc --remote`, `gc --all-remotes`, `rekey` | Works; retention keeps the newest 50 snapshots, one per hour for 48 hours and one per day for 30 days, packs wait out a 24 h grace period before deletion |
| Release binaries, signed and reproducible | | Planned |

## Install

There are no release binaries yet, so build it from source. You need Rust 1.100 (the exact toolchain is pinned in `rust-toolchain.toml`, so `rustup` picks it up by itself).

```sh
git clone https://github.com/prawesh-12/tidepack
cd tidepack
cargo install --locked --path crates/tidepack-cli
tidepack doctor          # checks this machine: filesystems, clones, permissions, ssh
```

To push over SSH, install `tidepack` on the other machine too. Push starts `tidepack serve --stdio` there, much as git runs `git-receive-pack`.

Release binaries (Linux x86_64/arm64, macOS arm64) ship with the first release tag; verify before you trust them. A downloaded binary is only as trustworthy as its provenance:

```sh
sha256sum -c tidepack-cli-x86_64-unknown-linux-gnu.tar.xz.sha256
gh attestation verify tidepack-cli-x86_64-unknown-linux-gnu.tar.xz --repo prawesh-12/tidepack
```

The release workflow attests the platform archives, embeds a dependency list in each executable with cargo-auditable, and uploads a separate CycloneDX file for the CLI. You can also install with Cargo or Homebrew.

```sh
cargo install tidepack-cli --locked
brew install prawesh-12/tap/tidepack-cli    # Available after the first formula release
```

There is also a `curl … | sh` shell installer on each release page. Read the script first (it is short, and this is a tool that guards your secrets), then run it.

## A short tour

### Snapshot and undo

```sh
cd ~/code/shop-api
tidepack init
tidepack key add --recovery          # a recovery key, shown once; keep it somewhere safe

tidepack snap -m "before the refactor"
tidepack log                         # newest first
tidepack diff @                      # what changed since the newest snapshot, one line per path
tidepack restore @ --dry-run         # what a restore would change
tidepack restore @                   # do it
```

`init` creates an encrypted store under `~/.local/share/tidepack/` and a key for this machine at `~/.config/tidepack/identity.txt` if there isn't one. It also writes `.tidepack.toml`, which holds no secrets.

By default a snapshot holds what git would track, untracked files, and `.git/` itself. To also capture ignored folders such as `node_modules` or `target`, list them in `.tidepack.toml`:

```toml
[include]
ignored = ["node_modules", "target", ".venv"]
```

Secrets such as `.env` files and private keys are always left out. `tidepack snap --show-excluded` lists what was left out and why.

A snapshot also carries the agent's own session files for this workspace. Tidepack reads Claude Code's transcript folder or Codex's rollout files stably, trimmed to the last complete line, so the conversation can be placed on another machine later. Tidepack never writes an agent's own databases, and on import it rewrites only the recorded working-folder fields, never message text. Turn either adapter off in `.tidepack.toml` with `[agents] claude = false` or `codex = false`. See [agent sessions](docs/formats/agent-sessions.md).

Snapshots are named by `@` (the newest), `@-N` (N before it), a ref name such as `main`, or the first 6 or more hex digits of an id.

### A second agent in parallel

```sh
tidepack fork experiment             # ../shop-api-experiment, on ref fork/experiment
```

The fork shares disk blocks with the original wherever the filesystem can clone files (btrfs, XFS with `reflink=1`, bcachefs), so it is fast and small. Elsewhere files are copied.

### Another machine

```sh
tidepack remote add devbox ssh://devbox
tidepack push                        # only what's new is sent; an interrupted push resumes
# on devbox, or on a third machine that was given access with `tidepack key add age1…`:
tidepack pull
tidepack restore main
```

Before anything leaves, a push scans what's new for credential shapes (API keys, private keys, passwords embedded in URLs, including inside captured agent transcripts) and blocks with exit code 5 if it finds one. It sends nothing and never prints the secret, only its first four characters and length. Built-in excludes keep files such as `.env` out of snapshots. The scan catches the token pasted into a normal file. A false positive can be let through for one push with `tidepack push --allow-secret 'path/glob'`, or for good in `.tidepack.toml`:

```toml
[secrets]
allow = ["test/fixtures/**"]
```

An allowed finding is still reported, so nothing passes silently. Anything allowed through is still stored encrypted; the scan stops secrets travelling to every machine holding a key for the workspace. See [secret scan](docs/formats/secret-scan.md).

Remote URLs look like `ssh://[user@]host[:port][/path]` (`/~/path` is under your home there), `file:///abs/path` for a mounted disk, or `s3://bucket/prefix` for a bucket (AWS S3, Cloudflare R2, MinIO). A bucket remote runs no Tidepack server anywhere: ref updates are conditional writes, so two machines pushing at once can't overwrite each other. Credentials come from the usual `AWS_*` environment, never from `.tidepack.toml`; plain-HTTP endpoints are refused except loopback test servers with `TIDEPACK_ALLOW_HTTP=1`. Harden the bucket with versioning and Object Lock. `tidepack doctor --remote <name>` prints the checks. See [bucket layout](docs/formats/s3-layout.md) and [remotes](docs/guides/remotes.md). Tidepack runs your own `ssh` with `BatchMode=yes`, so `~/.ssh/config` applies and host-key checking is never turned off. Set `TIDEPACK_SSH_COMMAND` to use a different command, as you would `GIT_SSH_COMMAND`.

If both machines made snapshots since they last synced, `pull` keeps this machine's line on a side ref such as `main@laptop-1` and moves `main` to the remote's. Nothing is lost.

### Using two machines

When you move between a laptop and a devbox, one machine at a time is in charge of the workspace. Run `tidepack take` on the machine you're moving to:

```sh
tidepack take devbox                 # this machine now owns main on devbox
tidepack refs devbox                 # who owns what, with every record checked
```

Every change of owner raises a number on the ref, its **fence**. A machine that was in charge before (say, an agent still running on the laptop you left) still carries the old fence, so its push is refused by that number, not by anyone's clock. Its snapshot isn't thrown away: it's kept under a side ref such as `main@laptop-1`, the command exits with code 3, and from then on that machine's snapshots go to the side ref too, with a warning. The owner's `main` never moves underneath it.

Nothing is merged. `tidepack diff main@laptop-1 main` shows the two lines, and you choose which to keep. `take` refuses to take a ref from a machine whose lease (7 days, renewed by its pushes) is still live unless you add `--force`, and it names that machine. See [two machines, one workspace](docs/guides/two-machines.md).

### First handoff in 5 minutes

[Watch Codex resume a laptop conversation on EC2 and recall the build result (23-second video).](docs/media/codex-resume-on-ec2.mp4)

```sh
# on the devbox, once:
tidepack key show                        # note the age1pq1… recipient it prints

# on the laptop, in the workspace:
tidepack key add age1pq1…                # let the devbox open this store
tidepack remote add devbox ssh://devbox
tidepack handoff devbox
# handed off 'shop-api' to devbox (snapshot 3fa9e1c0b2d4, 2.1 MB sent)
# on devbox run:
#     tidepack resume shop-api
```

```sh
# on the devbox:
tidepack resume shop-api
# resumed 'shop-api' at /home/me/code/shop-api (snapshot 3fa9e1c0b2d4)
# cd /home/me/code/shop-api && claude --resume 3b5f…
claude --resume 3b5f…                    # or: tidepack resume shop-api --launch
```

The handoff snaps (with the agent's session), secret-scans, pushes only what's new, and releases ownership in the same compare-and-swap that moves the ref. Resuming pulls, claims the ref, restores the folder at whatever path this machine uses, and places the session with its recorded paths rewritten. The printed command continues the same conversation. With a bucket instead of a machine, the remote is `s3://bucket/prefix` and the resume line gains `--from s3://bucket/prefix` when the other side has no store yet. Coming back is the same two commands in reverse. See [handoff](docs/guides/handoff.md).

### Cleaning up

```sh
tidepack gc                  # forget old snapshots, delete what nothing uses
tidepack gc --dry-run        # show what would happen first
tidepack gc --remote devbox  # clean a remote from here (the remote never holds a key)
```

Retention keeps every ref head, the newest 50 snapshots, the newest in each of the last 48 hours and each of the last 30 days (tune under `[retention]` in `.tidepack.toml`). A pack nothing uses is only deleted after a 24 h grace period, a fresh re-check in the same run, and no push still in flight that might reference it. Gc is therefore safe to run while other machines push and hook snapshots land. Run it again after the grace period to actually free the space. A remote is cleaned from any machine holding a key with `tidepack gc --remote <name>` (run it twice, one run to mark and a later one to sweep), or all of them with `--all-remotes`; `tidepack doctor` warns when a remote hasn't been cleaned in 30 days. To revoke a key that someone knew, `tidepack rekey` rewrites the kept history under a new master key. See [gc and retention](docs/guides/gc-and-retention.md) and [rekey](docs/guides/rekey.md).

### Checking a store

```sh
tidepack verify                      # quick: index, refs and every tree
tidepack verify --read-data          # also re-reads and checks every byte
tidepack verify --rebuild-index      # rebuild meta.db from the packs, then check
```

### Performance, honestly

Measured on the reference laptop (i5-12450H, 15 GiB, NVMe ext4, AC power) with `bench/run.sh`; full tables, competitor runs and raw JSON are in [bench/results](bench/results/2026-12-06-prawesh-asus-vivobook.md):

| Workspace | First snap | Next snap (1 file) | Store / folder | Second push | Restore to empty | Fork (vs `git worktree`) |
|---|---|---|---|---|---|---|
| Next.js + `node_modules` | 2.7 s | 235 ms | 0.32× | 0.003% | 1.3 s | 1.2 s (vs 19 ms) |
| Rust project + `target/` | 1.4 s | 75 ms | 0.29× | 0.010% | 252 ms | 103 ms (vs 19 ms) |
| Python + `.venv` | 0.9 s | 118 ms | 0.69× | 0.021% | 177 ms | 2.8 s (vs 26 ms) |

Where Tidepack loses, in one breath: chunking big files runs at 77 MB/s per core against FastCDC's ~2,356 MB/s (keyed boundaries are the price; a hook snap after a 100 MB binary rewrite takes 9.5 s), first snaps trail rsync's raw first transfer, and on filesystems without reflinks a fork is a full copy while `git worktree` shares its object store. Where it wins: second pushes send kilobytes where rsync resends tens to hundreds of KiB, keyed ids cost nothing measurable over plain BLAKE3, and sealing plus padding adds 3.3% against a 12% bound. The [results file](bench/results/2026-12-06-prawesh-asus-vivobook.md) has the details, including exactly those losses.

### For scripts

Every command takes `--json` and then prints exactly one JSON object on stdout. Logs go to stderr. Exit codes are fixed:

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

## Security model

Tidepack treats SSH hosts, mounted disks and S3-compatible buckets as **untrusted storage**.

- **Always encrypted.** Objects, trees, pack footers and ref names are sealed with XChaCha20-Poly1305, and their lengths are Padmé-padded. The repository key is wrapped for each allowed key with [age](https://age-encryption.org), so machines, recovery keys and passphrases are just age recipients.
- **Keyed ids.** Object ids are keyed BLAKE3. Someone without the key can't confirm that a known file is in your store, and large files are split with a keyed content-defined chunker so chunk boundaries don't leak content either.
- **Checked on every read.** Every object is hashed and compared with its id. Refs from a remote are authenticated and checked for rollback against what this machine saw last.
- **`serve` never sees a key.** The remote side only stores and returns sealed bytes. It reaches files only through no-follow descriptors, can run `--read-only`, and can be locked to one command in `authorized_keys` ([storage box guide](docs/guides/storage-box.md)).
- **Restore stays inside the workspace.** Every restore write goes through an `openat`-style root that never follows symlinks.
- **Secrets stay out of the open.** Keys and passphrases never appear in arguments, environment variables, logs, errors or debug output.

Read [docs/security.md](docs/security.md) for the threat model. To report a vulnerability, see [SECURITY.md](SECURITY.md).

## How it works

```mermaid
flowchart LR
    WS[workspace folder] -->|scan + stat cache| SCAN[tidepack-scan]
    SCAN --> ENG[tidepack-engine<br/>snapshot builder]
    ENG -->|chunk, compress, seal| STORE[(tidepack-store<br/>packs + meta.db)]
    STORE --> REST[tidepack-restore<br/>SafeRoot writes]
    REST --> WS
    STORE <--> TR[tidepack-transport]
    TR <-->|SSH, file or S3| REMOTE[(remote store<br/>untrusted)]
```

- File contents are chunked, compressed with zstd, sealed and written into **pack files**. Metadata (refs, the object index, the stat cache) lives in one SQLite database per store, `meta.db`.
- A snapshot becomes real in **one SQLite transaction**, and only after its packs are fsynced and renamed into place. Data goes first and the pointer last, so a crash leaves either the old state or the new one, never half of each.
- Refs move only by **compare-and-swap**. When two machines race, the loser's work goes to a side ref instead of being overwritten.
- Push and pull plan with trees first. They send whole packs when most of a pack is needed and single objects otherwise, and resume from what already landed.

[docs/architecture.md](docs/architecture.md) has the full picture, and [docs/adr/](docs/adr/README.md) records each decision and why it was made.

## Neighbours

Tidepack sits next to tools that solve adjacent problems; pick by the job, not by loyalty:

- **[graft](https://github.com/projekt11th/graft).** Parallel agent workspaces on reflink filesystems. If your disk clones blocks and you mainly want many cheap copies of one tree, graft is purpose-built. Tidepack's forks are the same idea plus encrypted history you can push.
- **Mutagen.** Continuous two-way sync between machines (files only, always-on). Choose it when two live folders must mirror each other constantly; choose Tidepack when you want named, restorable snapshots that travel.
- **restic / rustic.** Mature encrypted backup with deduplication and repositories you can prune, forget and check. Choose them for backing up volumes and servers; Tidepack's niche is agent-workspace undo and handoff, with sessions carried along. (Our benchmarks compare against restic fairly, defaults and all.)
- **BranchFS / AgentFS.** Filesystem-level branching experiments. Interesting if you want divergence enforced by the filesystem itself rather than by a tool above it.

## Repository layout

| Crate | What it does |
|---|---|
| `tidepack-core` | The object model and its hand-written canonical byte encoding |
| `tidepack-chunk` | Keyed content-defined chunking, hashing and compression |
| `tidepack-store` | Keys and sealing, the pack format, `meta.db`, the single writer, verify |
| `tidepack-scan` | The workspace walk, include and exclude rules, the stat cache |
| `tidepack-engine` | Builds snapshots with parallel reads and bottom-up trees |
| `tidepack-restore` | Safe restore, plan-then-apply, diff, fork |
| `tidepack-transport` | Push and pull over `ssh://`, `file://` and `s3://`, plus the `serve` protocol (the only async crate) |
| `tidepack-agents` | Captures and imports Claude Code transcripts and Codex rollout files |
| `tidepack-cli` | The `tidepack` binary |
| `tidepack-testkit` | The shared test harness (`TestEnv`, fixtures, fixed test keys) |
| `tests/` | End-to-end tests that run the real binary, including fake and real (Docker) SSH |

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
- Byte formats, the SQL schema, protocol messages and exit codes are pinned in [docs/formats/](docs/formats/README.md). Change the spec first, then the code.
- Tests never touch your real `~/.local/share/tidepack`, `~/.claude`, `~/.codex` or identity file. Every test that touches a store goes through `TestEnv`.
- A new dependency needs a reason and a licence check (no GPL or AGPL).

[CLAUDE.md](CLAUDE.md) and [AGENTS.md](AGENTS.md) hold the full working rules for contributors, human or agent.

## Documentation

- [Architecture](docs/architecture.md), [security](docs/security.md) and [decisions (ADRs)](docs/adr/README.md)
- [Formats](docs/formats/README.md): object encoding, chunking, encryption, packs, `meta.db`, the wire protocol, restore, verify, workspace config, exit codes
- Guides: [your first undo](docs/guides/first-undo.md), [parallel agents](docs/guides/parallel-agents.md), [remotes](docs/guides/remotes.md), [two machines, one workspace](docs/guides/two-machines.md), [a locked-down storage box](docs/guides/storage-box.md), [checking and repairing a store](docs/guides/check-and-repair.md), [gc and retention](docs/guides/gc-and-retention.md), [rekey](docs/guides/rekey.md)

## Licence

Maintained by [prawesh-12](https://github.com/prawesh-12).

Licensed under either of the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)) or the MIT licence ([LICENSE-MIT](LICENSE-MIT)), at your option.
