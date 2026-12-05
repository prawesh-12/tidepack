# Test audit: audit and campaign workflows

Loaded from the test-audit skill when pruning or auditing tests, not when writing one.

# 4. Discovery

Discovery is read-only. Report evidence before editing.

Before judging a candidate, read enough surrounding context to understand ownership and overlap.

At minimum inspect:

1. the repository's `CLAUDE.md` and the layer file in `extras/implementation/` that owns the area (private, may be absent; then the ADRs in `docs/adr/`) (Tidepack keeps its rules there; `AGENTS.md` only points to `CLAUDE.md`);
2. the complete test under consideration, including parameter tables and fixtures;
3. the production owner and its entry point;
4. relevant callers and callees;
5. sibling implementations or competing paths;
6. overlapping tests and stronger boundary suites;
7. CI routing and test inventories;
8. relevant history when it explains why the test or seam exists;
9. the dependency's source or types when the test claims dependency-backed behavior.

For broad scopes, divide discovery into coherent lanes such as:

- core packages and shared libraries
- plugins or extensions
- applications and UI
- scripts and tooling
- cross-cutting test-support and harness code

Use project-specific ownership boundaries rather than arbitrary file-name prefixes.

Outside campaign mode, prefer a small number of high-confidence candidates over a large speculative inventory.

---

# 5. Candidate evidence

Before deleting or consolidating a candidate, record every field below. A missing field means the candidate is not ready for deletion.

- **Exact test name and location**
- **What failure it can actually detect**
- **Non-test callers of the covered production or support seam**
- **Stronger remaining owner-boundary proof, or why no proof is needed**
- **Relevant history and why the test or seam exists**
- **Production or test-support deletion unlocked**
- **Risk**
- **Focused validation command**

The evidence should be specific enough that a reviewer can independently understand why the test is redundant, misleading, or obsolete.

---

# 6. Layer planning

The per-test ledger is input, not the edit list.

After the first read-only pass, perform a second pass looking for redundant **layers** of proof.

For every meaningful contract, identify the keeper suite: the strongest boundary that should remain responsible for proving that contract.

Prefer a real production boundary over a mocked collaborator where practical. In particular:

- prefer real transport boundaries with a fake network over deep internal mocks;
- prefer owner-level behavior over helper-level replays;
- prefer one authoritative contract test over repeated provider-specific assertions;
- keep provider or platform tests only when they add distinct provider or platform risk.

The layer plan should name:

- retired files or test groups;
- the keeper for each protected contract;
- assertions that must move into the keeper;
- any test-only production seams that become deletable.

Correct ledger errors during this pass before editing.

---

# 7. Audit mode workflow

Audit mode is for focused pruning outside a full subsystem campaign.

### Step 1: inventory

Identify a narrow coherent owner boundary and enumerate its tests, support code, and related production seams.

### Step 2: read-only evidence pass

Build the candidate evidence described above without editing.

### Step 3: identify the keeper

For every retained contract, name one primary owner suite. Mark duplicate layers for consolidation or deletion.

### Step 4: edit one owner-boundary batch

Delete obsolete tests and test-only seams together where practical. Move retained regressions to their canonical owner rather than duplicating them.

### Step 5: validate locally

Run the smallest relevant owner and sibling suites first, then the repository's changed-file gate and broader required checks.

### Step 6: review the diff

Verify that deletion did not remove the only proof of a meaningful contract. Check line counts, production simplification, and test-support changes separately.

### Step 7: repeat as a new coherent audit

After landing or completing one focused batch, refresh from the current main branch before beginning another batch.

---

# 8. Campaign mode

Campaign mode prunes one subsystem's entire test surface, or one clearly bounded core area, in one coherent change set.

The value bar, retention bar, candidate evidence, and validation rules above apply to every campaign lane.

Before starting a campaign, establish:

- the exact subsystem or core boundary;
- the production ownership boundaries inside it;
- its test surface, including QA/live scenarios and shared-boundary tests it owns;
- the relevant repository and CI rules.

Each campaign step ends on its completion criterion. Do not start the next step early.

## 8.1 Step 1: Baseline

Pin the campaign to a specific `main` SHA.

Record:

- subsystem test line count;
- test-support line count;
- production/tooling line count separately;
- every in-scope test file;
- every file's baseline pass/fail state;
- baseline failures in a separate list.

Treat baseline failures as potentially real product defects. Do not delete failing tests merely because they are inconvenient.

**Done when:** every in-scope test file has a recorded baseline result.

