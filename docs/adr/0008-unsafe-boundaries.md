# ADR 0008: Explicitly scoped unsafe Rust

- Status: Accepted
- Date: 2026-09-25

## Context
A runtime needs low-level memory access in term representation, collection, dispatch,
NIF boundaries, and JIT code. Restricting unsafe to term and GC would make register
access in the interpreter costly. The goal is OTP 29.1.1 compatibility and performance
ahead of Go, near Rust.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Permit `unsafe` in `arinsal-term`, `arinsal-gc`, the interpreter hot loop,
`arinsal-nif`, and JIT code. Every unsafe block must have a `SAFETY:` comment. Run Miri
on term and GC unit tests.

## Consequences
Hot paths can use unchecked access where justified, while the allowed areas and safety
rationale remain reviewable. Unsafe outside these components is excluded unless this
decision is amended; Miri coverage does not prove all unsafe code sound.

## References
- `docs/plan.md` §Architecture (initial unsafe boundary).
- `docs/roadmap.md` §2 (ADR
  0008).
- Related: [ADR 0004](0004-instruction-format.md), [ADR 0007](0007-gc-points.md), [ADR 0014](0014-nif-abi.md).
