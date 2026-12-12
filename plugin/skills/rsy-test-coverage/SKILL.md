---
name: rsy-test-coverage
description: Use when writing, auditing, or reviewing unit and integration tests for decoupled, thorough coverage.
---

# Decoupled, Thorough Test Coverage

Design for an **`O(N + M)` testing strategy** instead of `O(N * M)` combinatorial integration matrices: test each unit's cases thoroughly in isolation against explicit contracts, verify the wiring seam with focused integration tests, and let the correctness of their combination follow by deduction.

## 1. Design for Decoupled Testability First

- **Decompose for `O(N + M)` verification**: Factor orthogonal responsibilities behind clear, narrow contracts so unit A's `N` cases and unit B's `M` cases can each be verified independently, without multiplying combinations end-to-end.
- **Pure core, thin imperative shell**: Keep deterministic logic (parsing, state transitions, validation, path/time math, policy decisions) in pure functions separate from filesystem I/O, environment reads, wall clocks, and subprocess orchestration.
- **Inject nondeterminism explicitly**: Pass clocks (`now`), environment values, PRNG seeds, and `Read`/`Write` streams (or narrow trait seams) as arguments. Never mutate process-global state (`env::set_var`, real CWD, real `$HOME`) inside parallel unit tests.
- **Test contracts, not internals**: Assert outputs, persisted state, and observable side effects. Avoid mocking modules you own when an in-memory fake or isolated temporary directory (`TempDir`) tests the real contract faster and more faithfully.
- **Isolate every test**: Use unique temporary directories and independent state files per test so tests can run in parallel, in any order, and repeatedly without leftover artifacts.

## 2. Systematic Unit Test Coverage Matrix

Check every module against these dimensions rather than testing only the happy path:

- **Baseline & cardinality**: Empty input, single item, multiple items, and repeated no-op / idempotent calls (e.g., verifying unchanged state does not trigger redundant writes).
- **Exact boundaries**: Off-by-one checks (`limit - 1`, `limit`, `limit + 1`), zero values, maximum lengths, and arithmetic overflow/underflow saturation.
- **Malformed & adversarial input**: Missing or `null` fields, extra unknown fields (forward compatibility), malformed syntax, raw invalid UTF-8 bytes, UTF-8 BOMs, mixed CRLF/LF line endings, path traversal (`../`), colliding sanitized identifiers, Unicode names, paths with spaces, and OS-reserved names (`CON`, `NUL`, etc.).
- **State transitions & temporal edge cases**: Monotonic vs. regressed timestamps, same-second / coarse-granularity collisions, backward clock jumps, partial/in-flight writes completed later, deletions, truncation/rewind, and incompatible persisted schema versions.
- **Failure & cleanup paths**: Missing files, unwritable targets, corrupt state files, and verifying both fail-open/fail-closed behavior and cleanup of temporary files on error.
- **Differential / equivalence testing for optimizations**: Whenever an optimized fast path (caching, incremental byte-offset scanning, indexing) mirrors a simpler reference computation, run deterministic seeded randomized traces interleaving all transition types and assert exact step-by-step parity against the fresh reference computation—plus assert that every simulated event kind actually occurred during the run.

## 3. Decoupled Integration & Contract Tests

- **Exercise real seams**: Spawn the real compiled binary or entrypoint with piped stdin/stdout, real serialization formats, and isolated temporary directories (including paths containing spaces) instead of mocking CLI or shell boundaries.
- **Test real OS wrappers**: When shipping shell-invoked commands or scripts, test the exact configured command string through the target shell (`cmd /c`, `sh -c`) from the real working directory to catch quoting and path-resolution quirks early.
- **Validate static bundles in code**: Add automated tests for manifests, configs, and markdown definitions (valid UTF-8 without BOM, schema key allowlists, required frontmatter fields, expected line endings).
- **Eliminate flakiness**: Prefer injected clocks or explicit file mtime APIs over `sleep`. When real filesystem timestamps are unavoidable, account for coarse 1-second filesystems (e.g., whole-second deltas rather than millisecond assumptions).

## 4. Verification Checklist

1. Every bug fix includes a targeted regression test that fails before the fix and passes after.
2. Fast paths include a proof that skipped work is genuinely not re-executed (e.g., mutating already-processed prefix bytes or verifying untouched mtime).
3. Run the full test suite and linter with warnings denied before finishing, confirming deterministic parallel execution.
