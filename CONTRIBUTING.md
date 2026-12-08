# Contributing to Tidepack

Thanks for stopping by. Tidepack is pre-alpha, single-maintainer software, and contributions are welcome within that reality: small, focused, well-tested changes land fastest. This file explains how to set up, what the gates are, and the rules that do not bend. The full rulebook lives in [CLAUDE.md](CLAUDE.md); this file is the readable version. If the two ever disagree, CLAUDE.md wins.

## Finding ways to help

- **Bugs, docs, and tests** are always welcome. Search the issue tracker and open pull requests first, so you do not duplicate work already in review.
- **Features and design changes:** open an issue before writing code. Tidepack handles people's data, and its formats and safety rules are pinned on purpose (see below). A short design discussion first saves everyone a rewrite.
- If you are generally exploring, look for issues labeled as good first contributions. State in the issue that you are working on it, so nobody else starts the same fix.

## Setting up

Tidepack is Rust. Install the toolchain with [rustup](https://www.rust-lang.org/tools/install); the repo pins an exact channel (with `rustfmt` and `clippy`) in `rust-toolchain.toml`, and rustup will pick it up automatically.

```sh
git clone https://github.com/prawesh-12/tidepack.git
cd tidepack
git config core.hooksPath .githooks   # one-time: commit message checks
cargo build --workspace
```

That hook also strips AI attribution trailers from commit messages. That is intentional, not a bug: see [commits and pull requests](#commits-and-pull-requests).

Two tools are optional but recommended:

- [`cargo-nextest`](https://nexte.st/): faster test runner. `cargo test --workspace` works too.
- Docker: only needed for the Docker end-to-end suite (real `sshd` and MinIO). The ordinary test suite skips it.

## Making changes

1. Branch from `main`. Keep the change to one topic.
2. Write the change, with tests (see [testing](#testing)).
3. Update `docs/` in the same pull request when behavior, formats, or user-facing commands change. Docs that lag the code are a bug here.
4. Run the checks below and make sure they pass.
5. Open the pull request with a summary: what changed, why, how you tested it, and anything reviewers should look at closely. Link the issue it addresses. Human or machine, the author owns the change, so write the summary in your own words after reviewing the diff yourself.

### Checks before opening a PR

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace          # or: cargo test --workspace
cargo deny check                       # licences and advisories
```

Run the extended suites when your change touches their area, and say in the PR whether they ran:

```sh
.github/scripts/test-suite.sh slow     # gc/sync changes, extended properties
cargo nextest run -p tidepack-e2e --features failpoints crash_at_each_failpoint
.github/scripts/test-suite.sh docker   # transport changes (real sshd + MinIO)
```

CI runs the same gates, but running them locally first saves a round trip. If a lint truly does not apply, use `#[expect(lint, reason = "…")]` with a reason. Never add a bare `#[allow]` to silence a warning.

## Rules that never bend

These come from [CLAUDE.md](CLAUDE.md), which has the full list and the reasoning. The short version:

- **Data first, pointer last.** Packs are fsynced and renamed (folder fsynced too) before the one SQLite transaction that makes a snapshot exist.
- **Refs move only by compare-and-swap.** No silent overwrites or merges. Conflicts go to side refs.
- **gc deletes only on three proofs:** grace passed, a fresh mark finds nothing live, and no upload lease is active, rechecked under the lock (tombstone first on S3).
- **The secret scan sees every path.** Identical content at a new path still gets scanned and reported at that path.
- **Restore never writes outside the workspace.** All restore writes go through `SafeRoot` (openat-style, no symlink following).
- **Never write an agent's own databases** (Codex `state_*.sqlite`, etc.). Session files are copied, never edited in place.
- **The hook command (`snap --hook`) always exits 0 and prints nothing on stdout.**
- **Security:** encryption is always on; object ids are keyed BLAKE3 (`blake3::hash` is never an object id); big files use the keyed Chk-PHTE chunker; everything sealed is Padmé-padded; no home-made cryptography. A new crypto construction or dependency needs an [ADR](docs/adr/README.md) first. Secrets and keys never appear in argv, env, logs, errors, or `Debug` output.
- **Pinned specs change spec-first.** Byte formats, the SQL schema, protocol messages, and exit codes in [docs/formats/](docs/formats/README.md) are contracts. Edit the spec, add an ADR if it is a decision, then change the code. Never change a format silently.
- **Code conventions:** `#![forbid(unsafe_code)]` everywhere, Rust stable, edition 2024. `thiserror` in libraries, `anyhow` only in the CLI. User-facing errors say what to do next (`error:` + `hint:`). File names and paths are raw bytes, never `String`, never normalized. No new dependency without saying why (and `cargo deny check` must pass: no AGPL/GPL).

## Testing

Tests are part of the change, not an afterthought. House rules:

- Every test that touches a store uses `TestEnv` from `tidepack-testkit`. Never `std::env::set_var` in tests; pass `Paths` and set env vars only on child `Command`s.
- Tests must never touch the real `~/.local/share/tidepack`, `~/.claude`, `~/.codex`, or the user's identity file.
- Fake secrets in tests are built at runtime from pieces, never written as literals.
- `insta` snapshots only for byte and output contracts (golden encodings, `--json` shapes, merged hook JSON), never for internal values.
- New behavior gets a test that would fail without the change. If a change is only a refactor, say so in the PR and show the suite staying green.

## Commits and pull requests

- One topic per PR. Small beats clever.
- Commit message: `<crate or area>: <what changed>` in the imperative, then why in the body if it is not obvious.
- **No AI attribution anywhere.** No `Co-authored-by` agent trailers, no "Generated with …" lines, in commit messages or PR descriptions. The commit-msg hook strips them anyway.
- Keep docs, tests, and code in the same PR. A code change without its guide or spec update will be sent back.
- Expect review rounds. Address comments by pushing fixes, and resolve threads once handled.

## Working with AI agents

A lot of Tidepack's development happens with coding agents, and the repo is set up for that. This section is the contract.

- **[CLAUDE.md](CLAUDE.md) is the single instruction file** for every agent. [AGENTS.md](AGENTS.md) exists only because some tools look for it by that name, and it points back to CLAUDE.md. Read CLAUDE.md in full before changing anything. Do not add instructions to AGENTS.md; add them to CLAUDE.md.
- **Skills ship with the repo.** `.claude/skills/` holds `rust-best-practices` (for Rust code) and `test-audit` (for any test work); `.agents/skills/` symlinks them for tools that look there. Use them the way CLAUDE.md describes. Load the skill before the work, not after.
- **Run the gates yourself.** Before calling work done, run format, clippy, and the relevant tests under your own harness, and report exactly what ran, including whether the slow and Docker suites ran. The ordinary suite skips slow and Docker tests, so "tests pass" without saying which suite is not an answer.
- **Ask, don't guess.** If a format or a rule is unclear, check `docs/formats/` and `docs/adr/` first. Still unsure: ask the maintainer, and write the answer into the right file.
- **Stay in scope.** Do not build features from later stages of the plan early. One change at a time.
- **No attribution, ever.** Same rule as for humans: no agent trailers in commits or PR descriptions.
- **The author owns AI-assisted work.** If you used an agent, review the diff line by line, run the gates, and be able to explain every change in the PR summary. "The agent wrote it" is not a review answer.

## Reporting bugs and security issues

For bugs, open an issue with:

- What you ran, and ideally a minimal reproduction (commands, workspace shape).
- `tidepack --version` output and your OS/filesystem (reflink support changes fork behavior).
- `tidepack doctor` output if the problem looks like setup or store health.
- For transport bugs, which transport (`ssh://`, `file://`, `s3://`) and whether the push was interrupted.

For security vulnerabilities, **do not open a public issue**. Follow [SECURITY.md](SECURITY.md): report privately through GitHub's vulnerability reporting. A way around anything listed as protected in [docs/security.md](docs/security.md) is in scope, as is any crash or panic on input read from a pack, a remote, or an agent session file.

## Documentation

Public docs live in [`docs/`](docs/README.md) and ship with the code. Keep them true in the same PR: a shipped feature gets its guide, a format change updates its spec page, a decision gets an ADR (copy `docs/adr/0000-template.md`). Links in committed files must never point at private planning material.

Thanks for helping make agents safe to undo.
