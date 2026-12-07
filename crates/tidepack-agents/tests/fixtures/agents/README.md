# Agent session fixtures

Small, sanitised transcripts that pin the shapes the adapters read and
rewrite. Paths are `/home/alice/ws`; message text is `lorem`. Session
ids in the committed fixtures are invented.

Agent session formats are internal to each agent and change between
versions. To record a new version:

1. Run a short (two-turn) session with that agent version in a scratch
   workspace.
2. Copy the session file: Claude Code's `<id>.jsonl` from its project
   folder, Codex's `rollout-….jsonl` from its sessions tree.
3. Sanitise it: `python3 sanitize.py <real-workspace-path> <in.jsonl> > <out.jsonl>`,
   then replace the session id with a fresh invented one everywhere.
4. Place it under `<agent>/<version>/…` mirroring the real layout:
   `claude/<version>/projects/<encoded path>/…` (with a `memory/` file
   alongside) or `codex/<version>/sessions/YYYY/MM/DD/…`.
5. Add the version to `AgentKind::known_versions`, and check the
   round-trip test for it passes (export, import at a new path, every
   recorded working-folder field points at the new path and every other
   field is unchanged).
