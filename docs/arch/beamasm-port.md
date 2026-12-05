# BeamAsm ARM64 to Rust Port Map

Reference: OTP 29.1.1 / ERTS 17.1, Apple M1 Pro (macOS arm64), Rust 2024.
Owner decision (2026-09-26): Arinsal baseline JIT is a 1:1 Rust port of BeamAsm arm64 (~22k lines C++), replacing Cranelift baseline (`crates/jit`, `crates/vm/src/jit_hook.rs`).

## 1. Inventory of BeamAsm Sources

| File | Lines | Purpose | asmjit Features Used |
|---|---|---|---|
| `jit/beam_jit_common.cpp` | 1420 | Common module assembler routines, relocations, rodata | `CodeHolder`, `Section`, `relocate_to_base`, `Label` |
| `jit/beam_jit_common.hpp` | 602 | Base assembler classes, label maps, error handler | `BaseAssembler`, `CodeHolder`, `Label`, `Section`, `ErrorHandler` |
| `jit/beam_jit_main.cpp` | 705 | JIT initialization, allocator setup, C API entry points | `JitAllocator`, `VirtMem`, single-mapping / `MAP_JIT` |
| `jit/beam_jit_metadata.cpp` | 599 | Line table recording, GDB JIT symbols, perf map | Code buffer address queries, label offsets |
| `jit/beam_jit_bs.cpp` | 521 | Bit syntax extraction and matching helpers | `Label`, instruction emission via assembler |
| `jit/beam_jit_args.hpp` | 401 | BEAM argument operand types (`ArgVal`, `ArgXRegister`) | None |
| `jit/beam_asm.h` | 263 | C interface declarations for JIT loader and code header | None |
| `jit/beam_jit_register_cache.hpp` | 211 | Register allocator template caching X regs in HW regs | `Gp` register references |
| `jit/beam_jit_types.hpp` | 154 | Displacement enum (`disp32KB`, `disp1MB`, `disp128MB`), types | None |
| `jit/asm_load.c` | 1290 | BEAM loader driver for JIT emission and patch tables | None (C loader) |
| `jit/load.h` | 110 | Loader state structures for JIT compilation | None |
| `jit/beam_jit_bs.hpp` | 107 | State declarations for bit syntax matching | None |
| `jit/arm/beam_asm.hpp` | 1963 | Core ARM64 assembler class, register map, stub queues | `a64::Assembler`, `Gp`, `Mem`, `Vec`, `Label`, emit wrappers |
| `jit/arm/instr_common.cpp` | 3222 | Core instructions: move, swap, alloc, test_heap, is_* | Loads, stores, `ldp`/`stp` pre/post-index, ALU, branches |
| `jit/arm/instr_bs.cpp` | 3205 | Bit syntax match and construct instructions | Loads/stores, `ubfx`/`bfi`, SIMD `cnt`/`addv` |
| `jit/arm/instr_arith.cpp` | 1771 | 64-bit integer & float arithmetic, bitwise, shifts | ALU (`add`/`sub`/`mul`/`sdiv`), flags, conditional branches |
| `jit/arm/ops.tab` | 1432 | Specific opcode transformations and peephole rewrites | None (makeops rules) |
| `jit/arm/instr_guard_bifs.cpp` | 1364 | Type-test BIFs in guards (`is_atom`, `element`, `map_get`) | Tag tests, comparisons, conditional branches |
| `jit/arm/instr_bif.cpp` | 1065 | BIF, export, and native function calls; NIF transitions | Runtime calls, caller/callee-save flushing, branches |
| `jit/arm/beam_asm_module.cpp` | 1004 | Module emitter driver, veneers, constant pool, stubs | `Label`, label binding, branch veneers, literal pool |
| `jit/arm/instr_map.cpp` | 716 | Map instructions: get/has/update/put flat & hash maps | Binary search comparisons, loads/stores |
| `jit/arm/generators.tab` | 604 | Specific op to C++ emitter dispatch definitions | None (makeops rules) |
| `jit/arm/instr_select.cpp` | 582 | `select_val`, `select_tuple_arity` search & jump tables | Indirect branches `br`, comparison trees |
| `jit/arm/instr_fun.cpp` | 475 | Fun creation (`make_fun3`), lambda trampolines, calls | Environment unpack trampolines, `bl`, `b` |
| `jit/arm/beam_asm_global.cpp` | 367 | Global shared runtime fragments, export trampolines | `Label`, global code stubs, C-ABI frames |
| `jit/arm/instr_msg.cpp` | 356 | Mailbox receive instructions: loop_rec, wait, timeout | Mailbox traversal, scheduler yield calls |
| `jit/arm/process_main.cpp` | 318 | Scheduler entry loop, context switch, reduction check | Register save/restore, C-to-JIT switch |
| `jit/arm/instr_call.cpp` | 316 | Direct/tail calls, returns, apply, save_calls | `b`, `bl`, `ret`, label resolution |
| `jit/arm/instr_records.cpp` | 275 | Record field access and update instructions | Tuple bounds checks, indexing |
| `jit/arm/instr_trace.cpp` | 238 | Breakpoint and trace entry trampolines | Atomic branch patching, code modification |
| `jit/arm/beam_asm_global.hpp.pl`| 237 | Perl generator for global fragment declarations | None (script) |
| `jit/arm/instr_float.cpp` | 232 | Floating-point conversion and arithmetic instructions | `fmov`, `fabs`, `fneg`, `fcmp`, `scvtf` |
| `jit/arm/predicates.tab` | 171 | Instruction selection matching predicates | None (makeops rules) |

