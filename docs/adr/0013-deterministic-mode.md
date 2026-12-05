# ADR 0013: Deterministic scheduler simulation

- Status: Superseded (2026-11-13): the simulated scheduler was removed; erts has no such mode and Arinsal runs one real node per OS process.
- Date: 2026-09-25

## Context
Concurrency bugs are difficult to reproduce if scheduler order and time depend on
machine timing. Adding deterministic behavior after the scheduler is built would require
replacing global clock and random calls. The runtime must still match OTP 29.1.1 in
normal mode.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Add `+Zsim SEED` at the start of stage 2. Simulation uses one thread, scheduler order
derived from the seed, and virtual time. Pass `Clock` and `Rng` abstractions into the
scheduler rather than calling global sources.

## Consequences
Tests can replay scheduler decisions from a seed, but simulation intentionally does not
model parallel execution. Normal mode remains the compatibility path. Revisit simulation
mechanics when scheduler behavior is implemented; retain seed reproducibility as the
contract.

## References
- `docs/plan.md` §Scheduler and §Low-level first-day decisions.
- `docs/roadmap.md` §2
  (ADR 0013) and §4 (stage 2).
- Related: [ADR 0009](0009-mailbox-and-signals.md).