## 8.2 Step 2: Lanes and inventory

Split the campaign into lanes along **production ownership boundaries**, not arbitrary directory or filename prefixes.

A lane should own a coherent behavior area and its associated tests, support fixtures, QA scenarios, and live-proof harness cases.

Every in-scope test file and QA/live scenario must belong to exactly one lane.

Include shared-core boundary cases when the subsystem owns their behavior.

**Done when:** every in-scope test file and QA/live scenario belongs to exactly one lane.

## 8.3 Step 3: Read-only ledger per lane

Give each lane a read-only evidence pass.

For each assigned test:

1. read the complete test, including parameter tables;
2. read its production owners and entry points;
3. read callers and relevant callees;
4. inspect history where needed;
5. inspect CI routing and inventory;
6. record one explicit mark for every test declaration.

For parameterized tests, treat the entire declaration as one item unless individual rows clearly have different retention decisions. When rows differ materially, record them separately.

Use exactly one of these marks:

- **R: Retain**: name the protected contract and the credible bug it catches. If the test only moves to a better-named file, keep `R` and record the move.
- **F: Fix**: retain the contract but repair the assertion because it is currently weak, incomplete, or potentially vacuous.
- **C: Consolidate**: retain the contract while moving its proof to another authoritative owner, naming the keeper.
- **D: Delete**: remove it and name the remaining proof or explain why it protects no meaningful contract.

Judge declarations by assertions, not names.

A misleading name is itself useful evidence that the suite may not test what reviewers think it tests.

**Done when:** every declaration in every lane has a mark and an evidence line.

## 8.4 Step 4: Layer plan per lane

Treat the ledger as an input to a second read-only pass.

Look for redundant layers where multiple suites replay the same contract through weaker mocks or intermediate helpers while a stronger boundary already proves the behavior.

For each contract, name the **keeper** suite.

The lane plan must name:

- retired files or test groups;
- the keeper for each contract;
- assertions that must move into the keeper;
- test-only production seams unlocked by the deletion;
- any ledger decisions corrected during this pass.

Prefer real boundary proof with controlled external dependencies over deep collaborator mocks when both can validate the same behavior.

**Done when:** each lane plan is complete and reviewable before editing begins.

## 8.5 Step 5: Cutover

Edit one lane at a time.

For each lane:

1. apply the lane plan;
2. move retained regressions to their canonical owner;
3. remove obsolete tests;
4. remove the test-only production seams unlocked by the change;
5. update CI routing and test inventories for moved suites;
6. update shrink-only test/support line-cap baselines when the repository uses them;
7. record durable test-ownership rules in the owning layer file (or in `CLAUDE.md` if they apply everywhere) when the campaign uncovered a reusable mistake or rule;
8. run the lane's focused validation.

Shared harnesses and support files should have one explicit owner per edit sequence to avoid conflicting changes.

Prefer net-negative production LOC. Do not preserve aliases, wrappers, or compatibility layers solely because deleted tests used them.

**Done when:** the lane plan is applied and the lane's keepers pass.

## 8.6 Step 6: Preservation review

Before claiming the campaign complete, perform an independent preservation review by boundary group.

Reviewers compare deleted coverage against the keepers and look specifically for:

- contracts that lost their only proof;
- tests whose new assertions cannot fail;
- unreachable rejection or error paths;
- fixtures that manufacture the very receipt or state the owner is supposed to produce;
- behavior that moved layers without moving its actual assertion;
- a keeper that passes for an unrelated reason.

For every reported preservation gap:

1. restore the contract intentionally if it is real;
2. place it at the correct owner boundary;
3. perform one deliberate mutation of the production owner;
4. confirm the keeper goes red for the intended reason;
5. restore the production source **byte for byte**.

A reported gap may be rejected only with source-level evidence showing that the contract is either already protected elsewhere or not a real contract.

**Done when:** every reported gap is restored or rejected with evidence, and every restored contract has caught a deliberate mutation.

## 8.7 Step 7: Product defects

If a baseline failure survives into a keeper, treat it as a product defect.

Fix it at the production owner as a separate, clearly identified commit.

Prove the repair through the real user or system flow. Also run a **control** that reverts or disables the candidate fix and demonstrates the old failing behavior.

This gives two pieces of evidence:

- **control:** old implementation still fails;
- **candidate:** repaired implementation passes.

Do not fix unrelated product discrepancies discovered during the campaign. Record them as follow-ups.

**Done when:** every repaired defect has a failing control and a passing candidate on the same relevant harness.

