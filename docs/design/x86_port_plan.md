# x86_64 BeamAsm Port Plan

Reference: OTP 29.1.1 / ERTS 17.1. This is an inventory and implementation plan only; no x86 code is added here.

## Current state and build check

`crates/a64` is a standalone AArch64 encoder, code buffer, and executable-memory crate. `crates/beamasm` is the native module/runtime emitter, and directly imports `arinsal_a64::{buf, enc, exec}` throughout its emitter modules. It has no assembler trait or architecture-neutral instruction layer. A cross-target `cargo check` therefore does not select an x86 implementation: it compiles ARM encodings on x86 and exposes current architecture-gated API gaps. On `x86_64-apple-darwin`, `cargo check --workspace` reaches `arinsal-beamasm` and fails at three imports of `rt::arinsal_enter_native_return` (`dispatch.rs`, `module.rs`, `yield_frag.rs`). `rt.rs` defines that extern only under `target_arch = "aarch64"`; its implementation is AArch64 inline assembly, so this is missing x86 runtime entry/return code, not a typo in the cfg. The same build emits unused-macro warnings for the AArch64 symbol/assembly macros in `rt.rs`. On `x86_64-unknown-linux-gnu`, the full workspace check stops in `libz-sys` before reaching `arinsal-beamasm`: cross `pkg-config` has no target zlib sysroot, and `cc-rs` cannot find `x86_64-linux-gnu-gcc`. The crate-only `cargo check -p arinsal-beamasm --target x86_64-unknown-linux-gnu` hits the same `libz-sys` build-script failure through a dependency, before Rust checks the emitter crate.

## erts source map to current Rust

| erts source (`jit/x86`) | Closest existing Rust port in `crates/beamasm/src` | Porting note |
|---|---|---|
| `beam_asm.hpp` | `module.rs`, `types.rs`, `regcache.rs`, `lib.rs` | Base assembler/registers, operands, register cache and ABI constants; architecture-specific core must be x86-specific. |
| `beam_asm_global.cpp` | `dispatch.rs`, `raise_frag.rs`, `receive_frag.rs`, `yield_frag.rs` | Process-wide entry, dispatch, exception, receive and context-switch fragments. |
| `beam_asm_global.hpp.pl` | No direct Rust generator | Generate/declare x86 global fragment IDs alongside x86 fragment implementations. |
| `beam_asm_module.cpp` | `module.rs` | Per-module code, labels, code/data layout and finalization. |
| `instr_arith.cpp` | `arith.rs` | Integer arithmetic and bitwise operations. |
| `instr_bif.cpp` | `bif.rs`, `misc.rs` | BIF/export/apply calls and runtime transitions. |
| `instr_bs.cpp` | `bs_match.rs`, `bs_construct.rs`, `bs_fast.rs` | Bit syntax matching/construction, including optimized shapes. |
| `instr_call.cpp` | `module.rs`, `bif.rs`, `misc.rs` | Calls, tail calls, apply and returns. |
| `instr_common.cpp` | `construct.rs`, `compare.rs`, `guard.rs`, `catch.rs`, `misc.rs` | Shared move, test, allocation, compare and exception operations. |
| `instr_float.cpp` | `float.rs` | Floating point operations, with x86 SSE2/AVX forms. |
| `instr_fun.cpp` | `fun.rs`, `misc.rs` | Fun construction, closures and fun calls. |
| `instr_guard_bifs.cpp` | `guard.rs`, `compare.rs`, `bif.rs` | Guard BIFs and their fallback fragments. |
| `instr_map.cpp` | `map.rs` | Flat/hash map operations and helpers. |
| `instr_msg.cpp` | `receive.rs`, `receive_frag.rs`, `misc.rs` | Receive loop, mailbox operations and message instructions. |
| `instr_records.cpp` | `records.rs` | Record checks and access. |
| `instr_select.cpp` | `select.rs` | Select value/tuple-arity dispatch. |
| `instr_trace.cpp` | `dispatch.rs`, `module.rs` | Trace/breakpoint trampolines and code patching. |
| `process_main.cpp` | `rt.rs`, `dispatch.rs`, `yield_frag.rs` | Native entry, scheduler transition and process register save/restore. |
| `ops.tab` | No direct Rust port module | Specific-op rewrite data; shared generated op semantics should not be duplicated by ISA. |
| `generators.tab` | No direct Rust port module | Opcode-to-emitter dispatch; use the same generated specific-op layer, then dispatch to architecture emitter. |
| `predicates.tab` | No direct Rust port module | Specific-op rewrite predicates; architecture-independent unless a predicate is explicitly ISA-dependent. |

