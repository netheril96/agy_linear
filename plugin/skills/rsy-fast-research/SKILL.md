---
name: rsy-fast-research
description: >-
  Delegates focused codebase or technical research to an rsy-linear-agent
  subagent with strict workspace hygiene (read-only by default, or temporary
  mutations isolated in a separate rollbackable commit). Use when you need fast,
  thorough research without a full multi-agent verification loop.
---

# Fast Research (`rsy-fast-research`)

Delegate deep codebase exploration, root-cause investigation, or technical research to an `rsy-linear-agent` subagent so its `*.notes.md` notebook workflow preserves findings over long sweeps.

## 1. Choose Subagent Lifecycle

Decide on your own whether to:
- **Reuse an existing `rsy-linear-agent`** (`send_message`) when following up in the same codebase area where prior context and notes accelerate the investigation, or
- **Spawn a new `rsy-linear-agent`** (`invoke_subagent` with `TypeName: "rsy-linear-agent"`) when starting an unrelated research topic or when a clean context is preferable.

## 2. Enforce Workspace Hygiene

Choose one of two explicit workspace modes before delegating:

1. **Read-only mode (default)**:
   - Instruct the `rsy-linear-agent` to treat the workspace strictly as **read-only** (no edits to tracked or workspace files; write intermediate notes only inside its artifact directory).
2. **Rollbackable mutation mode** (only when research genuinely requires temporary instrumentation, reproducer tests, or experimental edits):
   - Ensure the working tree is clean (or snapshot existing user changes separately) before starting, or use an isolated workspace/branch (`Workspace: "branch"`).
   - Isolate all research-only mutations in a **separate draft commit** (clearly marked, e.g., `chore(research): temporary reproducer/instrumentation`) so it can be cleanly rolled back later without affecting real work.
   - **Do not discard or roll back the draft commit automatically** when reporting findings—keep it intact and report its commit hash/branch so the user can inspect it or ask follow-up questions. Only roll it back when the user asks.

## 3. Research Brief & Output

Give the `rsy-linear-agent` a focused brief specifying:
- The concrete question(s) or hypotheses to investigate
- The workspace mode (read-only vs. rollbackable mutation)
- Expected deliverables: evidence-backed conclusions, exact file paths/line ranges or command outputs, dead ends ruled out, and remaining unknowns

Synthesize the subagent's findings clearly for the user with clickable file references.