## 2. Encoder Scope (AArch64)

### Instructions Emitted (from `a.*` in `jit/arm`)
- **Data processing:** `add`, `adds`, `sub`, `subs`, `adc`, `neg`, `negs`, `ngc` (sbc 0), `mul`, `smulh`, `sdiv`, `udiv`, `madd`, `msub`, `and_`, `ands`, `orr`, `eor`, `tst`, `lsl`, `lsr`, `asr`, `ror`, `extr`, `bfi`, `bfxil`, `ubfx`, `ubfiz`, `sbfx`, `mov`, `movi`, `csel`, `cset`, `csetm`, `cinc`, `csinv`, `rev16`, `rev32`, `rev64`, `cls`.
- **Comparisons:** `cmp`, `cmn`, `ccmp`, `ccmn`.
- **Memory:** `ldr`, `str`, `ldrb`, `strb`, `ldrh`, `strh`, `ldur`, `stur`, `ldurb`, `ldurh`, `ldp`, `stp`, `adr`, `ldaxr`, `stlxr`, `ldaddal`.
- **Branches:** `b`, `bl`, `br`, `blr`, `ret`, `b.cond` (eq, ne, hs/cs, lo/cc, mi, pl, hi, ls, ge, lt, gt, le), `cbz`, `cbnz`, `tbz`, `tbnz`.
- **Float & SIMD:** `fmov`, `fabs`, `fneg`, `fcmp`, `fcmpe`, `scvtf`, `cnt`, `addv`.
- **System / directives:** `udf`, `nop`, `embed_uint64`, `embed_uint32`, `embed_label`, `align`.

### Addressing Modes
- Base: `[Xn]`.
- Scaled unsigned immediate 12-bit: `[Xn, #uimm12]`.
- Unscaled signed immediate 9-bit (`ldur`/`stur`): `[Xn, #simm9]`.
- Signed pair immediate 7-bit (`ldp`/`stp`): `[Xn, #simm7]`.
- Pre-indexed: `[Xn, #simm]!` (stack push `[E, -8]!`, `[SP, -16]!`).
- Post-indexed: `[Xn], #simm` (stack pop `[E], 8`, heap bump `[HTOP], 16`).
- Register offset: `[Xn, Xm]` and shifted `[Xn, Xm, LSL #shift]` (shift 2 or 3).
- PC-relative literal: `[PC, #imm19]`.

