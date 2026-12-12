---
name: rsy-verified-research
description: >-
  Conducts high-confidence research using an rsy-linear-agent researcher
  paired with an independent rsy-linear-agent reviewer in a convergence loop,
  with strict workspace hygiene (read-only or rollbackable separate commit).
  Use for critical investigations, security/architecture audits, or tricky root
  cause analyses where unverified claims are costly.
---

# Verified Research (`rsy-verified-research`)

Run deep, evidence-backed research with independent adversarial verification before reporting conclusions.

## 1. Subagent Selection & Independence

Use two **distinct** `rsy-linear-agent` roles (`TypeName: "rsy-linear-agent"`):
- **Researcher (`rsy-linear-agent`)**: Performs the primary investigation, gathers evidence, and maintains `*.notes.md` notebooks.
- **Reviewer (`rsy-linear-agent`)**: Independently audits the Researcher's report against the actual codebase/evidence (never reuse the Researcher as its own Reviewer).

**Reuse vs. spawn**: For each role independently, decide whether to **reuse an existing `rsy-linear-agent`** (`send_message`, e.g., across follow-up rounds on the same topic) or **spawn a fresh one** (`invoke_subagent`, e.g., for an unrelated investigation or to avoid context bias).

## 2. Enforce Workspace Hygiene

Apply the same workspace discipline as `rsy-fast-research`:
- **Read-only mode (default)**: Both Researcher and Reviewer treat workspace files strictly as read-only (notes written only inside each agent's artifact directory).
- **Rollbackable mutation mode** (only if temporary reproducers or instrumentation are required): Isolate all temporary workspace changes in a **separate draft commit** (or isolated branch/worktree via `Workspace: "branch"`) and verify findings against it. **Do not discard or roll back the draft commit automatically**—keep it intact and report its commit hash/branch so the user can inspect it or ask follow-up questions, rolling it back only when the user asks.

## 3. Research & Verification Loop

1. **Primary investigation**: Brief the Researcher with the research questions, workspace mode, and requirement to cite exact file paths, line numbers, symbols, or command outputs for every claim.
2. **Independent review**: Send the Researcher's findings to the Reviewer `rsy-linear-agent` to verify:
   - Every factual claim and file/line citation against the actual source
   - Logical soundness and alternative explanations/hypotheses
   - Missed code paths, edge cases, or unverified assumptions
   - Clear verdict (`VERIFIED` or `ISSUES_FOUND`) with concrete evidence for each issue
3. **Coordinator judges & iterates**:
   - Judge each Reviewer finding independently.
   - For valid gaps, errors, or unverified claims, direct the Researcher to re-investigate and update its report (or push back to the Reviewer with counter-evidence if the Reviewer was mistaken).
   - Loop until Researcher and Reviewer converge.

## 4. Final Output

Report the verified findings concisely with exact citations. If any genuine uncertainty or unresolved disagreement remains between Researcher and Reviewer after convergence, surface both sides and the evidence gap clearly so the user knows what is proven vs. inferred.
