# Architecture Decision Records

Accepted decisions for the Arinsal runtime. The reference baseline is Erlang/OTP 29.1.1 and Elixir 1.20.4-otp-29.

| Number | Title | Status | Decision |
| --- | --- | --- | --- |
| 0001 | [Term representation](0001-term-format.md) | Accepted | Use OTP's 64-bit tagged term layout. |
| 0002 | [No compressed 32-bit pointers in version 1](0002-pointer-compression.md) | Accepted | Keep native-width pointers and revisit only with evidence. |
| 0003 | [Shared terms use a free header subtag](0003-shared-term-tag.md) | Accepted | Encode shared terms as boxed values under a free header subtag. |
| 0004 | [Resolved internal instruction array](0004-instruction-format.md) | Accepted | Use compact per-module `Instr` arrays with resolved operands. |
| 0005 | [Stable Rust match-loop dispatch](0005-interpreter-dispatch.md) | Accepted | Dispatch with `loop { match }` on stable Rust. |
| 0006 | [Contiguous process stack and heap](0006-process-memory.md) | Accepted | Keep a downward-growing stack and upward-growing heap in one block. |
| 0007 | [Collect only at instruction boundaries](0007-gc-points.md) | Accepted | Collect at explicit safe points; BIF/NIF allocation can use fragments. |
| 0008 | [Explicitly scoped unsafe Rust](0008-unsafe-boundaries.md) | Accepted | Allow documented unsafe only in named runtime components. |
| 0009 | [Unified per-process MPSC input queue](0009-mailbox-and-signals.md) | Accepted | Queue messages and signals together and atomically detach input. |
| 0010 | [Generation-tagged process identifiers](0010-process-table.md) | Accepted | Use slot-plus-generation pids and `sharded-slab` semantics. |
| 0011 | [Epoch reclamation for shared structures](0011-epoch-reclamation.md) | Accepted | Reclaim code and shared tables with `crossbeam-epoch`. |
| 0012 | [Two-version code table](0012-code-versions.md) | Accepted | Keep current/old code and atomically switch active generation. |
| 0013 | [Deterministic scheduler simulation](0013-deterministic-mode.md) | Superseded | Removed 2026-11-13: erts has no simulation mode. |
| 0014 | [OTP 29 NIF ABI compatibility](0014-nif-abi.md) | Accepted | Implement OTP NIF API 2.18 (180 functions) with the matching C ABI. |
| 0015 | [Embed preloaded BEAM modules](0015-preloaded-beams.md) | Accepted | Embed 22 preloaded modules and load other code from OTP's root. |
| 0016 | [Build from pinned OTP specifications](0016-pinned-otp-specifications.md) | Accepted | Generate interfaces from checked-in OTP 29.1.1 specifications. |
| 0017 | [Apache-2.0 with Ericsson attribution](0017-license.md) | Accepted | Use Apache-2.0 and an Ericsson-attribution `NOTICE`. |
| 0018 | [Runtime and development libraries](0018-libraries.md) | Accepted | Use the selected libraries and OTP-compatible implementations listed in the ADR. |