### Minimal Rust Encoder & Stub Architecture
- **Size estimate:** 54 instructions x 1–3 forms = ~115 encoding forms (~1,200 lines Rust in `crates/jit/src/arch/arm64/enc.rs`).
- **Labels & forward fixups:** 32-bit `LabelId`; unbound labels maintain linked list of branch site offsets to backpatch on `bind(label)`.
- **Literal pools:** `_pending_constants` priority queue for literal `ldr` (max displacement +/-1MB / 19-bit signed). Flushed before limit or at stub check intervals (`STUB_CHECK_INTERVAL = 32KB`).
- **Branch veneers:** Branch displacements: `tbz`/`tbnz` (+/-32KB), `b.cond`/`cbz`/`cbnz` (+/-1MB), `b`/`bl` (+/-128MB). `_pending_veneers` priority queue tracks max reach. Veneer stub: `b target` (if within 128MB) or `ldr x14, [PC, #8]; br x14; .quad target`.
- **macOS W^X & cache flush:**
  - Allocate via `mmap(NULL, sz, PROT_READ|PROT_WRITE|PROT_EXEC, MAP_ANON|MAP_PRIVATE|MAP_JIT, -1, 0)`.
  - Toggle permissions per thread: `pthread_jit_write_protect_np(0)` (write) before emit/patch, `pthread_jit_write_protect_np(1)` (exec) before running code.
  - Flush icache: `sys_icache_invalidate(addr, sz)` or `dc cvau` + `dsb ish` + `ic ivau` + `isb`.

## 3. Runtime Contract Mapping

### Register Map (`ref/otp-29/.../beam_asm.hpp:83-131`)
| BeamAsm HW Reg | Role in BeamAsm | Arinsal Target & Location | Required Change |
|---|---|---|---|
| `x19` | `scheduler_registers` (`&ErtsSchedulerRegisters.x_reg_array[0]`) | `crates/vm/src/process.rs` / `lib.rs:702` | Replace `Box<[Term]>` with flat `[Term; 1024]` in scheduler |
| `x20` | `E` (Erlang stack pointer, grows down) | `crates/term/src/heap.rs:281` (`ProcessHeap.stop`) | Change `stop: usize` word index to raw `*mut Term` |
| `x21` | `c_p` (`Process*`) | `crates/vm/src/lib.rs:700` (`Process`) | Add `#[repr(C)] ProcessHeader` at offset 0 |
| `w22` | `FCALLS` (reductions left) | `crates/vm/src/lib.rs:711` (`Process.reductions`) | Move into `ProcessHeader.fcalls` (`i32`) |
| `x23` | `HTOP` (young heap bump pointer) | `crates/term/src/heap.rs:280` (`ProcessHeap.htop`) | Change `htop: usize` word index to raw `*mut Term` |
| `x24` | `active_code_ix` | `crates/vm/src/calls.rs` (module generation) | Pass active generation index in `x24` |
| `x25..x28` | `XREG0..XREG3` (callee-saved X regs) | `Process.x[0..4]` | Pinned to hardware registers in native execution |
| `x15..x16` | `XREG4..XREG5` (caller-saved X regs) | `Process.x[4..6]` | Flushed to memory before runtime C-ABI calls |
| `d8..d15` | `FREG0..FREG7` (callee-saved float regs) | `crates/vm/src/lib.rs:704` (`Process.fr`) | Pinned to d8..d15 during floating point ops |