The table identifies semantic destinations, not a claim that the ARM Rust implementation is already a complete line-for-line port of every listed x86 file. Shared BEAM semantics should remain shared only where the erts code itself is shared; instruction selection, ABI and runtime fragments remain target-specific.

## Structural differences in erts

### Register map and ABI

AArch64 `jit/arm/beam_asm.hpp` reserves x19 for scheduler registers, x20 for Erlang stack `E`, x21 for `c_p`, w22 for reductions, x23 for heap top, x24 for active code index, and x25–x28/x15–x16 for six register-backed X registers (debug builds alter the callee/caller split). The ABI passes the first six C arguments in x0–x5; LR is x30, and ordinary Erlang continuation addresses are managed through the Erlang stack.

x86 `jit/x86/beam_asm.hpp` uses rbx for scheduler registers, r13 for `c_p`, r14d for reductions, r15 for heap top, and r12 for active code index. `E` is rsp with `NATIVE_ERLANG_STACK`; otherwise it is rbp, with rbp also serving as a saved Erlang stack pointer in the runtime-stack configuration. C argument registers vary between SysV and Win64. Calls/returns use the native stack and return address; the x86 emitter also handles runtime/native frame layout, stack alignment, callee-save state, red-zone avoidance and Win64 shadow space. The x86 allocator must encode the selected ABI and build configuration as erts does; it cannot reuse ARM register constants.

### Global fragments and per-instruction emitters

Both `beam_asm_global.cpp` files emit named global fragments in a predeclared label set, align and bind each fragment, finalize a contiguous code region, flush/protect executable memory, build metadata ranges, then publish pointers. Their instruction bodies are not structurally interchangeable. ARM explicitly saves/restores LR and uses pair loads/stores and branch instructions. x86 uses call/return stack slots, explicit frame prologues/epilogues and `jmp`/conditional jumps, with platform-dependent frame and argument rules. x86 additionally selects AVX/SSE sequences based on CPU features in paths such as stack/heap synchronization and bit operations; BMI2 and other extension instructions require the same feature gating as erts.

Each `instr_*.cpp` shares the same opcode semantics at a high level, but emits different instruction sequences because x86 has variable-length instructions, condition flags, two-/three-operand forms, implicit registers (`rax/rdx/rcx` for division/shifts), memory-destination forms, and ISA feature-dependent instructions. ARM relies on fixed-width instructions, explicit compare/branch conditions, register-offset addressing, and pair/pre/post-index loads/stores. `beam_asm_module.cpp` also has target-specific branch reach, code alignment, patching and relocation behavior. Do not copy ARM emission sequences and translate mnemonic names mechanically; port each x86 function's sequence and control flow from its own erts source.

## Encoder scope from the x86 source scan

A source scan of every `a.<name>(...)` in x86 `.cpp`/`.hpp` found **113 distinct API names**. This includes asmjit buffer/label and raw-data helpers, not just CPU instructions. The names are:

