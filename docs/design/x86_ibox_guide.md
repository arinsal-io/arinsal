# Porting one x86 instruction family (I-boxes I2-I23)

Reference: OTP 29.1.1, `ref/otp-29/erts/emulator/beam/jit/x86/`. Template: `crates/beamasm/src/x86/instr_common.rs`
(I1: `emit_i_move`, `emit_i_trim`, `emit_self`, `emit_jump`) and its tests.

## Rules

* Port the erts function, not the arm Rust code. Read `jit/x86/instr_<family>.cpp`; the arm
  Rust emitters are not a reference (they carry Arinsal-only hooks, see
  `jit_runtime_symbols.md`).
* One Rust file per erts file: `jit/x86/instr_<family>.cpp` -> `crates/beamasm/src/x86/instr_<family>.rs`
  (add `pub mod instr_<family>;` to `x86/mod.rs`). One `pub fn emit_<name>` per erts
  `BeamModuleAssembler::emit_<name>`, same name, same order of emitted instructions, same
  branches on `hasCpuFeature`, types and argument kinds. Global fragments of that file
  (`BeamGlobalAssembler::emit_*_shared`) go in the same Rust file as methods of
  `BeamGlobalAssembler` and are added to `emit_ptr` in `x86/beam_asm_global.rs`.
* Each function carries `// Port of erts/emulator/beam/jit/x86/instr_<family>.cpp:<lines> (emit_<name>), OTP-29.1.1.`
* A function is ported whole or not at all. If it needs an encoder form `crates/x64` lacks,
  leave it out and list the form (asmjit call + operand shape) in your report. Do not write
  bytes, do not edit `crates/x64`, do not add a fallback form.
* No `unsafe`, no globals, no hook structs, no `ModuleEnv` methods. Runtime functions are
  called by symbol (below).
* `DEBUG`/`JIT_HARD_DEBUG` code is not emitted (release build), as in the erts release dump.

## Helper API (what erts calls -> what to call)

`m: &mut BeamModuleAssembler` (`x86/beam_asm_module.rs`), `m.asm: BeamAssembler` (`x86/beam_asm.rs`).
Register constants: `crate::x86::beam_asm::register::{ARG1..ARG6, ARG1D.., TMP1, TMP2, RET, RETD, RETB, C_P, E, HTOP, FCALLS, REGISTERS, ACTIVE_CODE_IX}`.

