---
name: test-audit
description: "Invoke whenever writing, changing, reviewing, auditing, or sweeping tests. Gates new tests and provides a repeatable workflow for removing low-value, implementation-coupled, redundant, or misleading tests and the test-only production seams they require."
---

# Test Audit

Use this skill whenever tests are being added, changed, reviewed, audited, or broadly pruned.

The core rule is simple: **optimize for confidence, not test count**.

A test earns its maintenance cost only when it protects an observable behavior, invariant, independent contract, credible regression, or meaningful architectural boundary. A test is not valuable merely because it executes code, increases coverage, is slow, or has existed for a long time.

This skill has three modes:

- **Authoring mode**: gate every new or materially changed test before it is written.
- **Audit mode**: identify focused groups of low-value, duplicated, implementation-coupled, or misleading tests and the test-only production seams they keep alive.
- **Campaign mode**: prune one entire subsystem or core area in one coherent change set, using the campaign workflow in `references/audit-and-campaign.md`.

Broad audits should normally be split into separate coherent changes. Campaign mode is the exception: it covers the whole test surface of one clearly bounded subsystem or core area.

---

## 1. Authoring gate

Before adding or materially changing any test, answer all four questions.

### 1.1 What does it protect?

State the exact observable behavior, invariant, or independent contract protected by the test.

Do not accept vague answers such as:

- "covers this function"
- "increases coverage"
- "makes sure it works"
- "protects the implementation"

The answer should identify what a user, caller, protocol, package, platform, storage backend, release artifact, or other independent consumer can observe.

### 1.2 What credible regression makes it fail?

Name a realistic defect that would cause the test to fail.

A useful test has a concrete failure mode. If no plausible regression can be identified, do not add the test yet.

### 1.3 Why does existing coverage not already catch it?

Identify the current primary owner of the contract.

Each contract should have one primary test owner at the strongest boundary that can observe the behavior. Another test level is justified only when it protects a distinct risk that the stronger owner cannot reach, such as a transport, lifecycle, packaging, persistence, compatibility, or integration failure.

Prefer extending an existing table-driven case, fixture, or boundary suite over creating a near-duplicate test. Consolidate duplicated setup when making the change.

### 1.4 Does the test need a production seam that production code does not need?

Examples include:

- test-only exports
- flags
- getters
- reset functions
- wrappers
- dependency injection hooks
- alternate entry points
- globals exposed only for tests

If the answer is yes, first ask whether the test should move to the real owner boundary instead. Test-only production seams are a cost and should not be introduced casually.

### 1.5 Authoring failure condition

Do not add the test when any required answer is missing.

Then check the test against every junk pattern in this document. A junk-pattern match rejects the new test unless the retention bar shows that it independently guards a meaningful contract.

A test that breaks under a behavior-preserving refactor is generally asserting implementation rather than behavior. Rewrite it at the owning boundary.

### 1.6 Regression-test rule

A bug regression test must fail on the pre-fix code for the intended reason and pass after the owner-boundary repair.

A regression test that never demonstrably failed proves the test setup or mock more than the fix.

One regression test at the owner boundary should cover the bug. Do not replay the same bug scenario at every level the behavior crosses unless another level has a distinct contract of its own.

---

# 2. Junk patterns

The following patterns are the shared audit checklist. A new test matching one of these patterns fails the authoring gate unless the retention bar demonstrates independent value. Existing tests matching them are audit candidates.

