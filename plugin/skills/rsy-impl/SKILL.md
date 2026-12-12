---
name: rsy-impl
description: Use when implementing a plan or non-trivial change with a dual-agent developer and reviewer loop.
---

# Dual-Agent Implementation & Review Loop (`rsy-impl`)

Coordinate implementation cleanly across two distinct roles while keeping the coordinator focused on judgment, scope control, and integration.

## 1. Roles & Subagent Selection

Maintain two **separate** subagent roles—never let the same subagent review its own implementation:

- **Developer subagent**: A write-enabled subagent (e.g., `self` or a custom write-enabled developer subagent) responsible for implementing the current slice/commit, writing tests, and running build/test/lint checks.
- **Reviewer subagent**: An `rsy-linear-agent` subagent (`TypeName: "rsy-linear-agent"`) acting strictly read-only to audit the Developer's changes.

**Reuse vs. spawn**: For each role, decide on your own whether to **reuse an existing subagent** (`send_message`) or **spawn a new one** (`invoke_subagent`):
- Reuse across fix rounds on the same slice or sequential commits in the same area so continuity is preserved.
- Spawn fresh when moving to an unrelated subsystem, when a subagent's context has grown stale/noisy, or when fresh eyes are needed.

## 2. Per-Slice / Per-Commit Execution Loop

For each planned commit or logical slice (each independently buildable and testable):

1. **Assign slice to Developer**:
   - Specify exact scope, relevant plan sections, and applicable standards (`rsy-best-practices`, `rsy-test-coverage`).
   - Require the Developer to **escalate any pre-existing bugs or plan flaws to the coordinator** instead of fixing or silently working around them on its own.
   - Require the Developer to run build, test, and lint checks and report changed files plus verification results.
   - Keep git commit authority with the coordinator (unless explicitly delegated) so changes are reviewed before committing.
2. **Assign audit to `rsy-linear-agent` Reviewer**:
   - Provide the exact changed/added files, the slice scope, and the Developer's verification summary.
   - Explicitly instruct the Reviewer **not** to run build, test, or lint commands—assume the Developer has already run and verified them, and spend review effort purely on reading and auditing the code and tests.
   - Ask the Reviewer to evaluate:
     1. **Plan adherence** (matches requirements/plan without scope creep)
     2. **Correctness & edge cases**
     3. **Test coverage** (per `rsy-test-coverage`)
     4. **Engineering best practices** (per `rsy-best-practices`)
   - Request an explicit verdict (`APPROVED` or `CHANGES_REQUESTED`) separating blocking vs. non-blocking findings.
3. **Coordinator judges findings & briefs the user**:
   - Evaluate every Reviewer finding and any Developer escalation (pre-existing bugs or plan flaws) independently rather than forwarding blindly.
   - Accept genuine bugs, plan deviations, test gaps, and meaningful maintainability improvements; reject out-of-scope churn, style nitpicks, or findings belonging to later slices (documenting any pushback if needed).
   - **Brief the user on non-trivial decisions** (e.g., how escalated pre-existing bugs or plan flaws were handled, notable review pushbacks, or scope/design adjustments) in concise status updates **without blocking on user input**—keep the loop moving unless a high-risk decision truly requires user approval.
4. **Fix & re-review until convergence**:
   - If any findings are accepted, send targeted fix instructions to the Developer, verify tests/lint pass, and send the updated diff back to the Reviewer.
   - Repeat until the Reviewer converges (`APPROVED` with no unresolved blocking issues) and verification is green.
5. **Land and advance**:
   - Commit the verified slice cleanly (if committing per slice) and move to the next slice.

## 3. Final Verification

After the final slice converges, verify the full build/test/lint suite and repository cleanliness (`git status`) before reporting completion.