| erts | Arinsal |
|---|---|
| `a.mov(x, y)` and every other plain instruction | `m.asm.emit(\|e\| e.mov_rr(x, y))` (encoder method names: `x86_encoder_api.md`) |
| `a.jmp(label)` / `a.jne(label)` | `m.asm.jmp(label)` / `m.asm.jcc(CondCode::NE, label)` (asmjit short/near choice) |
| `a.short_().jne(label)` | `m.asm.short_jcc(CondCode::NE, label)` |
| `a.new_label()`, `a.bind(l)` | `m.asm.new_label()`, `m.asm.bind(l)` |
| `resolve_beam_label(Fail)` | `m.resolve_beam_label(fail)` |
| `getXRef(i)`, `getYRef(i)`, `getArgRef(arg)`, `getFRef(i)` | `get_x_ref(i, 8)`, `get_y_ref(i, 8)`, `get_arg_ref(arg, 8)`, `get_f_ref(i, 8)` |
| `x86::qword_ptr(c_p, offsetof(Process, f))` | `process_ref(process::F, 8)` (add the field to `beam_asm::process` if missing) |
| `emit_boxed_val(Src, bytes)`, `getCARRef`, `getCDRRef` | same names in `beam_asm` |
| `TMP_MEM1q` | `tmp_mem_q(0)` |
| `mov_imm`, `emit_test*`, `emit_is_boxed/cons(Fail, Src, dist)`, `emit_ptr_val` | same names (`Distance::Short/Long`) |
| `mov_arg(Gp, Arg)` / `mov_arg(Mem, Arg)` / `mov_arg(Arg, Gp)` / `mov_arg(Arg, Mem)` / `mov_arg(Arg, Word)` / `mov_arg(Arg, Arg)` | `mov_arg_to_reg` / `mov_arg_to_mem` / `mov_arg_from_reg` / `mov_arg_from_mem` / `mov_arg_word` / `mov_arg` (spill `ARG1` where erts uses the 2-argument form) |
| `cmp_arg(Mem/Gp, val)`, `cmp`, `sub` | `cmp_arg_mem`, `cmp_arg_reg`, `cmp`, `sub` |
| `load_cached`, `store_cache`, `find_cache`, `preserve_cache(f, clobber...)`, `trim_preserve_cache`, `alloc_temp_reg` | same names; `preserve_cache(&[regs], &[mems], \|m\| ...)` |
| `fragment_call(ga->get_x())`, `aligned_call(...)`, `erlang_call(...)` | `m.asm.fragment_call(label)`, `aligned_call_label` / `aligned_call_with(\|e\| e.call_m(..))`, `erlang_call` / `erlang_call_m`; module code resolves a global fragment through `m.resolve_fragment(addr)` |
| `emit_enter_runtime<Spec>()` / `emit_leave_runtime<Spec>()` | `m.asm.emit_enter_runtime(Update::...)` / `m.asm.emit_leave_runtime(Update::...)` |
| `a.align(AlignMode::kCode, n)`, `align_erlang_cp()` | `m.asm.align_code(n)`, `m.asm.align_erlang_cp()` |
| `vmovups(dst, src)` (AVX or SSE by CPU) | `m.asm.vmovups_mx` / `m.asm.vmovups_xm` |
| `flush_last_error()`, `last_error_offset` | `m.flush_last_error()`, `m.last_error_offset` |
| `ArgVal::memory_relation(a, b)` | `crate::common::args::memory_relation(a, b)` |
| a global fragment `BeamGlobalAssembler::emit_x()` | `impl BeamGlobalAssembler { pub(crate) fn emit_x(&mut self) }` in the erts file's Rust file, registered in `emit_ptr`; `self.label(GlobalLabels::Y)` for `labels[y]` |
| `hasCpuFeature(CpuFeatures::X86::kAVX)` | `BeamAssembler::has_cpu_feature(CpuFeature::Avx)` |

Not available yet (functions needing them wait): `runtime_call` / `safe_fragment_call` /
`abs_jmp` and the module dispatch-table thunks (asmjit address-table call/jmp `FF 15`/`FF 25`),
`a.lea(r, x86::qword_ptr(label))` and `embed_vararg_rodata` (label memory operands), codegen
into executable memory. These come with the E4-E8 `CodeBuffer` rework. Everything else erts'
x86 emitters call exists in `crates/x64` (ALU, mov, branch/cond, stack, mul/div, shifts,
lock/rep/stosq/xchg, ud2/hlt/nop, align, BMI/ABM, SSE2, AVX); check `crates/x64/src/enc` for
the exact method name.

## Runtime functions

erts calls C functions by address (`runtime_call<Sig, Func>`). Declare each one with its erts
name and C signature as `pub safe fn` (or `pub safe static`) in the `unsafe extern "C"` block of
`x86/rt.rs` (the only place `unsafe extern` is allowed), grouped by the erts header it comes
from, with the prototype in the doc comment; re-export it from your `instr_*.rs`. Take the
address with `f as usize`. Never add a hook type or a `ModuleEnv` method. The VM defines the
symbol (`#[unsafe(no_mangle)] pub extern "C" fn <erts name>`) in the port of the erts file that
defines it; list every new symbol under "Requests to supervisor".

A byte test that emits a call to a runtime symbol makes the test binary reference it: define
a test fixture symbol in your test module only when the test needs to link it.

## Test recipe (byte comparison with erts)

Use `crate::x86::jdump` (test-only):

* `erts_dump("lists")` returns `lists.asm` of `erl +JDdump true` (shared dump directory
  `$TMPDIR/arinsal-x86-jdump-otp29`, created once).
* `op_blocks(&dump, "i_move_sd")` returns the instruction lines of every `# i_move_sd` block
  (comments dropped). The header is the specific op name (`ops.tab` name plus operand types).
