# ADR 0004: Resolved internal instruction array

- Status: Accepted
- Date: 2026-09-25

## Context
The loader needs an internal representation that runs efficiently in a stable Rust
interpreter and can later feed a JIT. OTP 29.1.1 bytecode and loaded module data are the
compatibility boundary; repeatedly resolving operands in the dispatch loop would add
overhead.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Translate code to a per-module array of Rust `enum Instr` values with operands stored
inline and a target size of at most 24 bytes. Resolve operands during loading to
register numbers, literal pointers, or export indices. Leave room for a last-use flag
and type information from the `Type` chunk.

## Consequences
The interpreter can dispatch on typed instructions without repeated symbolic lookup, and
the representation can serve as JIT input. The layout is Arinsal-owned, not a stable
external format; revisit its size or fields when profiling and JIT work justify it.

## References
- `ref/otp-29/erts/emulator/beam/beam_load.c` — OTP code loading and operand
  preparation.
- `ref/otp-29/erts/emulator/beam/erl_term.h` — term operands and
  literals.
- `docs/plan.md` §Architecture and §Acceleration techniques.
