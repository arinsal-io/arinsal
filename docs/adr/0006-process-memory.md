# ADR 0006: Contiguous process stack and heap

- Status: Accepted
- Date: 2026-09-25

## Context
Per-process memory and copying collection are central to BEAM semantics and the memory
goal. The runtime must support OTP 29.1.1 behavior, including `+h`, while keeping the
common process allocation compact.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Give each process one contiguous memory block, with the stack growing down and the heap
growing up. Start at approximately 64 words by default, make the initial size
configurable, and support the `+h` option.

## Consequences
Stack and heap bounds can be checked together, and collection can scan one region. A
process may need that region to grow. Revisit sizing only with compatibility evidence or
memory measurements.

## References
- `ref/otp-29/erts/emulator/beam/erl_process.h` — process stack and heap state.
- `ref/otp-29/erts/emulator/internal_doc/GarbageCollection.md` — heap collection model.
  - `docs/plan.md` §Memory model.
- Related: [ADR 0007](0007-gc-points.md).
