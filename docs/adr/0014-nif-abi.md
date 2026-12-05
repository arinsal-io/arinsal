# ADR 0014: OTP 29 NIF ABI compatibility

- Status: Accepted
- Date: 2026-09-25

## Context
Existing OTP NIF binaries, including `crypto`, must load without recompilation.
Compatibility is defined by OTP 29.1.1's NIF ABI. The VM's term word can be exposed to
NIFs only through the documented functions, maintaining control over term access.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Export `enif_*` symbols from the Rust executable as `#[no_mangle] extern "C"` functions
(`-rdynamic` on Linux, `-export_dynamic` on macOS) and load shared objects with
`libloading`. Reproduce `ErlNifEntry`, `ErlNifBinary`, and `ErlNifResourceTypeInit`
byte-for-byte. Implement NIF API 2.18 with its 180 functions. `ERL_NIF_TERM` is the
Arinsal term word; NIFs access it through `enif_*` only. Verify with the S0.10 spike
before stage 1.

## Consequences
OTP 29 NIF binaries can use the expected ABI and function table. ABI layout and symbol
exports are platform-sensitive and require compatibility checks. This commits to API
2.18; a later OTP baseline requires a deliberate ABI update.

## References
- `ref/otp-29/erts/emulator/beam/erl_nif.h` and `erl_nif_api_funcs.h` — ABI structures
  and API list.
- `spec/otp-29.1.1/erl_nif.h` and `erl_nif_api_funcs.h` — pinned build
  inputs; 180 declarations.
- `docs/plan.md` §NIF, BIF, ports, and runtime extensions.
- Related: [ADR 0001](0001-term-format.md), [ADR 0007](0007-gc-points.md).