### Runtime Structures & Memory Layout
- **Process Header:** BeamAsm accesses `c_p` fields at fixed C offsets (`ref/otp-29/.../beam_asm.hpp:470-490`, `instr_common.cpp:77-86`):
  `htop` (0x00), `stop` (0x08), `heap` (0x10), `hend` (0x18), `fcalls` (0x20), `freason` (0x28), `fvalue` (0x30), `ftrace` (0x38), `catches` (0x40), `i` (0x48), `arity` (0x50), `current` (0x58), `flags` (0x60).
  Arinsal must prepend `#[repr(C)] pub struct ProcessHeader` to `Process` (`crates/vm/src/lib.rs:700`).
- **Scheduler Registers (`ErtsSchedulerRegisters`):** `x19` points to `x_reg_array: [Term; 1024]`; `f_reg_array: [f64; 1024]` at offset +8192; `aux_regs.d.TMP_MEM[0..5]` (`u64`) for scratch words (`beam_asm.hpp:194-203`).
- **Export Entries:** BeamAsm calls `Export.entry` directly or via dispatch trampoline (`instr_bif.cpp:721`). Arinsal `ExportEntry` (`crates/term/src/heap.rs:5`, `crates/vm/src/calls.rs:20`) must store native code pointer in field `entry`.
- **Fun Entries (`ErlFunEntry`):** `instr_fun.cpp:167-200` calls `FunEntry.entry` after unpacking environment from `ARG4`. Arinsal `FunEntry` (`crates/term/src/fun.rs:8`) must store native entry and arity.
- **Code Header (`BeamCodeHeader`):** Defined in `ref/otp-29/.../beam_code.h:60-138`. Module code starts with `BeamCodeHeader`: function count, `functions: [*const ErtsCodeInfo]` pointer table, literals, lines, MD5. Replaces Arinsal loader table in `crates/loader/src/lib.rs:80`.
- **BeamInstr CP Format:** BEAM Continuation Pointer is a raw 64-bit native return address (`x30` link register) pushed via `str x30, [E, -8]!` (`beam_asm.hpp:430`). Replaces Arinsal bytecode-tagged continuation `((mod << 32) | ip) << 6 | 0x1b`.
- **Catch Tags:** Immediate `make_catch(catch_no)` pushed to Y slot (`instr_common.cpp:2856`). Resolved via global table `beam_catches` mapping `catch_no` -> native handler code pointer (`beam_jit_common.cpp:506-531`).
- **Runtime C Helpers:** BeamAsm calls extern helpers via `emit_enter_runtime`:
  `erts_garbage_collect_nobump` (`instr_common.cpp:155`), `handle_error` (`beam_asm_global.cpp`), `dispatch_return` (`instr_call.cpp:30`), `call_bif` / `call_nif` (`instr_bif.cpp:721`), bit syntax helpers (`beam_jit_bs.cpp`). Implemented in Rust as `extern "C"` functions in `crates/vm`.

## 4. Loader Mapping

### BeamAsm Loader Pipeline vs Arinsal Today
- **BeamAsm pipeline:**
  1. `beam_load.c` parses BEAM chunks (`Code`, `Atom`, `ExpT`, `ImpT`, `LitT`, `LocT`, `StrT`, `FunT`).
  2. Generic BEAM opcodes (`spec/otp-29.1.1/genop.tab`) undergo macro and peephole rewriting via `jit/arm/ops.tab` and `predicates.tab`.
  3. Rewritten into ~180 specific opcodes (fusing `move_deallocate_return`, specializing `i_plus`, `test_heap`, bit syntax).
  4. `generators.tab` (compiled into `beamasm_emit.h` by `beam_makeops`) unpacks operands into typed `ArgVal` structs (`beam_jit_args.hpp`) and dispatches to `BeamModuleAssembler::emit_<op>()`.
  5. Module assembler writes native code, veneers, rodata, and `BeamCodeHeader`.
- **Arinsal loader today (`crates/loader`):**
  1. `crates/beam` parses bytecode into generic `Opcode` and `Operand`.
  2. `crates/loader/src/specialize.rs:405` (`specialize`) maps generic ops directly to `Instr` enum variants for interpreter execution (`crates/loader/src/specialize.rs:10-250`).
