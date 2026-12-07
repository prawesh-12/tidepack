## What and why

<!-- One or two sentences. Link the issue/plan/ADR. -->

## Checklist

- [ ] Regression evidence: for a bug fix, the new test fails on the pre-fix
      code for the intended reason and passes now (state how you checked)
- [ ] Gates run, with results: `cargo fmt --all --check`,
      `cargo clippy --workspace --all-targets -- -D warnings`,
      `cargo nextest run --workspace`, `cargo deny check`
- [ ] Slow tests run if gc/sync/transport semantics changed
      (`TIDEPACK_SLOW_TESTS=1`), crash tests if commit ordering changed
- [ ] Docker e2e run if transports changed (`TIDEPACK_DOCKER_TESTS=1`), or
      why not — an env-gated test that early-returns is not a pass
- [ ] Docs kept true in this PR: format spec pages for 🔒 changes, ADR for a
      new decision (in-place ADR revisions before 1.0 carry a `Revised:` line)
- [ ] Cross-backend parity considered: local / SSH / file / S3 behave the
      same where the design says they should, differences documented
- [ ] No secrets in argv, env, logs, errors or `Debug` output; no new
      dependency without a stated reason (`cargo deny` still clean)
