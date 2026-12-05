# ADR 0017: Apache-2.0 with Ericsson attribution

- Status: Accepted
- Date: 2026-09-25

## Context
Arinsal is a Rust reimplementation of erts and will port logic from OTP C sources. The
project needs a clear license for its own work and attribution for Ericsson-originated
material, compatible with the selected OTP licensing approach.

The decision must preserve behavioral compatibility with OTP 29.1.1, support the goal of beating Go and approaching Rust, and respect the runtime memory goals.

## Decision
License Arinsal under Apache-2.0 and include a `NOTICE` file attributing Ericsson.

## Consequences
The project uses a permissive license and records upstream attribution. This decision
does not itself determine the licensing of third-party dependencies; dependency
licensing remains subject to the project's stated allowlist. Revisit if legal review
identifies a conflict.

## References
- `docs/roadmap.md` §2 (ADR 0017) and stage 0 task S0.1.
- `docs/plan.md` §Goal and
  principle — reuse OTP Erlang code, reimplement the C runtime.
