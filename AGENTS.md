# Tidepack: instructions for Codex and other agents

**Read [CLAUDE.md](CLAUDE.md) in full before doing anything.** It's the one set of instructions for every agent in this repo: what Tidepack is, the layer-by-layer workflow, commands, rules and gotchas.

This file exists only because Codex looks for `AGENTS.md`. Don't add instructions here; add them to `CLAUDE.md`, so the two never drift apart.

**Skills:** the two skills `CLAUDE.md` tells you to use (`rust-best-practices` for Rust code, `test-audit` for any test work) live in `.claude/skills/`. `.agents/skills/` holds symlinks to them, so Codex finds them too. Use them the same way `CLAUDE.md` describes.

**No AI attribution:** don't add `Co-authored-by: Codex <noreply@openai.com>` (or any agent trailer, or a "Generated with …" line) to commit messages or PR descriptions. `.githooks/commit-msg` strips them anyway once `git config core.hooksPath .githooks` is set.

**One difference for Codex:** Claude Code runs a format and lint check automatically when it finishes a turn (`.claude/hooks/stop-check.sh`). That hook doesn't run for you, so run the same check yourself before you finish:

```bash
cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings
```