- **Required Transformation Layer:**
  - Arinsal must reproduce the transformation layer from `spec/otp-29.1.1/genop.tab` + `ref/otp-29/.../ops.tab` + `predicates.tab`.
  - Implement a dedicated Rust rewrite pass: generic `Opcode` -> `SpecificOp` enum matching BeamAsm specific ops 1:1 with typed operands (registers, literals, labels, immediate ints).
  - Emitted `SpecificOp` values feed `BeamModuleAssembler` methods directly.

## 5. Port Order (19 Tasks)

| # | Task | Input C++ Files & Line Ranges | Output Rust Module Path | Ops / Features Enabled | Type | Verification Gate |
|---|---|---|---|---|---|---|
| 1 | Encoder: Instructions | `jit/arm/*.cpp|hpp` (all `a.*` calls) | `crates/jit/src/arch/arm64/enc.rs` | 54 AArch64 opcodes (ALU, mem, branch, SIMD) | Mechanical | Golden byte comparisons vs `as`/`objdump` |
| 2 | Encoder: Buffers & Veneers | `jit/arm/beam_asm_module.cpp:590-740,830-945`, `jit/arm/beam_asm.hpp:910-975` | `crates/jit/src/arch/arm64/buffer.rs`, `veneer.rs` | Labels, forward fixups, branch veneers (32KB/1MB/128MB), literal pool | Design | Synthetic branch displacement tests |
| 3 | Executable Memory & W^X | `jit/beam_jit_main.cpp:180-225,450-475` | `crates/jit/src/alloc.rs` | `MAP_JIT`, `pthread_jit_write_protect_np`, `sys_icache_invalidate` | Design | Native function alloc/write/exec test |
| 4 | Runtime ABI & ProcessHeader | `jit/arm/beam_asm.hpp:78-250,429-495`, `jit/arm/process_main.cpp:1-318` | `crates/vm/src/process_header.rs`, `crates/jit/src/arch/arm64/abi.rs` | `#[repr(C)] ProcessHeader`, HW register map (`x19..x28`), context switch | Design | Context switch round-trip test |
| 5 | Module Emitter & Control Flow | `jit/arm/instr_call.cpp:1-316`, `jit/arm/instr_common.cpp:1-200,680-760` | `crates/jit/src/emit/call.rs`, `control.rs` | `label`, `i_func_label`, `call`, `call_last`, `return`, `allocate`, `deallocate` | Mechanical | stage-1 `ret_constant`, `id_call` pass |
| 6 | Moves, Swaps & RegCache | `jit/beam_jit_register_cache.hpp:1-211`, `jit/arm/instr_common.cpp:760-1000` | `crates/jit/src/emit/move_reg.rs`, `reg_cache.rs` | `move`, `swap`, `init_yregs`, `trim` | Mechanical | stage-1 register shuffle tests pass |
| 7 | GC & Heap Safepoints | `jit/arm/instr_common.cpp:90-160`, `jit/arm/beam_asm_global.cpp:90-140` | `crates/jit/src/emit/gc.rs` | `test_heap`, `allocate_heap`, `allocate_heap_zero` | Design | stage-1 tests with `ARINSAL_GC_STRESS=1` |
| 8 | BIF Calls & C-ABI Interface | `jit/arm/instr_bif.cpp:1-1065` | `crates/jit/src/emit/bif.rs` | `call_bif0..3`, `i_call_ext`, `i_apply`, `i_apply_last` | Design | stage-1 BIF calls (`hd`, `tl`, `length`) pass |
| 9 | Integer & Float Arithmetic | `jit/arm/instr_arith.cpp:1-1771`, `jit/arm/instr_float.cpp:1-232` | `crates/jit/src/emit/arith.rs`, `float.rs` | `i_plus`, `i_minus`, `i_times`, `i_int_div`, `i_rem`, bitwise, `fadd`..`fdiv` | Mechanical | stage-1 arith kernels pass; ns/op bench |
| 10 | Guards & Comparisons | `jit/arm/instr_guard_bifs.cpp:1-1364`, `jit/arm/instr_common.cpp:200-600` | `crates/jit/src/emit/guard.rs`, `compare.rs` | `is_atom`, `is_integer`, `is_list`, `is_tuple`, `is_eq_exact`, `is_lt`..`is_ge` | Mechanical | stage-1 guard condition tests pass |
| 11 | Data Construction | `jit/arm/instr_common.cpp:760-900,1000-1200,1700-1850` | `crates/jit/src/emit/construct.rs` | `put_list`, `put_tuple2`, `get_list`, `get_tuple_element` | Mechanical | stage-1 list/tuple kernels pass |
| 12 | Select & Jump Tables | `jit/arm/instr_select.cpp:1-582` | `crates/jit/src/emit/select.rs` | `select_val`, `select_tuple_arity`, linear & binary search tables | Mechanical | stage-1 clause dispatch tests pass |
| 13 | Maps & Records | `jit/arm/instr_map.cpp:1-716`, `jit/arm/instr_records.cpp:1-275` | `crates/jit/src/emit/map.rs`, `records.rs` | `has_map_fields`, `get_map_elements`, `update_map_*`, `put_map_*` | Mechanical | stage-1 map tests and benchmarks pass |
| 14 | Bit Syntax: Match | `jit/arm/instr_bs.cpp:1-1600`, `jit/beam_jit_bs.cpp:1-521` | `crates/jit/src/emit/bs_match.rs` | `i_bs_get_integer_small`, `i_bs_get_binary2`, `i_bs_match_string`, `i_bs_get_utf8` | Design | stage-1 binary parse tests pass |
| 15 | Bit Syntax: Construct | `jit/arm/instr_bs.cpp:1601-3205` | `crates/jit/src/emit/bs_construct.rs` | `i_bs_init2`, `i_bs_put_integer`, `i_bs_put_binary`, `i_bs_put_utf8` | Mechanical | stage-1 binary construction tests pass |
| 16 | Funs, Lambdas & Closures | `jit/arm/instr_fun.cpp:1-475` | `crates/jit/src/emit/fun.rs` | `make_fun3`, `i_lambda_trampoline`, `i_call_fun`, `i_call_fun_last` | Design | stage-1 higher-order functions pass |
| 17 | Exceptions & Catches | `jit/arm/instr_common.cpp:2850-3050`, `jit/arm/beam_asm_global.cpp:1-80` | `crates/jit/src/emit/catch.rs` | `catch`, `catch_end`, `try`, `try_end`, `raise`, `build_stacktrace` | Design | stage-1 try/catch/throw difftests pass |
| 18 | Message Receive & Yield | `jit/arm/instr_msg.cpp:1-356`, `jit/arm/instr_common.cpp:3090-3130` | `crates/jit/src/emit/msg.rs` | `i_loop_rec`, `remove_message`, `i_wait`, `i_wait_timeout`, `i_test_yield` | Design | stage-1 message ping-pong tests pass |
| 19 | Tracing, Breakpoints & Loader | `jit/arm/instr_trace.cpp:1-238`, `jit/asm_load.c:1-1290`, `jit/beam_jit_metadata.cpp:1-599` | `crates/jit/src/emit/trace.rs`, `crates/loader/src/beamasm_emit.rs` | `i_breakpoint_trampoline`, code patching, line metadata, loader glue | Design | stage-1 full suite + tracing tests pass |

