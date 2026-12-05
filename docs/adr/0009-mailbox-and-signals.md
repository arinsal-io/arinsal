# ADR 0009: Unified per-process MPSC input queue

- Status: Accepted
- Date: 2026-09-25

## Context
BEAM requires signal ordering, including messages and link, monitor, and exit signals.
The runtime targets concurrent process delivery without a lock on every process mailbox,
while matching OTP 29.1.1 semantics.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Use one lock-free MPSC queue per process for both messages and signals. The receiver
takes ownership of pending input with one atomic exchange.

## Consequences
Messages and control signals share sender ordering, and receiving can detach a batch
cheaply. Queue implementation and reclamation must preserve ordering and safe concurrent
access. Revisit against differential signal-order tests or contention measurements.

## References
- `ref/otp-29/erts/emulator/internal_doc/` — signal semantics, including the
  `NewLinking.tla` model where available.
- `ref/otp-29/erts/emulator/beam/erl_process.h` — process signal/mailbox state.
- `docs/plan.md` §Messages and §Scheduler.
- Related: [ADR 0011](0011-epoch-reclamation.md), [ADR 0013](0013-deterministic-mode.md).
