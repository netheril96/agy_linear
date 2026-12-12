---
name: rsy-best-practices
description: >-
  Engineering standards for compile-time correctness, clean OOP and interface
  segregation, safe concurrency with compile-time lock guards, atomic state
  consistency, and disciplined error/resource handling. Use when designing
  architectures, implementing non-trivial code, refactoring, or conducting
  code reviews.
---

# Engineering Best Practices

Prioritize designs where the compiler enforces invariants, interfaces stay narrow and composable, concurrent and persistent state stays consistent under failure, and error and resource lifecycles are explicit.

## 1. Compile-Time Correctness (Make Illegal States Unrepresentable)

- **Encode invariants in the type system**: Use tagged enums / algebraic sum types, newtypes for distinct units or validated domains (e.g., distinct timestamp vs. duration types, validated identifiers), and typestate or non-empty wrappers instead of parallel booleans, magic sentinels (`-1`, `""`), or stringly-typed flags.
- **Parse, don't validate**: Convert untrusted input at the system boundary into strongly typed domain types once so internal code never repeats defensive checks or drifts out of sync.
- **Exhaustive matching**: Match variants explicitly without wildcard catch-alls where adding a new variant should force every call site to handle it.
- **Safe arithmetic & conversions**: Prefer checked or saturating arithmetic where overflow or underflow is possible; avoid silent lossy narrowing casts; make fallible conversions explicit.
- **Compiler as guardrail**: Keep builds warning-free (lint with warnings denied) and keep declared toolchain/language requirements accurate.

## 2. Clean OOP, Modularity & Encapsulation

- **Interface segregation**: Keep interfaces and traits small and role-focused around what each caller actually needs. Avoid wide "god" interfaces that force implementers to stub unused methods or couple consumers to unrelated capabilities.
- **Composition over inheritance**: Assemble behavior from small, single-responsibility components and narrow interfaces. Reserve inheritance strictly for genuine Liskov-substitutable "is-a" relationships.
- **Protected invariants & minimal public surface**: Keep coupled fields private behind invariant-preserving methods rather than exposing raw mutable internals; expose the smallest API surface required.
- **Dependency inversion at boundaries**: Depend on narrow, domain-owned abstractions or plain value inputs in core logic instead of concrete databases, filesystems, clocks, networks, or global singletons.
- **Single source of truth**: Centralize shared constants, contracts, and normalization logic so defaults and invariants cannot silently drift across modules.

## 3. Concurrency & State Consistency

- **Prefer high-level concurrency constructs**: Favor structured, composable abstractions—coroutines, promises/futures, async/await, and channels/actors—over raw threads, manual condition variables, or ad-hoc callbacks whenever possible.
- **Prefer ownership isolation over shared mutable state**: Eliminate shared mutable state structurally (single-owner tasks, message passing, immutable snapshots) before introducing locks.
- **Prefer compile-time lock guards**: Bind protected data to its lock at compile time whenever the language supports it (e.g., ownership-bearing `Mutex<T>` / `RwLock<T>`, `synchronized<T>` wrappers, static thread-safety annotations like `GUARDED_BY`, and RAII scoped guards) rather than relying on manually paired lock/unlock calls or unwritten comments.
- **Disciplined locking**: Keep critical sections tiny, avoid holding locks across blocking I/O or async suspension points unless intentionally designed for it, and establish a strict lock acquisition order when multiple locks are unavoidable.
- **Atomic & crash-safe state transitions**: Never expose partially updated state to concurrent readers or crash recovery. Use appropriate atomic commit mechanisms (transactions, compare-and-swap, write-then-atomic-rename, append-only logs) so state transitions are all-or-nothing.
- **Idempotency & clock-skew resilience**: Design retries, caches, and resumable cursors to tolerate duplicate executions, partial failures, and non-monotonic wall clocks (use monotonic clocks for elapsed intervals; guard persisted timestamps against backward jumps).

## 4. Error Handling, Resource Safety & Portability

- **Explicit error boundaries**: Avoid panicking or crashing on fallible runtime input; propagate structured errors with context, and make the fail-closed (security/integrity) vs. fail-open (advisory/best-effort) policy explicit at the system boundary.
- **Deterministic resource lifecycles**: Tie files, locks, connections, transactions, and child processes to lexical scopes (RAII / `defer` / context managers) so cleanup runs reliably on both normal and error paths, and explicitly check flush/commit results when durability matters.
- **Avoid implicit environment assumptions**: Do not assume a single OS's filesystem case sensitivity, path syntax, shell quoting, text encoding, locale, or wall-clock precision when code may run across platforms or deployments.
