## What and why

<!-- Explain the change and link the public issue or ADR when available. -->

## Checklist

- [ ] Regression evidence: for a bug fix, the new test fails on the pre-fix
      code for the intended reason and passes now (state how you checked)
- [ ] Gates run, with results: `cargo fmt --all --check`,
      `cargo clippy --workspace --all-targets -- -D warnings`,
      `cargo nextest run --workspace`, `cargo deny check`
- [ ] Slow tests run if gc/sync/transport semantics changed
      (`.github/scripts/test-suite.sh slow`), crash tests if commit ordering changed
- [ ] Docker e2e run if transports changed (`.github/scripts/test-suite.sh docker`), or
      explain which suites were skipped
- [ ] Docs kept true in this PR: format spec pages for 🔒 changes, ADR for a
      new decision (in-place ADR revisions before the first public release carry a `Revised:` line)
- [ ] Cross-backend parity considered: local / SSH / file / S3 behave the
      same where the design says they should, differences documented
- [ ] No secrets in argv, env, logs, errors or `Debug` output; no new
      dependency without a stated reason (`cargo deny` still clean)
