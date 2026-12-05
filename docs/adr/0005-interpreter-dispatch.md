# ADR 0005: Stable Rust match-loop dispatch

- Status: Accepted
- Date: 2026-09-25

## Context
The first interpreter must be maintainable and compile on the pinned stable Rust
toolchain. OTP 29.1.1 behavioral compatibility is mandatory; early dispatch tricks would
be a poor trade against a later JIT as the performance route toward beating Go and
approaching Rust.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Implement dispatch as `loop { match instruction { ... } }` in stable Rust. Do not depend
on nightly `become` for explicit tail calls.

## Consequences
The implementation stays on stable Rust and starts with a straightforward control-flow
model. Dispatch may not be the final fastest option; measured JIT work in stage 7 is the
reconsideration point.

## References
- `docs/plan.md` §Architecture and §Acceleration techniques.
- `docs/roadmap.md` §2 (ADR
  0005) and §4 (stage 7).
- Related: [ADR 0004](0004-instruction-format.md).
