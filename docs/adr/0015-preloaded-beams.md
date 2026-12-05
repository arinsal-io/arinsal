# ADR 0015: Embed preloaded BEAM modules

- Status: Accepted
- Date: 2026-09-25

## Context
ERTS starts with a fixed set of preloaded modules, while the rest of OTP and Elixir are
distributed as ordinary files. Arinsal targets OTP 29.1.1 and must launch applications
through the familiar root layout.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Embed the 22 preloaded modules from `erts/preloaded/ebin` in the executable with
`include_bytes!`. Load all remaining OTP and Elixir modules from the installed OTP
29.1.1 tree selected by `-root` or `ROOTDIR`.

## Consequences
Startup does not depend on locating preloaded module files separately, while normal
`lib/` discovery remains available to `mix` and `rebar3`. The embedded set must be
regenerated when the supported OTP release changes.

## References
- `ref/otp-29/erts/preloaded/ebin/` — preloaded BEAM files.
- `ref/otp-29/erts/preloaded/src/` — preloaded module sources.
- `docs/roadmap.md` §1.1
  and §2 (ADR 0015).
- Related: [ADR 0016](0016-pinned-otp-specifications.md).
