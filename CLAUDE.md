# Tidepack

A command-line tool, `tidepack`, that snapshots a coding agent's whole workspace (files, chosen build folders, the agent's session), restores it, forks it, and hands it off between machines over SSH or S3. The product is the CLI; Rust is the language it's written in.

- **How it works and why:** [`docs/`](docs/README.md): [architecture](docs/architecture.md), [decisions (ADRs)](docs/adr/README.md), [formats](docs/formats/README.md).
- **The build plan:** `extras/implementation/00_README.md`. `extras/` is the maintainer's private planning folder: git-ignored, never pushed, and missing from public clones. If it isn't there, work from `docs/` and the issue you were given, and skip the plan-only items below.

## Public `docs/` vs private `extras/`
- **`docs/` is public** and is committed. It holds everything a contributor or user needs: architecture, ADRs, format specs, guides, diagrams.
- **`extras/` is private** (design notes, the build plan, task lists). Nothing in it is ever committed.
- **No committed file may link to or depend on `extras/`.** Naming it in plain text, as here, is fine. When plan content is needed publicly, rewrite it for `docs/`; don't copy planning notes, task lists or personal notes.
- Keep `docs/` true to the code in the same pull request:
  - a new architectural decision gets an ADR (copy `docs/adr/0000-template.md`);
  - a 🔒 spec that ships gets its page in `docs/formats/`, and from then on that page is the source of truth;
  - a change to the crate layout or data flow updates `docs/architecture.md` and its Mermaid diagrams;
  - a feature that ships gets its guide in `docs/guides/`.

## How to work in this repo
1. Open `extras/implementation/00_README.md` (if present). Find the first plan file not ticked in **Progress**.
2. Read that plan file top to bottom before writing code. Do its **Tasks** in order. Each task names a test: write it, make it pass, then move on.
3. Stay inside the plan file's in-scope list. Don't build anything from a later plan file early.
4. A plan file is done only when every box in its **Done checklist** is ticked and the full test suite passes. Then tick it in Progress.
5. Specs marked 🔒 (byte formats, SQL schema, protocol messages, exit codes, paths) are pinned. To change one: edit the spec first (the `docs/formats/` page once that part has shipped, otherwise the plan file), add a row to the change log in `00_README.md`, add an ADR if it's a new decision, then change the code. Never change a format silently.
6. A Stop hook (`.claude/hooks/stop-check.sh`, set up in `.claude/settings.json`) won't let you finish a turn while `cargo fmt --check` or `clippy -D warnings` fails. Fix the code; don't bypass the hook. When a lint really doesn't apply, use `#[expect(lint, reason = "…")]`, never a bare `#[allow]`. Under any other harness the same gate is yours to run: before calling work done, run fmt/clippy/tests/`cargo deny` yourself and report exactly what ran — including whether slow tests (gc/sync changes) and Docker e2e (transport changes) ran; the ordinary suite skips tests marked for slow or Docker runs.
7. Not sure about a format or a rule? Check `docs/formats/` and `docs/adr/`, then `grep -rn "🔒" extras/implementation/`. Still unsure: ask, don't guess, and write the answer into the right file.

## Skills (in `.claude/skills/`; use them, don't skip them)
| When you are… | Use | What it decides |
|---|---|---|
| writing, changing or reviewing Rust code | `rust-best-practices` | ownership, errors, lints, dispatch, comments. Read only the chapter you need |
| writing, changing, reviewing or deleting **any** test | `test-audit` | run its authoring gate (questions 1.1–1.4 and the junk-pattern list) before each test; its "Tidepack" section says how it fits the plan files |

- Load the skill **before** the work, not after.
- Order of authority: this file and the current plan file, then the skills' "Tidepack" sections, then the rest of the skills.
- If a planned test in a plan file fails the test-audit gate, don't write it. Fold it into the test that owns the contract, update that file's Tests table, and add a change-log row.

## Commands
```bash
cargo build --workspace
cargo nextest run --workspace                         # ordinary tests (or: cargo test --workspace)
cargo nextest run -p tidepack-store pack::            # one crate / module
cargo test -p tidepack-core -- --exact encoding::tests::empty_tree_bytes   # one test
.github/scripts/test-suite.sh slow                    # ordinary tests, extended properties and slow cases
cargo nextest run -p tidepack-e2e --features failpoints crash_at_each_failpoint
.github/scripts/test-suite.sh docker                  # real sshd and MinIO through Toxiproxy
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo deny check
```

