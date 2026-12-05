# ADR 0007: Collect only at instruction boundaries

- Status: Accepted
- Date: 2026-09-25

## Context
Moving collection invalidates pointers into a process heap. BIF and NIF Rust code may
hold terms in local variables and has no handle-scope mechanism. OTP compatibility and
predictable performance require a defined safe point for collection.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Run GC only between instructions at explicit points such as `allocate`, `test_heap`, and
calls, where the number of live X registers is known. BIFs and NIFs do not trigger GC in
the middle of a call; when their process heap lacks room, they allocate into a heap
fragment.

## Consequences
Term locals remain valid during a BIF/NIF call and the collector sees known roots. Heap
fragments add allocation and later collection work. Revisit only if the runtime adopts a
safe rooting API and evidence justifies changing the boundary.

## References
- `ref/otp-29/erts/emulator/internal_doc/GarbageCollection.md` — collection and roots.
- `ref/otp-29/erts/emulator/beam/erl_process.h` — process heap fragments and register
  state.
- `docs/plan.md` §Memory model.
- Related: [ADR 0006](0006-process-memory.md),
  [ADR 0014](0014-nif-abi.md).
