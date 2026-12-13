---
name: handoff
description: Prepare moving this task and conversation to another machine with tidepack. Only when the user explicitly asks.
disable-model-invocation: true
---
Follow these rules exactly. (Full procedure: the decision table in this package's README.)
1. Run `tidepack ready NAME --json`. If a blocker is `not_portable`, `remote_diverged` or `remote_unknown`, explain it and stop.
2. Run `tidepack ready --list-sessions --json`. If more than one session is listed and the user did not say which, ask. Never pick by recency.
3. Tell the user: "Finish this turn first; the transcript may lag." Then give them, to run after this turn ends:
   `tidepack handoff NAME --prepare --agent claude --session <ID> --json`
4. After they paste the prepare result, show its scope (readers, other sessions that travel) and give them `tidepack handoff --apply <OPERATION_ID>` to run **in their terminal**. Never run it yourself.
5. If anything reports an unknown outcome, run only `tidepack operation show <ID> --refresh --json` and report. Never retry a handoff.
