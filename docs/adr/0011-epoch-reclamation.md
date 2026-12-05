# ADR 0011: Epoch reclamation for shared structures

- Status: Accepted
- Date: 2026-09-25

## Context
Code, ETS, atom, and export tables are read concurrently and cannot be freed while a
scheduler may still hold a reference. ERTS solves related lifetime problems with thread
progress. The implementation must retain OTP behavior without adding locks to hot reads.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Use `crossbeam-epoch` to reclaim shared code, ETS, atom-table, and export-table
structures after readers have left the relevant epoch.

## Consequences
Readers can access shared structures without immediate locking, while reclamation is
deferred until safe. Retired objects may remain allocated while readers are pinned.
Revisit the crate if benchmarks or operational behavior show a better fit.

## References
- `ref/otp-29/erts/emulator/internal_doc/ThreadProgress.md` — ERTS thread progress.
- `docs/plan.md` §Low-level first-day decisions.
- Related: [ADR 0010](0010-process-table.md), [ADR 0012](0012-code-versions.md).