## Commits and pull requests
- **No AI attribution anywhere:** no `Co-Authored-By` trailer for Claude, Codex or any agent, and no "Generated with …" line, in commit messages or PR descriptions. (`.claude/settings.json` sets `attribution` to empty; `.githooks/commit-msg` strips any that slip through.)
- After `git init` or a fresh clone, run once: `git config core.hooksPath .githooks`.
- Commit only when asked. Message: `<crate or area>: <what changed>` in the imperative, then why in the body.

## Rules that never bend
- **Data first, pointer last.** Packs are fsynced and renamed (and the folder fsynced) before the one SQLite transaction that makes a snapshot exist.
- **Every object read is hashed and checked against its id.** Corruption is an error, never a warning.
- **Refs move only by compare-and-swap.** Nothing is overwritten or merged silently; conflicts go to side refs.
- **gc deletes only on three proofs:** grace passed, a fresh mark finds nothing live, and no upload lease is active — rechecked under the store lock (S3: tombstone first, delete on a later sweep). Pushes renew leases by background heartbeat, abort uncommitted if the heartbeat dies, and re-verify pack presence before moving a ref.
- **The secret scan sees every path.** Never skip content because its tree or blob was seen at another path: identical content is scanned once and reported at every path. Prefer finding fingerprints over path globs when allowlisting.
- **Restore never writes outside the workspace.** All writes in `tidepack-restore` go through `SafeRoot` (openat-style, no symlink following).
- **Never write an agent's own databases** (Codex `state_*.sqlite` etc.). Session files are copied, never edited in place.
- **The hook command (`snap --hook`) always exits 0 and prints nothing on stdout.**
- **Security ([`docs/security.md`](docs/security.md)):** every remote is untrusted storage and `serve` never loads a key; encryption is always on; ids are keyed BLAKE3 (`blake3::hash` is never an object id); big files use the keyed Chk-PHTE chunker, never FastCDC or a home-made "keyed" variant; everything sealed is Padmé-padded; no home-made cryptography (a new construction or crypto dependency needs an ADR); refs from remotes are checked for rollback; secrets never go in argv, env, logs, errors or `Debug`.

## Code conventions
- Rust stable (pinned in `rust-toolchain.toml`), edition 2024, `#![forbid(unsafe_code)]` everywhere.
- Local engine is synchronous (threads, rayon, crossbeam). Only `tidepack-transport` is async (tokio).
- `thiserror` in libraries, `anyhow` only in `tidepack-cli`. User-facing errors say what to do next (`error:` + `hint:`).
- File names and workspace paths are raw bytes (`Vec<u8>`), never `String`, never Unicode-normalised.
- Object encodings are hand-written. Never derive them with serde/bincode/postcard.
- No new dependency without saying why (in the change log, and in the pull request). Check licences with `cargo deny` (no AGPL/GPL).
- Logs via `tracing` to stderr. stdout is for command output and `--json` only.

## Testing rules
- Every test that touches a store uses `TestEnv` from `tidepack-testkit`. Never `std::env::set_var` in tests; pass `Paths`, set env vars only on child `Command`s.
- Tests must never touch the real `~/.local/share/tidepack`, `~/.claude`, `~/.codex` or the user's identity file.
- Fake secrets in tests are built at runtime from pieces, never written as literals (GitHub push protection and our own scanner would flag them).
- New behaviour gets an EARS acceptance line in its plan file and a named test that passes the `test-audit` gate.
- `insta` snapshots only for byte and output contracts (golden encodings, `--json` shapes, merged hook JSON), never for internal values.

## Gotchas (each one has bitten someone)
- SQLite: `auto_vacuum = INCREMENTAL` must be set **before** the first `CREATE TABLE`. `offset` is a keyword, hence `pack_offset`. Write transactions use `BEGIN IMMEDIATE`.
- Flush a `BufWriter` (`into_inner()?`) before `sync_all()`, or the last buffer isn't synced. Use `sync_all` (it's `F_FULLFSYNC` on macOS).
- `ignore` crate overrides: one whitelist glob ignores everything else. Forced includes use a second walk instead.
- Object ids need the repository key: pass `&RepoKeys` down; tests use the `testkit` feature's fixed keys, which must never reach a release build.
- `object_store` `LocalFileSystem` doesn't support `PutMode::Update`; use `InMemory` for CAS unit tests.
- The MinIO images on Docker Hub are gone (the repo is archived). Use `cgr.dev/chainguard/minio`.
- Claude Code's home is `$CLAUDE_CONFIG_DIR` if set; Codex's is `$CODEX_HOME`. Don't hard-code `~/.claude` or `~/.codex`.
- Agent session formats change between versions: keep fixtures per version, and copy unknown formats untouched.

## Keep this file short
Only commands, rules and gotchas that apply to most sessions. Plan-specific detail belongs in the plan files; design detail belongs in `docs/`. If you correct the same mistake twice, add one line under Gotchas.