`add`, `align`, `and_`, `andpd`, `bind`, `bswap`, `bt`, `btc`, `bzhi`, `call`, `cmova`, `cmovae`, `cmovbe`, `cmove`, `cmovg`, `cmovne`, `cmovns`, `cmovnz`, `cmovs`, `cmp`, `cqo`, `cvtsi2sd`, `dec`, `div`, `embed`, `embed_double`, `embed_label`, `embed_uint64`, `embed_uint8`, `emit`, `hlt`, `idiv`, `imul`, `inc`, `ja`, `jae`, `jb`, `jbe`, `je`, `jg`, `jge`, `jl`, `jle`, `jmp`, `jne`, `jnz`, `jo`, `js`, `jz`, `lea`, `leave`, `lock`, `long_`, `lzcnt`, `mov`, `movbe`, `movq`, `movsd`, `movsx`, `movsxd`, `movups`, `movzx`, `mul`, `mulx`, `neg`, `new_label`, `new_named_label`, `nop`, `not_`, `offset`, `or_`, `pext`, `pop`, `popcnt`, `push`, `punpcklqdq`, `rep`, `ret`, `rol`, `ror`, `sal`, `sar`, `sarx`, `section`, `set_offset`, `seta`, `setae`, `setb`, `setne`, `setnz`, `shl`, `short_`, `shr`, `shrx`, `stosq`, `sub`, `test`, `ucomisd`, `ud2`, `vandpd`, `vcvtsi2sd`, `vmovdqu`, `vmovq`, `vmovsd`, `vmovups`, `vpermilpd`, `vpinsrq`, `vptest`, `vpxor`, `vucomisd`, `vzeroupper`, `xchg`, `xor_`.

There are **113 distinct names** in the source scan. `short_` and `long_` are asmjit encoding selectors, while label, section, and data-buffer operations are not CPU instructions. Implement the exact source-used forms, grouped by operand shape:

- Integer ALU: `add/sub/and_/or_/xor_/cmp/test` use Gp←Gp, Gp←imm, Gp←Mem, Mem←Gp/imm; register views include 8/16/32/64-bit aliases. `neg/not_/inc/dec` are unary Gp or Mem. `imul` uses 2- and 3-operand Gp forms plus immediate; `mul/div/idiv` use implicit rax/rdx. `cqo` is zero-operand.
- Branch/condition: conditional moves (`cmov*`) and `set*` consume condition-specific Gp/byte-Gp operands; jumps (`j*`, `jmp`, `call`, `ret`) take labels, resolved addresses, registers or memory-indirect targets. `short_` and `long_` select branch encoding size. `push/pop/leave` and `xchg` include stack, Gp and memory forms; `lock`/`rep` prefix chained instructions.
- Address/data: `lea` is Gp, Mem; `mov/movzx/movsx/movsxd/movbe` cover register/register, register/memory, memory/register and immediate where legal; `bswap` takes 32/64-bit Gp. `bt/btc` take Gp/Mem plus immediate/Gp bit index. `bzhi/pext/mulx/sarx/shrx/lzcnt/popcnt` are three-/two-operand BMI/ABM forms as written in the source.
- FP/SIMD: scalar `cvtsi2sd/vcvtsi2sd`, `movsd/vmovsd`, `ucomisd/vucomisd`; packed `andpd/vandpd`, `movq/vmovq`, `movups/vmovups/vmovdqu`, `punpcklqdq`, `vpermilpd`, `vpinsrq`, `vptest`, `vpxor`, and `vzeroupper`. Forms use xmm registers, Gp, memory, immediate lane selectors, and AVX's explicit destination merge operands.
- Code/data buffer API: `new_label/new_named_label/bind`, `align`, `section`, `offset`, `set_offset`, `embed/embed_double/embed_label/embed_uint64/embed_uint8`, `emit`, `nop`, `ud2`, `hlt`.

This is an API-form inventory, not a complete encoding specification. Before implementation, turn the source calls into a checked machine-readable mnemonic/form list including operand widths, feature gates, and memory addressing forms, then test those forms against asmjit output or an independent assembler. The first implementation milestone is a code buffer/fixup model with x86 relocation and executable-memory rules, followed by the used base integer, control-flow, memory, and SSE2 forms; AVX/BMI forms must remain gated exactly as in OTP.

## Crate layout proposal

Mirror erts's common versus per-architecture split without inserting an assembler trait/adapter between emitters and encoder:

- Keep `crates/a64` as the current ARM encoder, buffer and executable-memory crate; do not move or rename it in the x86 bring-up task.
- Add sibling `crates/x64` for x86_64 encoding, labels/fixups, code/data sections, relocations and executable-memory support. Its package name should follow repository naming (`arinsal-x64`).
- Split `crates/beamasm` into `common/` for architecture-neutral BEAM arguments, specific-op dispatch and semantic helpers; retain `arm/` emitters that use `arinsal_a64`; add `x86/` emitters using `arinsal_x64`. Keep the public runtime integration facade small and target-select only at the module boundary. This mirrors `jit/beam_jit_common.*` plus sibling `jit/arm` and `jit/x86` and preserves direct, statically typed calls to each encoder.
- Move shared implementation only when both erts directories really share that algorithm/API; target-specific emission must remain in separate `arm` and `x86` modules. No `Assembler` trait is proposed because the encoders have materially different instruction and addressing models and erts does not put such an abstraction between them.
- Add x86 executable memory support from `jit/beam_jit_main.cpp` and platform VM code, rather than assuming the AArch64 `MAP_JIT`/icache path is the x86 path. Include macOS x86 under Rosetta and Linux x86_64 separately in the platform tests.

## Rosetta validation on this Mac

`arch -x86_64 /usr/bin/true` succeeds (exit 0), so Rosetta can execute x86_64 macOS binaries on this host. Once an x86 JIT and x86 runtime ABI exist, use an x86_64 build under `arch -x86_64` for actual native JIT validation; this check alone proves only Rosetta installation, not that current Arinsal emits or runs x86 code.

## Proposed ≤1 hour work boxes

Each row is a bounded work box of no more than one hour, with a narrow reviewable artifact. If a box reaches its limit, split its remaining forms/functions into a follow-up box before implementation proceeds.