## 8.8 Step 8: Reconcile and hand off

Long-running campaigns will often encounter new commits on `main`.

When reconciling:

- merge current `main` rather than rebasing a long campaign history when that matches repository practice;
- if `main` modifies a file the campaign deletes, preserve the campaign's deletion unless the new change introduces a real contract that needs a new keeper;
- port the new contract into the keeper rather than resurrecting a redundant test file;
- confirm every new regression introduced by `main` still has a test home;
- rerun the whole subsystem suite on the merged head;
- repeat live or QA proof on the merged head where the subsystem requires it.

For large diffs, review tooling may show truncated or incomplete file lists. Record maintainer decisions for generic compatibility flags and similar review tooling exceptions in the PR evidence rather than changing gates merely to satisfy the tooling.

**Done when:** the merged head passes the required subsystem proof and the handoff report is complete.

---

# 9. Cutover principles

Use these principles throughout audit and campaign work.

### One contract, one primary owner

A meaningful contract should have one authoritative test owner at the strongest boundary that can observe it.

Other tests need a distinct reason to exist.

### Real boundary over mocked internals

When the production boundary can be exercised deterministically with fakes or controlled dependencies, prefer it over deep mocks that reproduce the implementation's own logic.

### Delete seams with the tests that required them

Do not leave test-only exports, wrappers, getters, reset hooks, injection parameters, or compatibility paths behind when their only consumers are being removed.

### Preserve behavior, not test history

A test's age, size, or historical importance does not make it a contract.

Conversely, do not delete a real regression merely because its test looks ugly. Move or rewrite it at the correct boundary.

### Optimize for confidence per maintained line

The objective is not maximum deletion. The objective is a smaller and clearer test surface with stronger ownership and fewer ways for the suite to lie.

---

# 10. Validation

Never edit source or tests while the repository's test runner is actively running in the same checkout.

Follow the repository's testing and sandboxing conventions for heavy proof.

Use this validation order unless the project defines a stricter workflow:

1. **Smallest owner/sibling tests**
   - Run the smallest relevant suites first.
   - Use the repository's supported test runner and filter mechanism.

2. **Executable proof for removed assertions**
   - If a source grep, plan assertion, or static check was removed, run the executable script, dry-run, integration flow, or boundary test that owns the real contract.

3. **Formatting and diff hygiene**
   - Run targeted formatting.
   - Run `git diff --check`.

4. **Changed-file gate**
   - Run the repository's changed-file classification/check in dry-run mode when available.
   - Then run the actual changed gate required by repository policy.

5. **Diff accounting**
   - Inspect `git diff --numstat`.
   - Report production/tooling changes separately from tests and test support.

6. **Mandatory repository review**
   - Run any required automated review, autoreview, lint, typecheck, or release checks before handoff.

Do not claim proof you did not run.

---

# 11. Diff and review checklist

Before completion, verify:

- deleted tests were actually redundant, misleading, or owner-misaligned;
- every retained contract has a clear keeper;
- no real regression lost its only proof;
- new assertions can actually fail for the intended defect;
- no fixture or mock manufactures the behavior being asserted;
- test-only production seams were removed where appropriate;
- CI routing and inventories match the new ownership;
- production LOC decreased or any increase has a clear product justification;
- test/support LOC changes are reported separately;
- baseline failures are either fixed as defects or explicitly tracked;
- no unrelated cleanup was mixed into the change;
- the resulting suite is easier to understand than the one it replaced.

---

# 12. Landing and continuation

Commit, push, open a PR, merge, or land only when the surrounding workflow authorizes it.

For repository-specific workflows, follow the project's required PR and maintainer tooling.

Land one coherent change at a time when practical. After landing, refresh from the current `main` branch and perform read-only discovery again before beginning another focused audit.

Do not continue deleting tests simply because the campaign still has a large deletion budget. Stop when the remaining tests clear the retention bar.

---

# 13. Handoff report

Every completed audit or campaign should report:

- root cause of the removed or consolidated test categories;
- production-owner simplifications;
- retained false positives and why they remain valuable;
- baseline and final test/support line counts;
- production/tooling line counts separately;
- lanes and retired layers when campaign mode was used;
- keeper suites for the retained contracts;
- preservation gaps found;
- mutations performed and whether the keeper caught them;
- product defects, with control and candidate proof;
- focused and full validation actually run;
- PR/merge state;
- named follow-up work that was intentionally left out.

The report should allow another engineer to reconstruct why each major deletion was safe.