* `gnu_as(&lines)` assembles erts' text to bytes (`long mov` is spelled `movabs`).
* `beam_register("qword ptr [rbx+8]")` maps an operand back to `ArgVal::X(1)` (`rsp` gives Y).
* `erts_to_arinsal(line)` rewrites erts' `Process` offsets (`[r13+N]`, table
  `ERTS_PROCESS_OFFSETS`; add a field when you meet a new one) and scheduler register
  auxiliary slots (`[rbx-N]`) to Arinsal's, `.db` to `.byte`, and local `short jcc` to `jcc`.
* `matches_with_global_jumps(&lines, &ours)` compares a global fragment while ignoring the
  displacement of `jmp`/`jcc`/`call global::x` (other fragments sit elsewhere in each layout).
  Global fragments are tested through `BeamGlobalAssembler::new()` + `ranges()` in
  `beam_asm_global.rs::tests::fragments_match_erts_dump`, which covers every fragment in
  `emit_ptr` automatically once its static addresses (MFAs) are added to that test's
  `address` map.

Recipe, as in `instr_common.rs::tests::moves_and_trims_match_erts_dump`:

1. Pick 3-4 boot modules with many blocks of your op (`grep -c '^# <op>' $TMPDIR/arinsal-x86-jdump-otp29/*.asm`).
2. Read the operands back from each block's text; skip blocks whose shape depends on state you
   do not reproduce (a warm register cache: only compare blocks whose temporary is `r10`, the
   first temporary of a fresh cache; type information you do not pass).
3. Rewrite erts-only numbers to Arinsal's: `Process` offsets (`[r13+N]` -> `process::*`),
   static addresses (MFAs, exports), labels (`jmp Lnn` -> a local label placed far enough
   to force asmjit's choice).
4. Emit with a fresh `BeamModuleAssembler::new(n)` and `assert_eq!` against `gnu_as` of the
   rewritten text; assert a minimum count of compared blocks so a skipped comparison fails.
5. Add a sequence test for register-cache effects (see `move_reuses_cached_register`).

For single encoder forms the asmjit oracle (`crates/x64/tests/enc/asmjit_oracle.rs`,
`x86_encoder_api.md` section 5) is the authority; the dump comparison is the authority for
emitter sequences.

## Validation

`cargo fmt --all -- --check`, `cargo clippy -p arinsal-beamasm --all-targets -- -D warnings -A clippy::multiple_unsafe_ops_per_block`,
`cargo nextest run -p arinsal-beamasm`. Report: erts vs Arinsal per ported function, the list
of functions left out with the missing form, new runtime symbols.

## Box map (x86 erts file -> box)

| Box | erts file(s) |
|---|---|
| I1 rest | `instr_common.cpp`: `node` (needs the `erts_this_node` symbol) |
| I2-I4 | `instr_arith.cpp` (+ fragments `plus/minus/mul*/int_div_rem/i_b*_shared`) |
| I5-I6 | `instr_float.cpp` (+ `fconv_shared`, `check_float_error`) |
| I7 | `instr_common.cpp` allocate/deallocate/test_heap/gc_test, `beam_asm_global.cpp` `garbage_collect` |
| I8 | `instr_common.cpp` get_list/hd/tl, tuples, put_cons/put_tuple2, update_record |
| I9-I10 | `instr_common.cpp` is_* tests and is_eq*/is_lt/is_ge, `instr_guard_bifs.cpp` |
| I11 | `instr_bif.cpp` |
| I12 | `instr_call.cpp` |
| I13 | `instr_fun.cpp` |
| I14-I15 | `instr_map.cpp` |
| I16 | `instr_records.cpp` |
| I17 | `instr_select.cpp` |
| I18-I21 | `instr_bs.cpp` |
| I22 | `instr_msg.cpp` |
| I23 | `instr_trace.cpp` |

## CPU feature branches: exactly erts' set
erts 29.1.1 jit/x86 branches on CPU features in 38 places, on six features only: AVX (20), MOVBE (9), BMI2 (7), LZCNT (1), AVX512_VL/AVX512_F (one function: beam_asm.hpp emit_copy_words), SSE as baseline. Port every one of these branches with the emitter that contains it, same condition, same order, both arms (never only the arm this host takes). Add no feature branch erts does not have. `BeamAssembler::has_cpu_feature` is the only query (detected once, as erts' cpuinfo at JIT init).
