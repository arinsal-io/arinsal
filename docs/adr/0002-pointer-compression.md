# ADR 0002: No compressed 32-bit pointers in version 1

- Status: Accepted
- Date: 2026-09-25

## Context
Pointer compression could reduce list and tuple footprint, but process terms can refer
to module literals and heap fragments outside a process heap. A per-process 4 GiB cage
therefore cannot cover every valid reference. The goal remains OTP 29.1.1 compatibility,
with performance ahead of Go and near Rust and low memory use.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Do not use compressed 32-bit pointers in version 1. Keep term access behind a typed API
that does not expose raw pointers, so compression can be reconsidered in the stage 7
optimization work.

## Consequences
Pointers retain native width, avoiding cage constraints and pointer translation. Heap
objects can be larger than under compression. Revisit only with measurements and a
design that covers literals and external heap fragments.

## References
- `ref/otp-29/erts/emulator/beam/erl_term.h` — pointer-bearing term representation.
- `ref/otp-29/erts/emulator/beam/erl_process.h` — process heap and heap fragments.
- `docs/plan.md` §Memory model and §Acceleration techniques.
- Related: [ADR 0001](0001-term-format.md), [ADR 0006](0006-process-memory.md).
