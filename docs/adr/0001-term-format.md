# ADR 0001: Term representation

- Status: Accepted
- Date: 2026-09-25

## Context
Arinsal must preserve OTP 29.1.1 term semantics while making comparison, hashing, ETF,
and garbage-collection logic portable from ERTS. The performance target is to beat Go
and approach Rust, with compact per-process memory; inventing a different tagging scheme
would add translation without helping that goal.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Represent each term as a 64-bit word using the primary tags, immediate tags, and six-bit
header subtags defined by OTP's `erl_term.h`. Keep the BEAM tag layout, including its
header/list/boxed/immediate primary categories.

## Consequences
OTP term algorithms can be ported against a familiar representation, and the choice
leaves room for immediate values and boxed heap objects. It commits the runtime to
64-bit terms; tag redesign is out of scope unless compatibility or measured performance
requires it.

## References
- `ref/otp-29/erts/emulator/beam/erl_term.h` — term tags and header subtags.
- `docs/plan.md` §Architecture and §Memory model.
- Related: [ADR 0003](0003-shared-term-tag.md), [ADR 0006](0006-process-memory.md).
