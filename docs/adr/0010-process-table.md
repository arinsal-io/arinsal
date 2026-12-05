# ADR 0010: Generation-tagged process identifiers

- Status: Accepted
- Date: 2026-09-25

## Context
The process table must support fast lookup without a global lock and safe slot reuse.
OTP 29.1.1 process identifiers cannot accidentally resolve to a different process after
a slot is recycled.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Encode a local pid as a slot index plus generation. Use `sharded-slab`, or an
implementation with the same interface and reuse semantics, for the process table.

## Consequences
Lookup can be sharded and stale identifiers are distinguishable after reuse, avoiding
the ABA problem. Pid encoding and slab semantics become runtime contracts; revisit the
crate choice only after benchmarking or if compatibility needs differ.

## References
- `ref/otp-29/erts/emulator/beam/erl_process.h` — process identifiers and process table
  structures.
- `docs/plan.md` §Scheduler and §Low-level first-day decisions.
- Related:
  [ADR 0011](0011-epoch-reclamation.md).