| Box | Focus | Deliverable |
|---|---|---|
| E1 | Verify instruction-call scan | Reproducible complete 113-name scan with source path/line for every call. |
| E2 | Operand form inventory | Machine-readable used forms, operand widths, memory widths and instruction feature gates. |
| E3 | x64 buffer model | Section representation, offsets, alignment and byte append primitives. |
| E4 | Labels and local fixups | Label IDs, bind semantics and forward/backward local fixups. |
| E5 | Branch/call relocation | Relative near/short branches, call sites and external relocation records. |
| E6 | Embedded data and sections | Code/data section switching, data alignment and integer/double/label embedding. |
| E7 | x86 macOS executable memory | Allocation, write/protect transition, deallocation and required cache handling. |
| E8 | x86 Linux executable memory | Linux mapping/protection behavior and error propagation. |
| E9 | GPR/register views | 8/16/32/64-bit aliases and validation of legal register encodings. |
| E10 | ALU register/immediate | `add/sub/and_/or_/xor_` used Gp forms and immediate-width selection. |
| E11 | ALU memory forms | Used memory source/destination and immediate-to-memory forms. |
| E12 | Compare/test/unary forms | `cmp/test/neg/not_/inc/dec` used forms. |
| E13 | Move and address forms | `mov/lea` Gp, immediate and memory forms. |
| E14 | Extend and byte swap forms | `movzx/movsx/movsxd/bswap/movbe` exact used forms. |
| E15 | Control transfer forms | `call/jmp/ret`, register/memory indirect forms and prefix selectors. |
| E16 | Conditional branch forms | Used short/near conditional jumps and exact condition encoding. |
| E17 | Conditional data forms | Used `cmov*` and `set*` register-width forms. |
| E18 | Stack forms | `push/pop/leave`, stack-pointer immediates and C-frame operations. |
| E19 | Implicit multiply/divide forms | `mul/imul/div/idiv/cqo` and implicit RAX/RDX rules. |
| E20 | Shift/rotate forms | Immediate and CL-count forms for shifts/rotates. |
| E21 | BMI/ABM forms | `bzhi/mulx/pext/sarx/shrx/lzcnt/popcnt` and exact CPU feature predicates. |
| E22 | SSE2 scalar forms | Used scalar double moves, conversions and compares. |
| E23 | SSE2 packed forms | Used packed moves, logic and unpack forms. |
| E24 | AVX scalar forms | VEX scalar conversion/move/compare forms. |
| E25 | AVX packed forms | Used vector moves, permute, insert, test, xor and upper-state cleanup. |
| E26 | Prefix/string/atomic forms | `lock`, `rep`, `stosq`, `xchg` used encodings. |
| E27 | Trap and padding forms | `ud2`, `hlt`, `nop`, and all branch/data alignment effects. |
| E28 | Encoder form tests, part 1 | Golden bytes for register/immediate/memory integer and move forms. |
| E29 | Encoder form tests, part 2 | Golden bytes for control/stack, SSE/AVX and extension forms. |
| R1 | Shared versus target module boundary | Exact common/runtime ownership matching erts `beam_jit_common.*`, `arm`, and `x86`. |
| R2 | x86 ABI constants | Register map, SysV/Win64 argument mapping, stack/frame configuration and compile-time layout checks. |
| R3 | x86 native entry/return | Entry ABI and return bridge with callee-save preservation. |
| R4 | Erlang/runtime stack transitions | Runtime stack, Erlang stack save/restore and frame-pointer variants. |
| R5 | Module code/data finalization | Module code/data layout, relocations, labels, metadata and published entries. |
| R6 | Global fragment table | Predeclared fragment labels, ordered emission and range metadata. |
| R7 | Scheduler dispatch fragment | Entry dispatch and continuation transfer. |
| R8 | Yield/reduction fragment | Reduction accounting, scheduler exit and resume path. |
| R9 | GC/runtime call frame | Register synchronization and GC helper transition. |
| R10 | Exception/catch fragments | Exception propagation, catch transfer and runtime frame unwind. |
| R11 | Receive/yield fragments | Receive loop, timeout, mailbox and yield paths. |
| R12 | Trace/breakpoint fragments | Trace return addresses, breakpoint entry and patching. |
| I1 | Integer constants and moves | Basic move/immediate/swap instruction handlers. |
| I2 | Integer add/subtract | Add/sub/negation and overflow/error paths. |
| I3 | Integer multiply/divide | Multiplication, division and remainder handler families. |
| I4 | Bitwise and shifts | Bitwise, rotate and shift instruction families. |
| I5 | Float arithmetic | Float instruction validation and add/sub/mul/div emission. |
| I6 | Float conversions/comparisons | Conversion, compare and condition handling. |
| I7 | Heap and process instructions | Allocation, heap tests, frame setup and teardown. |
| I8 | Term construction and tuple/list access | List/tuple construct, unpack and update instructions. |
| I9 | Type guard instructions | Immediate/header/type tests and guard BIF emission. |
| I10 | Comparison instructions | Term comparison fast paths and shared fallback paths. |
| I11 | BIF call families | BIF calls, trapping calls and argument/result register handling. |
| I12 | External/local calls | Calls, tail calls, apply and return instruction families. |
| I13 | Fun and closure instructions | Fun allocation, lambda trampoline and fun call paths. |
| I14 | Map lookup instructions | Flat-map and hash-map lookup paths. |
| I15 | Map mutation instructions | Map update/put and boolean map helpers. |
| I16 | Record instructions | Record tests, field access and fallback calls. |
| I17 | Select instructions | Linear/binary select and tuple-arity dispatch. |
| I18 | Bit syntax matching, scalar | Match setup, integer and string segment paths. |
| I19 | Bit syntax matching, binary/UTF | Binary, UTF and optimized segment paths. |
| I20 | Bit syntax construction | Integer/binary/UTF construction and error paths. |
| I21 | Bit syntax append/fast paths | Append, private append and feature-gated fast paths. |
| I22 | Message send/receive | Send, receive loop and mailbox instructions. |
| I23 | Debug/trace instruction handlers | Breakpoint and trace instruction paths. |
| I24 | Opcode dispatch integration | x86 emitter registration and generated specific-op dispatch. |
| I25 | x86 differential validation | Targeted per-family difftests against `erl` on Rosetta/x86 host. |
| I26 | x86 runtime acceptance | Loader, scheduler, process ABI and full x86 acceptance gate. |
The sequence is dependency-aware: E1–E2 define the encoder scope; E3–E8 establish its buffer, relocation and executable-memory contracts; E9–E27 implement the used instruction forms; E28–E29 gate the encoder. R1–R12 establish x86 module/runtime structures and fragments. I1–I24 port emitter families and connect generated opcode dispatch; I25–I26 validate behavior under Rosetta or on native x86_64. Runtime ports must follow the x86 C++ order and layouts, not reuse ARM generated code.
