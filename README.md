# `rsy-linear` Antigravity Plugin

Cross-platform Antigravity plugin (`rsy-linear`) providing a custom long-horizon research and code review agent (`rsy-linear-agent`) paired with a fast Rust (Edition 2024) `PreInvocation` hook CLI (`rsy-linear`).

## Overview

- **`rsy-linear-agent`** (`plugin/agents/rsy-linear-agent/agent.md`):
  - Configured for both main-agent and subagent use (`mainAgent: true`, `subagent: true`).
  - Treats workspace files as read-only by default unless explicitly asked to modify them; writes files only inside its artifact directory.
  - Periodically flushes unstructured intermediate findings to plain `*.notes.md` files under its artifact directory (without `ArtifactMetadata`, keeping the user-facing Artifacts panel clean).
  - Reads back the relevant `*.notes.md` file(s) for the current topic before producing a final review or research report.
  - During conversation summarization or compaction, preserves every unflushed finding in the briefest possible free-form prose while referencing already-flushed `*.notes.md` paths instead of repeating them.
- **`rsy-linear notes-reminder` hook** (`plugin/agents/rsy-linear-agent/hooks.json`):
  - Scoped strictly to `rsy-linear-agent` (no global `plugin/hooks.json`).
  - Incrementally scans newly appended `transcript.jsonl` lines from a persisted byte offset, computing token deltas (`max(0, ctx_i - ctx_{i-1}) + output_tokens_i`, where `ctx = input_tokens + cache_read_tokens`) strictly after the latest `*.notes.md` modification or previous reminder.
  - Injects a brief static `systemMessage` reminder once spent tokens exceed `--threshold` (default `40000`) and fails open (`{}`) on I/O or parsing errors so turns are never interrupted.
  - Supports an optional near-compaction urgent reminder (`--urgent-ctx <TOKENS>`, configured to `490000` in `rsy-linear-agent`'s `hooks.json`, with `--urgent-interval` defaulting to `5000`) driven by the estimated upcoming prompt context (`prev_ctx + last_output_tokens`).
- **Global skills** (`plugin/skills/`):
  - `rsy-test-coverage`: Designing decoupled, thorough unit and integration test suites across boundaries, failure modes, differential invariants, and real integration seams.
  - `rsy-best-practices`: Compile-time correctness, clean OOP and interface segregation, safe concurrency with compile-time lock guards, atomic state consistency, and disciplined error/resource handling.
  - `rsy-plan`: Reviewed planning with upfront Requirements (goals/non-goals, fail-fast unsupported cases, threat model), `rsy-linear-agent` convergence loop, and user-facing disagreements summary.
  - `rsy-impl`: Dual-agent implementation pairing a Developer subagent with an independent `rsy-linear-agent` Reviewer judged by the coordinator until convergence.
  - `rsy-fast-research`: Focused `rsy-linear-agent` research with read-only or rollbackable-commit workspace hygiene.
  - `rsy-verified-research`: High-confidence `rsy-linear-agent` research verified by an independent `rsy-linear-agent` Reviewer in a convergence loop.

## Repository Structure

```text
.
├── Cargo.toml
├── src/
│   ├── main.rs                         # clap CLI entrypoint (`rsy-linear <subcommand>`)
│   ├── lib.rs                          # Library root
│   └── notes_reminder/
│       ├── mod.rs                      # Hook orchestration, strict PreInvocation JSON, debouncing
│       ├── notes.rs                    # Recursive *.notes.md mtime scanner (prunes scratch/.system_generated)
│       ├── state.rs                    # Conversation key sanitization, path resolution, atomic CBOR I/O
│       └── transcript.rs               # Incremental byte-offset JSONL reader & token delta accounting
├── tests/
│   └── cli_integration.rs              # Binary, shell (`cmd /c`, `sh -c`), and static plugin bundle tests
├── plugin/
│   ├── plugin.json                     # Antigravity plugin manifest
│   ├── README.md                       # Plugin user documentation
│   ├── bin/.gitkeep                    # Staging directory for compiled `rsy-linear[.exe]`
│   ├── agents/rsy-linear-agent/
│   │   ├── agent.md                    # Agent frontmatter and system prompt
│   │   └── hooks.json                  # Agent-scoped PreInvocation hook config
│   └── skills/
│       ├── rsy-test-coverage/SKILL.md     # Decoupled unit & integration test coverage skill
│       ├── rsy-best-practices/SKILL.md    # OOP, concurrency & compile-time correctness skill
│       ├── rsy-plan/SKILL.md              # Reviewed planning with upfront Requirements & threat model
│       ├── rsy-impl/SKILL.md              # Dual-agent dev + rsy-linear-agent review loop
│       ├── rsy-fast-research/SKILL.md     # Fast rsy-linear-agent research with workspace hygiene
│       └── rsy-verified-research/SKILL.md # Research + independent rsy-linear-agent review loop
└── scripts/
    ├── install.ps1                     # Windows release build & install script
    └── install.sh                      # Linux/macOS release build & install script
```

## Building & Testing

Requires Rust 1.88+ (Edition 2024).

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```

## Installation

Install scripts compile the optimized release binary (`cargo build --release`) and install the assembled plugin bundle into `~/.gemini/config/plugins/rsy-linear/`.

### Windows (PowerShell)

```powershell
.\scripts\install.ps1
```

Optional flags:
- `-Destination <path>` — override the install directory
- `-Offline` — pass `--offline` to `cargo build --release`

### Linux / macOS (Bash)

```bash
./scripts/install.sh
```

Optional flags:
- `--dest <path>` (or `--dest=<path>`) — override the install directory
- `--offline` — pass `--offline` to `cargo build --release`

## CLI Usage

```text
rsy-linear notes-reminder [--threshold 40000] [--urgent-ctx <TOKENS> [--urgent-interval 5000]] [--state-dir <DIR>]
```

- Reads an Antigravity `PreInvocation` JSON payload from `stdin` and writes strict `PreInvocationHookResult` JSON (`{}` or `{"injectSteps":[{"systemMessage":{"systemMessage":"..."}}]}`) to `stdout`.
- Options:
  - `--threshold <TOKENS>` (default `40000`): regular token-delta threshold above which a reminder is injected.
  - `--urgent-ctx <TOKENS>` (optional; configured to `490000` in `plugin/agents/rsy-linear-agent/hooks.json`): estimated upcoming prompt context limit (`prev_ctx + last_output_tokens` from the latest non-zero-context `PLANNER_RESPONSE`) above which an urgent near-compaction reminder fires. Must be non-zero; omitting it preserves regular-only behavior.
  - `--urgent-interval <TOKENS>` (default `5000`, requires `--urgent-ctx`): token-delta re-reminder cadence while above `--urgent-ctx` and waiting for a `*.notes.md` flush. Must be non-zero.
  - `--state-dir <DIR>`: override the per-conversation CBOR state directory.
- Near-compaction urgent cycle (`UrgentCycleState`, when `--urgent-ctx` is enabled):
  1. **`Armed`**: once `prev_ctx + last_output_tokens > --urgent-ctx`, fires an urgent reminder (superseding any regular reminder on that turn and resetting the shared baseline) and transitions to **`Active`** (or transitions directly to **`Flushed`** if a `*.notes.md` file was already freshly flushed at/after the latest step with `0` spent tokens).
  2. **`Active`**: re-fires urgent reminders every `--urgent-interval` spent tokens (default `5000`) until a `*.notes.md` file is updated, at which point it transitions to **`Flushed`**.
  3. **`Flushed`**: stands down urgent reminders for the rest of the current compaction cycle while regular `--threshold` (`40000`) reminders remain active.
  4. **Re-arming**: automatically resets back to **`Armed`** once compaction drops `prev_ctx + last_output_tokens <= --urgent-ctx` (or when the transcript is reset/truncated).
- Per-conversation CBOR state is stored under:
  1. `--state-dir <DIR>` (if provided and non-blank), else
  2. `$PLUGIN_DATA/notes-reminder/<conv_key>.cbor` (if `PLUGIN_DATA` is set and non-blank), else
  3. `~/.gemini/antigravity/plugin_data/rsy-linear/notes-reminder/<conv_key>.cbor`.
