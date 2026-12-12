---
name: rsy-plan
description: >-
  Writes implementation plans aligned with rsy-best-practices and
  rsy-test-coverage (with upfront Requirements, goals/non-goals, unsupported
  fail-fast cases, and threat model), then iterates with an rsy-linear-agent
  reviewer until convergence and surfaces any unresolved disagreements for
  user review. Use when planning non-trivial features, refactors, or
  architectural changes.
---

# Reviewed Implementation Planning (`rsy-plan`)

Produce a rigorous, review-hardened implementation plan before writing production code.

## 1. Load Engineering & Testing Standards

Before drafting the plan, read and apply the sibling skills:
- `rsy-best-practices` (compile-time correctness, OOP/interface segregation, safe concurrency, error/resource lifecycles)
- `rsy-test-coverage` (decoupled testability, boundary/adversarial/temporal coverage, real-seam integration tests)

## 2. Draft the Plan with Upfront Requirements

Place a **`## Requirements`** section at the top of the plan (before architecture or proposed file changes) covering:

1. **Goals**: Concrete outcomes and invariants the change must satisfy.
2. **Non-goals**: Explicit scope boundaries that will not be implemented.
3. **Unsupported cases**: Out-of-scope inputs, configurations, or states that must **fail fast** (throw an exception, return an explicit error, or exit non-zero) rather than being silently handled, coerced, or papered over with fallback behavior.
4. **Threat model**: Trust boundaries, untrusted/adversarial inputs, privilege and data-exposure boundaries, and failure-mode posture (fail-closed vs. fail-open).

Follow `## Requirements` with the architecture, proposed file-by-file changes, a **commit breakdown**, and a verification/test plan grounded in `rsy-best-practices` and `rsy-test-coverage`:
- Split the commit breakdown into the **smallest possible units**, where every single commit is **independently buildable and testable** on its own.
- **Separate functional commits from refactor commits** — never mix behavioral changes with pure structural refactors in the same commit.
- **Never split unit tests into a separate commit from their implementation** — always include the unit tests in the same commit as the code they test.

## 3. Review Loop with `rsy-linear-agent`

After drafting the plan, have an `rsy-linear-agent` subagent review it:

- **Subagent lifecycle**: Decide on your own whether to **reuse an existing `rsy-linear-agent`** via `send_message` (preferred for follow-up review rounds on the same plan so context carries over) or **spawn a fresh `rsy-linear-agent`** via `invoke_subagent` with `TypeName: "rsy-linear-agent"` (preferred for a new plan, stale/polluted context, or an independent second opinion).
- **Review brief**: Ask the reviewer to audit the plan for:
  1. Completeness and soundness of `Requirements` (goals, non-goals, fail-fast unsupported cases, threat model)
  2. Correctness, edge cases, and concurrency/state invariants
  3. Adherence to `rsy-best-practices`
  4. Test coverage and decoupled testability per `rsy-test-coverage`
  5. Commit hygiene: smallest practical units, each independently buildable and testable, separating functional changes from refactors, and keeping unit tests paired with their implementation
- **Respond to every finding**:
  - **Accept & revise**: Update the plan to resolve valid bugs, gaps, or design weaknesses.
  - **Push back with reasoning**: If you disagree with a finding, reply to the reviewer with clear technical reasoning rather than silently ignoring it.
- **Iterate until convergence**: Re-submit the revised plan and any pushbacks to the reviewer and repeat until every finding is either resolved or explicitly recognized by both sides as an open trade-off.

## 4. Surface Unresolved Disagreements for User Review

If any substantive disagreement remains between the plan writer and the `rsy-linear-agent` reviewer after convergence, add a dedicated **`## Disagreements for Final User Review`** section to the plan. For each item, summarize:
- The question or design decision
- The plan writer's position and reasoning
- The reviewer's position and reasoning
- The trade-off for the user to decide

Present the converged plan to the user for approval before implementing.
