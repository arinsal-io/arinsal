# ADR 0003: Shared terms use a free header subtag

- Status: Accepted
- Date: 2026-09-25

## Context
Sharing immutable terms can avoid copying large messages and ETS reads, while preserving
compatibility with OTP's 64-bit tagged-term model. All four primary tags are already
assigned. Fourteen of the sixteen header-subtag values have assigned subtypes; `0x1` is
available, while `0xF` is reserved for external terms.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
Reserve header subtag `0x1` for a shared term. Represent the term as a boxed header whose
payload points to shared storage managed by reference counting, following the existing
`BIN_REF` pattern.

## Consequences
No primary tag is displaced, and sharing is explicit in the boxed representation. The
selected subtag must remain reserved by Arinsal. Revisit if a later OTP baseline
consumes the value or if measurements show sharing is not beneficial.

## References
- `ref/otp-29/erts/emulator/beam/erl_term.h` — `TAG_PRIMARY_*`, `_HEADER_SUBTAG_MASK`,
  and `BIN_REF` definitions.
- `docs/plan.md` §Architecture and §Memory model.
- Related: [ADR 0001](0001-term-format.md), [ADR 0002](0002-pointer-compression.md).
