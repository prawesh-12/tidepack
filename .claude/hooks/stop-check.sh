#!/usr/bin/env bash
# Claude Code Stop hook: before Claude finishes a turn, the code must be formatted and lint-clean.
# Exit 2 blocks the stop and shows stderr to Claude, so it fixes the problem first.
# Docs: https://code.claude.com/docs/en/hooks (Stop event, exit code 2)
set -u

input=$(cat)

# Claude already got one blocked stop this turn: let it finish, so a problem it can't fix never loops forever.
if printf '%s' "$input" | grep -Eq '"stop_hook_active"[[:space:]]*:[[:space:]]*true'; then
  exit 0
fi

cd "${CLAUDE_PROJECT_DIR:-.}" || exit 0

# extras/ is private and git-ignored, so a link to it from any committed file is broken for everyone else.
if links=$(grep -rEn --include='*.md' --exclude-dir=extras --exclude-dir=target --exclude-dir=.git \
    '\]\((\./|(\.\./)+)?extras/' . 2>/dev/null) && [ -n "$links" ]; then
  echo "Stop blocked: these files link into the private extras/ folder. Link to docs/ instead, or name the path in plain text:" >&2
  printf '%s\n' "$links" | head -n 20 >&2
  exit 2
fi

# Before the workspace is scaffolded there's no Cargo.toml yet, so there's nothing to check.
[ -f Cargo.toml ] || exit 0
command -v cargo >/dev/null 2>&1 || exit 0

if ! out=$(cargo fmt --all --check 2>&1); then
  echo "Stop blocked: 'cargo fmt --all --check' failed. Run 'cargo fmt --all', then finish." >&2
  printf '%s\n' "$out" | tail -n 40 >&2
  exit 2
fi

if ! out=$(cargo clippy --workspace --all-targets --quiet -- -D warnings 2>&1); then
  echo "Stop blocked: clippy found problems. Fix them (only use #[expect(lint, reason = \"...\")] if a lint truly doesn't apply), then finish." >&2
  printf '%s\n' "$out" | tail -n 60 >&2
  exit 2
fi

exit 0
