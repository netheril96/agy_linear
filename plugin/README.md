# RSY Linear (`rsy-linear`)

An Antigravity plugin for long-horizon code review and codebase research sessions.

## Included Components

### `rsy-linear-agent`

A custom agent (available as both a main agent and subagent) tailored for deep code review and research:

- **Read-only workspace by default**: Inspects workspace files without modifying them unless explicitly instructed; writes intermediate working notes only inside its artifact directory.
- **Incremental `*.notes.md` notebooks**: Periodically flushes unstructured findings, hypotheses, dead ends, and file/line references to `*.notes.md` files under the artifact directory (written as plain files without `ArtifactMetadata` so the Artifacts panel stays clean).
- **Topic-scoped final synthesis**: Reads back the relevant `*.notes.md` file(s) for the current topic before producing the final report.
- **Compaction-safe summarization**: Preserves all unflushed findings concisely during conversation summarization or compaction while referencing already-flushed `*.notes.md` paths without duplicating them.

### `rsy-linear notes-reminder` Hook

An agent-scoped `PreInvocation` hook wired exclusively to `rsy-linear-agent` via `agents/rsy-linear-agent/hooks.json`:

- Tracks tokens consumed strictly after the latest `*.notes.md` update or previous reminder by incrementally scanning `transcript.jsonl` from a saved byte offset.
- Persists lightweight per-conversation CBOR state under `$PLUGIN_DATA/notes-reminder/` (falling back to `~/.gemini/antigravity/plugin_data/rsy-linear/notes-reminder/`).
- Injects a brief reminder when spent tokens exceed the configured `--threshold` (default `40000`) and fails open (`{}`) on any I/O or parsing error so turns are never interrupted.
- Configured with `--urgent-ctx 490000` (optional on the CLI; `--urgent-interval` defaults to `5000` and requires `--urgent-ctx`) to monitor estimated upcoming prompt context (`prev_ctx + last_output_tokens`):
  - **`Armed` → `Active`**: when estimated context exceeds `--urgent-ctx`, injects an urgent near-compaction reminder (superseding the regular reminder) and repeats every `--urgent-interval` (`5000`) spent tokens until a `*.notes.md` file is updated.
  - **`Active` → `Flushed`**: once `*.notes.md` is updated, stands down urgent reminders for the remainder of the current compaction cycle while regular `40000`-token reminders stay active.
  - **Re-arming**: automatically returns to **`Armed`** after compaction drops estimated context back to/below `--urgent-ctx` (or on transcript reset).

### Global Skills

Bundled under `skills/` and available globally whenever the plugin is enabled:

- **`rsy-test-coverage`** (`skills/rsy-test-coverage/SKILL.md`): Decoupled unit and integration testing methodology covering pure-core separation, injected nondeterminism, boundary/failure/differential coverage matrices, and real shell/CLI contract testing.
- **`rsy-best-practices`** (`skills/rsy-best-practices/SKILL.md`): Engineering standards for compile-time correctness (making illegal states unrepresentable), clean OOP and interface segregation, safe concurrency with compile-time lock guards, atomic state transitions, and disciplined error/resource handling.
- **`rsy-plan`** (`skills/rsy-plan/SKILL.md`): Plan authoring aligned with `rsy-best-practices` and `rsy-test-coverage` (upfront Requirements, goals/non-goals, fail-fast unsupported cases, threat model) with an `rsy-linear-agent` review loop until convergence and an explicit disagreements section for user review.
- **`rsy-impl`** (`skills/rsy-impl/SKILL.md`): Dual-agent implementation loop pairing a Developer subagent with an independent `rsy-linear-agent` Reviewer while the coordinator judges findings and drives fixes until convergence.
- **`rsy-fast-research`** (`skills/rsy-fast-research/SKILL.md`): Focused research delegated to `rsy-linear-agent` with strict workspace hygiene (read-only by default, or temporary mutations isolated in a separate rollbackable commit).
- **`rsy-verified-research`** (`skills/rsy-verified-research/SKILL.md`): Research delegated to an `rsy-linear-agent` Researcher and audited by an independent `rsy-linear-agent` Reviewer in a convergence loop with strict workspace hygiene.