## 6. Coexistence Bridge (Unported Ops)

### Policy: Function-Level Fallback
- BeamAsm has no interpreter fallback; OTP requires all loaded code to be JIT-compiled.
- During incremental porting, Arinsal adopts **function-level granularity**:
  - If all ops in a function are ported -> compile to native ARM64 code.
  - If any op in a function is unported -> retain as interpreted bytecode (`Instr` slice in `crates/loader`).

### Dual-Tier Call & Return Bridges
- **Native JIT calling Interpreted function:**
  - JIT emits standard `bl target`.
  - Interpreted function entry contains an **Interpreter Entry Stub**:
    1. Flushes native registers (`HTOP`, `E`, `FCALLS`, `XREG0..XREG5`) into `c_p` (`ProcessHeader`) and `scheduler_registers`.
    2. Saves native CP (`x30`) to Erlang stack via `str x30, [E, -8]!`.
    3. Calls `extern "C" fn arinsal_enter_interpreter(c_p: *mut ProcessHeader, func_ip: usize)`.
    4. Interpreter runs `run_slice*` until return.
    5. On return, stub reloads `HTOP`, `E`, `FCALLS`, `XREG0`, pops native CP into `x30` via `ldr x30, [E], 8`, and returns via `ret x30`.
- **Interpreted function calling Native JIT:**
  - When interpreter encounters `CallLocal` or `CallExternal` to a JIT-compiled function:
    1. Pushes special return address `arinsal_interpreter_return_stub` onto Erlang stack.
    2. Synchronizes `Process` heap pointers to `ProcessHeader`.
    3. Calls JIT function entry via `process_main` context-switch trampoline.
    4. Native code executes and returns to `arinsal_interpreter_return_stub` via `ret x30`.
    5. Return stub re-enters the interpreter loop with returned `X0`.