- **Assertion-free coverage probes**: tests that only execute code without checking behavior.
- **Self-comparisons and identity copiers**: assertions that effectively prove a value equals itself or merely restate the input.
- **Copied fixtures, inventories, manifests, or export lists**: tests that duplicate source-controlled metadata without independently checking behavior.
- **Exact source, import, or string greps**: tests that freeze implementation details when the real contract is observable elsewhere.
- **Private predicate or call-shape tests duplicated at real boundaries**: tests for an internal helper when a stronger boundary already verifies the resulting behavior.
- **Duplicate invocations of the same contract**: multiple tests that execute the same behavior without a distinct failure mode.
- **Provider-local replays of shared helpers**: tests that prove a shared helper through every provider instead of testing the shared contract once and the provider-specific behavior separately.
- **Tests whose only purpose is preserving test-only exports, globals, wrappers, or indirection levels**.
- **Dead production code whose only callers are tests**.
- **Expected values produced by the helper, renderer, formatter, or generator under test**: the test obtains the expected answer from the implementation instead of an independent oracle.
- **Mocks that implement the asserted behavior**: a mock can make the test pass without exercising the real contract.
- **One identical mock standing in for materially different APIs** when the test only proves the mock itself.
- **Fixtures that supply the receipt, admission, callback ordering, or other state the owner is supposed to produce**.
- **Persistence assertions against a store or path the exercised code never writes**.
- **Capability tests that only restate declared flags or metadata instead of exercising the delivery, behavior, or acknowledgement the capability promises**.
- **Negative controls that pass for an unrelated reason**: for example, rejection caused by a different guard than the behavior under test, or a code path that is never actually reached.
- **Names or fixtures that promise more than the input exercises**. A test name must accurately describe what is actually asserted.

Judge a test by its assertions and exercised path, not by its name or file location.

---

# 3. Retention bar

Keep a test when it independently enforces a meaningful contract, including:

- public APIs
- plugin or extension SDK contracts
- protocols and wire formats
- configuration behavior
- migrations
- storage contracts
- security behavior
- platform-specific behavior
- defaults
- exact prompt or byte contracts when the bytes are themselves part of the interface
- generated cross-language contracts
- package boundaries
- release or packaging behavior
- architecture or ownership contracts
- observable call ordering when order is part of the behavior
- credible bug regressions

Static, slow, or implementation-looking is not by itself a reason to delete a test. First establish whether it is the independent contract owner.

Source inspection can be valid when it is the cheapest independent guard and fails when the contract changes while surviving harmless identifier-only refactors. Use it deliberately rather than as a default.

A retained test that fails on the baseline is a possible product bug, not an automatic deletion candidate. Reproduce it and repair the owner when appropriate.

---

---

# Tidepack

In this repository the current plan file of the maintainer's private plan (`extras/implementation/NN_*.md`,
git-ignored; if it's missing, the issue or ADR you're working from) decides which tests should
exist: its **Tests** table and its **Acceptance criteria** (each criterion names the test that owns it).
This skill decides whether a given test earns its place and what shape it takes.

- **Planned tests still pass the gate.** Answer 1.1–1.4 for each one before writing it. The plan file's
  acceptance criterion is usually the answer to 1.1. If a planned test fails the gate (for example it only
  counts cache hits or restates a constant), don't write it: fold it into the real owner, or drop it, and
  update the plan file's Tests table and the change log in `extras/implementation/00_README.md`.
- **Several planned names can be one test.** Names in the Tests table that protect the same contract
  become rows of one table-driven test; keep each planned name as the row name so the plan file still
  maps to code.
- **A test that isn't in the plan file** needs a row added to that file's Tests table, saying which
  acceptance criterion or credible regression it guards.
- **Strongest owners in this codebase:** byte formats → golden vectors in `tidepack-core` / pack tests;
  snapshot ↔ restore correctness → `snap_restore_property`; crash safety → the failpoint and crash-loop
  tests; sync → the sync-protocol suite run over every transport; user stories → `tidepack-e2e` `story_*` tests.
  Don't replay these contracts at other levels.
- **Allowed seams:** the `failpoints` cargo feature, `TestEnv` / `Paths`, and `TIDEPACK_SSH_COMMAND` are
  deliberate test seams listed in the plan. Don't add new test-only seams without a change-log row.
- Run only what changed: `cargo nextest run -p <crate>` (or `-p <crate> <module>::`); the full suite at
  the end of the plan file.

# Auditing or pruning tests

For an audit of existing tests or a campaign over a whole area (discovery, candidate evidence,
level planning, cutover, preservation review, validation and the handoff report), read
`references/audit-and-campaign.md` first.
