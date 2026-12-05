# ADR 0016: Build from pinned OTP specifications

- Status: Accepted
- Date: 2026-09-25

## Context
Opcode, BIF, and NIF interfaces are generated from OTP metadata. Builds must not depend
on the mutable state or presence of a separate `ref/otp` worktree, and the only
supported behavior baseline is OTP 29.1.1.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Keep copies of `genop.tab`, `bif.tab`, and `erl_nif_api_funcs.h` in `spec/otp-29.1.1/`.
Have `build.rs` read those copies, not `ref/`. Treat a change of OTP baseline as an
explicit update that regenerates these inputs.

## Consequences
Builds are reproducible without the source worktree, and an OTP upgrade presents its
generated interface changes in one reviewable diff. The copies must be kept aligned with
the selected OTP tag.

## References
- `ref/otp-29/lib/compiler/src/genop.tab` and `ref/otp-29/erts/emulator/beam/bif.tab` —
  source tables.
- `ref/otp-29/erts/emulator/beam/erl_nif_api_funcs.h` — NIF
  declarations.
- `docs/roadmap.md` §1.1 and §2 (ADR 0016).
- Related: [ADR 0014](0014-nif-abi.md), [ADR 0015](0015-preloaded-beams.md).