### Stack & Frame Compatibility Invariant
- **Unified Stack & Heap:** Native JIT and interpreter share the identical young heap and stack (`Process.heap`).
- `HTOP` and `E` have identical meaning across both tiers: heap grows upward, stack grows downward.
- **Continuation Pointer (CP) representation:**
  - Native CP is a raw 64-bit code address.
  - Interpreter CP inside mixed call stacks is represented by the address of `arinsal_interpreter_return_stub`.
  - Stack unwinding and stacktrace construction (`crates/vm/src/stacktrace.rs`) inspects `BeamCodeHeader.functions` table: addresses within native ranges map to MFA via native code info; return stub addresses map to interpreter frames.

## 7. Supervisor review (2026-09-26)

Accepted with these changes:
1. **Crates.** Encoder, code buffer, veneers, literal pool and executable memory go into a new crate `crates/a64` (package `arinsal-a64`, no VM dependency). The module emitter goes into a new crate `crates/beamasm` (package `arinsal-beamasm`). The Cranelift `crates/jit` stays as is and is not removed (owner, 2026-09-26: we may return to it); the port lives beside it.
2. **Missing task 4b — specific-op transformation.** Port `jit/arm/ops.tab`, `predicates.tab` and `generators.tab` (the `beam_makeops` rewrite rules) into a Rust pass generic op → `SpecificOp` with typed operands. Prefer a build-time generator that reads the `.tab` files over hand translation, so the rules stay 1:1 with OTP. It runs before task 5.
3. **Coexistence bridge (§6) must not nest the interpreter inside a native C frame** (the interpreter could not yield, and mixed C/Erlang frames break GC and exceptions). Instead: calling an unported function exits native code the way a yield does (flush to `c_p`, set the target PC, return to the scheduler loop), and the scheduler runs it in the interpreter; an interpreted return to a native CP re-enters native code through `process_main`. Mixed stacks then contain only Erlang-stack frames.
4. **Task 4 also covers stack scanning:** CPs on the Erlang stack become raw native addresses; the GC, stack traces (`crates/vm/src/stacktrace.rs`) and exception unwinding must recognize them exactly as erts does (`is_CP`, `erts_inspect_frame`).
5. **Parallelism.** Tasks 1 and 3 are independent and start first; 2 after 1; 4 and 4b in parallel after 3; 5 onward in order.
