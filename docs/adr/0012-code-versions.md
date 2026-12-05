# ADR 0012: Two-version code table

- Status: Accepted
- Date: 2026-09-25

## Context
OTP supports loading new code while processes may still execute an older version.
Arinsal must preserve OTP 29.1.1 code-loading behavior without stopping schedulers to
replace a module.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Keep current and old versions in the export table. Switch the active generation with one
atomic write, following the versioning model in OTP's `CodeLoading.md`.

## Consequences
Hot code replacement can change the active version without pausing scheduler threads,
while the old version remains available where OTP semantics require it. The
implementation is limited to two versions; revisit if differential behavior or OTP
changes require another model.

## References
- `ref/otp-29/erts/emulator/internal_doc/CodeLoading.md` — current/old code and code
  purge.
- `ref/otp-29/erts/emulator/beam/beam_load.c` — module loading.
- `docs/plan.md` §Low-level first-day decisions.
- Related: [ADR 0011](0011-epoch-reclamation.md), [ADR 0015](0015-preloaded-beams.md).
