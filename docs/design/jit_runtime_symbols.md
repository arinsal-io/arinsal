# JIT runtime calls: C symbols, not hook structs

Reference: OTP 29.1.1, `erts/emulator/beam/jit/`.

## How erts does it

Native code calls into the runtime by the address of an ordinary C function. The JIT's
`runtime_call<Signature, Function>()` (`jit/x86/beam_asm.hpp:482-530`,
`jit/arm/beam_asm.hpp` same name) embeds `&Function` as an immediate (`a.call(imm(Func))`,
an address-table call on x86, `mov_imm` + `blr` on arm). The functions come from two places:

* the generic runtime headers the `instr_*.cpp` files include inside `extern "C" { ... }`
  (`erl_map.h`, `erl_bits.h`, `beam_common.h`, `erl_gc.h`, `erl_proc_sig_queue.h`, `bif.h`,
  `big.h`, `erl_nfunc_sched.h`, `beam_bp.h`, ...);
* `jit/beam_jit_common.hpp`, which declares the JIT-only runtime helpers
  (`beam_jit_call_bif`, `beam_jit_handle_unloaded_fun`, `beam_jit_bs_*`, `beam_jit_wait_*`,
  `beam_jit_remove_message`, `beam_jit_timeout*`, `beam_jit_return_to_trace`, ...), defined in
  `jit/beam_jit_common.cpp`.

Both architectures call the same functions with the same C signatures. There is no table, no
struct of pointers, no per-module "environment" handing addresses to the emitter, and no
runtime-registered hook: the linker resolves the symbol, the emitter takes its address. Global
fragments reach each other through `BeamGlobalAssembler::labels` / `ga->get_xxx()`.

## Target structure in Arinsal

* Every runtime function native code calls is an `extern "C"` function with its erts name and
  erts C signature (`Process *` = `*mut ProcessHeader`, `Eterm *reg` = `*mut u64` pointing at
  `x_reg_array`, `Eterm` = `u64`, ...), defined in `crates/vm` (or the crate that owns the
  mechanism) with `#[unsafe(no_mangle)]`, in the module porting the erts file that defines it
  (`erts_maps_put` in the port of `erl_map.c`, `beam_jit_call_bif` in the port of
  `jit/beam_jit_common.cpp`, ...).
* `crates/beamasm` declares them in `unsafe extern "C" { safe fn ...; }` blocks, one block per
  erts prototype group: the `beam_jit_*` set in `common/beam_jit_common.rs` (port of
  `beam_jit_common.hpp`), the generic runtime prototypes next to the emitter file that includes
  their header in erts (e.g. `handle_error`, `call_error_handler`,
  `erts_garbage_collect_nobump` for `x86/beam_asm_global.rs`, as `beam_asm_global.cpp` includes
  `bif.h`/`beam_common.h`). An `unsafe extern` block is unsafe code, so the blocks live in the
  arch's raw module (`x86/rt.rs`, crate `deny(unsafe_code)` elsewhere) and the emitter file
  re-exports them; the functions are declared `safe fn`, so emitters take the address with
  `f as usize` without `unsafe`.
* `runtime_call` takes that address; the address-table call form comes from `crates/x64`.
* Global fragments are emitted once by `BeamGlobalAssembler` and referenced by label (global
  code) or `ga.get(label)` (module code). No `*Fragments` structs with their own
  `CodeMemory`, no fragment addresses threaded through runtime structs.
* What erts passes in registers or process fields stays there (`c_p->fcalls`, `c_p->i`,
  `TMP_MEM*q`, `ARGn`); no extra staging areas.

Open point for review: a `crates/beamasm` unit test that assembles and *runs* a fragment calling
runtime symbols needs the symbols at link time. Byte-level fragment tests (the current x86
tests) only take addresses and link fine when nothing references them; execution tests of such
fragments belong in `crates/vm` (where the definitions are), not in a beamasm test double.

## Inventory of today's arm hooks

Columns: Arinsal type/field (crates/beamasm/src/arm, filled in crates/vm/src/beamasm_integration.rs
or crates/beamjit `ModuleEnv`), the erts function it stands for (file:function), and whether
the Arinsal hook carries an Arinsal-only protocol.

### Map (`map::MapRuntime`, `MapGetHelper`, `MapGetElementsHelper`, `MapUpdateHelper`, `MapFragments`)

| Arinsal | erts | Notes |
|---|---|---|
| `MapRuntime.get` (`arinsal_beamasm_map_get`) | `beam_common.c:get_map_element` / `get_map_element_hash` (called from `instr_map.cpp:emit_i_get_map_element_shared`, `instr_guard_bifs.cpp` map_get) | erts inlines the flatmap/hashmap walk in the fragments (`emit_flatmap_get_element`, `emit_hashmap_get_element`, `emit_internal_hash_helper`) and calls C only for non-immediate keys. |
| `MapRuntime.get_elements` | `beam_jit_common.cpp:beam_jit_get_map_elements` | erts passes `(map, reg, I)`-style operands from an embedded vararg table (`embed_vararg_rodata`); Arinsal's module-owned `MapLookupTable` + `lookup_module` identity is Arinsal-only. |
| `MapRuntime.new_map` | `erl_map.c:erts_gc_new_map` | erts: `(c_p, reg, live, size, new_p)`, keys/values in an embedded vararg table. Arinsal stages arguments at X6 ("argument terms are staged at X6"): **Arinsal-only**; erts uses `embed_vararg_rodata`. |
| `MapRuntime.update_assoc` | `erl_map.c:erts_gc_update_map_assoc` | same staging deviation. |
| `MapRuntime.update_exact` | `erl_map.c:erts_gc_update_map_exact` | same staging deviation; zero result = badkey as erts (THE_NON_VALUE). |
| `MapRuntime.put_single` | `erl_map.c:erts_maps_put` (from `update_map_single_assoc_shared`) | |
| `update_single_exact_shared` etc. (`MapRuntime.*_shared`, `MapFragments`) | global fragments `update_map_single_exact_body_shared`, `update_map_single_assoc_shared`, `update_map_assoc_shared`, `update_map_exact_{guard,body}_shared`, `i_get_map_element_shared`, `i_get_map_element_hash_shared` | Separate executable `MapFragments` with their own `CodeMemory` is **Arinsal-only**; erts emits them in the global table. |
| `map::literal_key_hash`, `MapLookupDestination/Entry/Table` | `generators.tab` (gen.get_map_element, `hashmap_make_hash`), the `embed_vararg_rodata` operand table `beam_jit_get_map_elements` reads | `literal_key_hash` is loader logic (generators.tab) and arch-neutral. The module-owned `MapLookupTable` (plus `lookup_module` identity) is the Arinsal form of erts' rodata vararg table and does not survive. |
| `ModuleEnv::map_lookup_helper` (`MapLookupHelper`) | `get_map_element` | duplicate of `MapRuntime.get`. |

### Receive (`receive::ReceiveHooks`, `ReceiveFragments`, `InlinePeek`)

| Arinsal | erts | Notes |
|---|---|---|
| `recv_marker_reserve` | `erl_proc_sig_queue.h:erts_msgq_recv_marker_insert` (instr_msg.cpp `emit_recv_marker_reserve`) | `RECV_MARKER_FETCH` (exit at the instruction so the scheduler fetches the outer queue, then rerun): **Arinsal-only protocol**. erts' insert never needs that: signal fetching happens inside `erts_proc_sig_receive_helper`, called from `i_loop_rec_shared`. |
| `recv_marker_bind` | `erts_msgq_recv_marker_bind` | |
| `recv_marker_clear` | `erts_msgq_recv_marker_clear` | |
| `recv_marker_use` | `erts_msgq_recv_marker_set_save` | |
| `loop_rec_shared` / `LoopRecHook` / `ReceiveFragments::new(loop_rec, ...)` | global fragment `i_loop_rec_shared` (instr_msg.cpp) calling `erts_msgq_peek_msg` inline logic + `erts_proc_sig_receive_helper` | `LOOP_REC_FETCH` (schedule out at `loop_rec` so the scheduler fetches signals): **Arinsal-only protocol**; erts calls `erts_proc_sig_receive_helper` from the fragment on the runtime stack and handles `-1` (context switch) itself. `InlinePeek` (offsets of `sig_qs.save`, message term, `F_DELAY_GC`) is the erts inline peek with offsets passed at runtime instead of `offsetof`: Arinsal-only indirection. |
| `remove_message` | `beam_jit_common.cpp:beam_jit_remove_message` | |
| `set_save_next` | `erts_msgq_set_save_next` | |
| `wait_unlocked_shared` / `wait_locked_shared` (`WaitHook`) | `beam_jit_wait_unlocked` / `beam_jit_wait_locked` called from the module (`emit_wait_unlocked`, `emit_wait_locked`) then `context_switch_simplified` | erts has no wait fragments; Arinsal's are Arinsal-only. |
| `take_receive_lock` | `beam_jit_take_receive_lock` | |
| `wait_timeout` | `beam_jit_wait_timeout` | |
| `timeout_locked`, `timeout` | `beam_jit_timeout_locked`, `beam_jit_timeout` | vm passes the same function for both: deviation. |

### Exceptions (`catch::ExceptionResolver`, `AddStacktraceHook`, `BuildStacktraceHook`, `RaiseFragments`, `NON_VALUE_MARKER`, `RAW_RAISE`, `RERAISE`)

| Arinsal | erts | Notes |
|---|---|---|
| `ExceptionResolver` (`arinsal_beamasm_exception_resolver`, `DispatchRuntimeHelpers.exception_resolver`) | `beam_common.c:handle_error` via global `raise_exception_shared` | erts' `handle_error(c_p, pc, reg, bif_mfa)` returns the handler address or NULL (→ `do_schedule`). Same shape; Arinsal passes an extra pointer. |
| `AddStacktraceHook` | `beam_common.c:add_stacktrace` (instr_common.cpp `emit_catch_end` → `catch_end_shared`) | |
| `BuildStacktraceHook` | `beam_common.c:build_stacktrace` | |
| `ModuleEnv::raise_class_helper`, `raw_raise_helper` | `instr_common.cpp:emit_i_raise` / `emit_raw_raise` → `raw_raise` (beam_common.c) and `erts_sanitize_freason` | |
| `RaiseFragments::new(resolver, class_helper)` | global `raise_exception`, `raise_exception_shared`, `raise_shared` | separate `CodeMemory`: Arinsal-only. |
| `NON_VALUE_MARKER` (catch tag in X0 for THE_NON_VALUE), `RAW_RAISE`/`RERAISE` freason flags, `reserve_catch_indices` (global `AtomicU32`) | erts: X0 holds THE_NON_VALUE; `freason` flags are the erts `EXF_*`; catch indices come from `beam_catches.c` (`beam_catches_cons` in the module's catch table) | **Arinsal-only** marker and global counter. |

### Calls, BIFs, apply, funs (`dispatch::DispatchRuntimeHelpers`, `bif::*`, `misc::ApplyRuntime`, `fun::FunResolver`)

| Arinsal | erts | Notes |
|---|---|---|
| `DispatchRuntimeHelpers.export` (`arinsal_beamasm_export_trampoline`) | global `export_trampoline` (beam_asm_global.cpp): `generic_bp_global` / `call_bif_shared` / `call_error_handler` by `Export.trampoline.common.op` | erts has no C helper: the fragment dispatches on the op. Arinsal-only C trampoline. |
| `light_bif` (`arinsal_beamasm_call_light_bif_shared`), `ModuleEnv::light_bif_fragment/helper_fragment/light_bif_func` | global `call_light_bif_shared` (instr_bif.cpp), which calls the BIF by `dynamic_runtime_call` and `erts_gc_after_bif_call_lhf` | Arinsal routes through a C helper; erts calls the BIF function pointer directly. |
| `bif_table` | `bif_table[]` (`beam_bif_load.c`/generated `erl_bif_table.c`) via `ubif2mfa`/`Export.trampoline.bif.address` | erts reads `Export.trampoline.bif.address`; no table address in the emitter. |
| `light_bif_gc`, `LightGcOffsets` | `erl_gc.c:erts_gc_after_bif_call_lhf`; `ERTS_IS_GC_DESIRED_INTERNAL` with `offsetof(Process, ...)` | offsets passed at runtime instead of `offsetof`: Arinsal-only. |
| `save_calls_export`, `save_calls_fun` | global `dispatch_save_calls_export` / `dispatch_save_calls_fun` → `save_calls` (beam_common.c) | |
| `unloaded_fun`, `ApplyRuntime.fun_resolver`, `FunResolver` | `beam_jit_common.cpp:beam_jit_handle_unloaded_fun` (global `unloaded_fun`), `handle_call_fun_error` → `call_fun` (beam_common.c) | erts resolves a fun from `ErlFunEntry.dispatch` inline; the resolver call is only for unloaded funs and errors. |
| `ApplyRuntime.resolver` (`ApplyHook`, `ApplyResolution`) | `beam_common.c:fixed_apply` / `apply` (instr_call.cpp `emit_variable_apply`, `emit_fixed_apply`) | erts returns `const Export *` (or NULL); `ApplyResolution {export, target}` returned in two registers is Arinsal-only shape. |
| `apply3_resolver` (`Apply3Hook`), `call_error_handler` | `beam_common.c:apply`, `call_error_handler` | |
| `ApplyResolver` (bif.rs) | `fixed_apply` | duplicate of the above. |
| `BifTarget` | `Export.trampoline.bif.address` / `beam_jit_call_bif` | |
| `ModuleEnv::bif_function`, `plain_bif_identity`, `plain_bif_mfa`, `bif_mfa_helper`, `bif_mfa_entry` | `ubif2mfa`, `bif_table[i].f`, `Export->info.mfa` | erts reads them from the export / bif table at load time (`ArgExport`, `BIF_TRAP_EXPORT`). |
| `ModuleEnv::send_export_entry` | `BIF_TRAP_EXPORT(BIF_send_2)` | |
| `BREAKPOINT_DISPATCH_IDENTITY`, `RETURN_TO_DISPATCH_IDENTITY`, `DIRTY_NIF_DISPATCH_IDENTITY`, `line_breakpoint_identity` (magic `target_pc` values) | `erts_generic_breakpoint`, `beam_jit_return_to_trace`, `erts_call_dirty_nif` via `call_nif_shared`, `erts_line_breakpoint_hit__prepare_call` | **Arinsal-only protocol**: magic identities sent through the light-BIF path to the executor. |
| `LineBreakpointHelpers{garbage_collect, prepare_call, cleanup}` | `erts_garbage_collect_nobump` (via global `garbage_collect`), `erts_line_breakpoint_hit__prepare_call`, `erts_line_breakpoint_hit__cleanup` | |
| `CompareHelpers{eq, cmp_atoms, cmp_compound}`, `ModuleEnv::compare_shared` | `utils.c:eq`, `erts_cmp_atoms`, `erts_cmp_compound` | direct symbols in erts. |
| `ModuleEnv::export_trampoline`, `breakpoint_fragment`, `line_breakpoint_fragment`, `yield_fragments`, `raise_fragments`, `map_error_fragments` | `ga->get_export_trampoline()`, `get_i_breakpoint_trampoline_shared()`, `get_i_line_breakpoint_trampoline_shared()`, `get_i_test_yield_shared()`/`dispatch_return`/`context_switch*`, `get_raise_exception*()`, `get_handle_map_*()` | fragment addresses come from the global assembler in erts. |
| `ExportEntry`, `ERTS_ADDRESSV_SIZE`, `EXPORT_*_OFFSET`, static MFAs (`ERLANG_*_MFA`, `guard_bif_mfa`, `arithmetic_bif_mfa`) | `export.h:Export`; function-local `static ErtsCodeMFA` in each arch's `instr_arith.cpp` / `instr_guard_bifs.cpp` / `instr_bif.cpp` | `ExportEntry` is already shared (`arinsal_term`). The MFAs are per-arch file statics in erts, so each arch keeps its own (x86: `beam_asm_global.rs`). `guard_mfas` builds them at runtime through a global `OnceLock` (atom lookup by name): Arinsal-only; the atoms are `const` (`arinsal_term::atoms`), so on arm they become plain statics in the migration. |
| `static_bif_mfa` | `beam_common.c` reads `bif_mfa` directly | decoding helper with `unsafe`; stays in arm until the raw module is chosen. |
| `RETURN_SITE_TAG`, `FUNC_INFO_BYTES`, `EXC_FUNCTION_CLAUSE` | `ErtsCodeInfo` layout, `_CPMASK` | layout constants. |

### Arithmetic, guards, floats, GC, process dictionary, perf counter

| Arinsal | erts | Notes |
|---|---|---|
| `ArithHelper` (`ModuleEnv::arithmetic_helper`, op index argument) | `erts_mixed_plus`, `erts_mixed_minus`, `erts_mixed_times`, `erts_mixed_div`, `erts_int_div_rem`, `erts_mul_add`, `erts_unary_minus`, `erts_bnot`, `erts_band`/`bor`/`bxor`/`bsl`/`bsr` (via `emit_bitwise_fallback_*`) | one multiplexed helper with an op index is **Arinsal-only**; erts calls the specific function. |
| `GuardHelper`, `GuardHelper3` | the individual guard BIF C functions (`length_1`, `erts_trapping_length_1`, `tuple_size_1`, ..., `bif_table[i].f`) | multiplexed helper: Arinsal-only. |
| `GcHook` (`ModuleEnv::gc_hook`, `arinsal_beamasm_gc_sync`) | `erl_gc.c:erts_garbage_collect_nobump` via global `garbage_collect` | |
| `BigToFloat` | `big.c:big_to_double` (from `fconv_shared`) | |
| `ModuleEnv::process_dictionary_get_helper` | `erl_process_dict.c:erts_pd_hash_get` / `erts_pd_hash_get_with_hx` | |
| `ModuleEnv::sys_perf_counter` | `i_perf_counter` (instr_common.cpp) → `erts_sys_perf_counter` | |
| `ModuleEnv::erts_this_node` | `&erts_this_node` global | |
| `set_cursor_failure_hook` (global `OnceLock`) | `JIT_HARD_DEBUG` `emit_validate`/`beam_jit_validate_term` | debug aid in a global: Arinsal-only. |

### Bit syntax (`bs_match::BsMatchHelper`, `BsMatchCmdHelper`, `bs_construct::*`)

| Arinsal | erts | Notes |
|---|---|---|
| `BsMatchHelper` (op index) | `erts_bs_start_match_3`, `erts_bs_get_integer_2`, `erts_bs_get_binary_2`, `erts_bs_get_float_2`, `erts_bs_get_utf8/16`, `beam_jit_bs_get_integer`, `erts_build_sub_bitstring`, `erts_cmp_bits` | multiplexed: Arinsal-only. |
| `BsMatchCmdHelper` with operands in `SchedulerRegisters::match_staging` | the same functions, operands in ARGn | `match_staging` is an Arinsal-only staging area. |
| `BsInitWritableHelper` | `erl_bits.c:erts_bs_init_writable` | |
| `BsCreateBinHelpers{append_checked, private_append, init_bits, bit_size, utf8/16/32_size, fail, put_integer, put_binary, put_binary_all, put_float, put_utf8/16/32, put_string}` | `erts_bs_append_checked`, `erts_bs_private_append_checked`, `beam_jit_bs_init_bits`, `beam_jit_bs_bit_size`, `erts_bs_get_utf8_size`/inline utf16/32 size, `beam_jit_bs_construct_fail_info`, `erts_bs_put_integer_be/le`, `erts_bs_put_binary`, `beam_jit_bs_put_binary_all`, `erts_bs_put_float`, `erts_bs_put_utf8` (inline `construct_utf8_shared`), `erts_bs_put_utf16`, `erts_bs_put_string` | `put_integer` covers be/le with a flag; erts calls one per endianness. |

### Records (`records::RecordRuntime`)

| Arinsal | erts |
|---|---|
| `get_field`, `get_local_field`, `create_local`, `create`, `get_elements`, `update` | `erl_get_record_field`, `erl_get_local_record_field`, `erl_create_local_native_record`, `erl_create_native_record`, `erl_get_record_elements`, `erl_update_native_record` (erl_record.c, via instr_records.cpp) |

### Native entry/exit (`rt.rs`, `tmp_mem` slots)

| Arinsal | erts | Notes |
|---|---|---|
| `tmp_mem[3]` exit marker, `tmp_mem[4]` exit fragment, `tmp_mem[6]` native error pc, `ExitReason::CallUnported` | `process_main` loop: `context_switch`, `do_schedule`, `erts_schedule` | **Arinsal-only**: the scheduler loop runs in Rust and native code leaves through an exit fragment; erts runs the scheduler loop inside `process_main` (see `scheduler_loop_in_jit.md`). |
| `tmp_mem[5]` trace return hook (`arinsal_beamasm_native_trace_return(c_p, kind, reg)`) | global/static `return_trace`, `i_return_to_trace`, `i_call_trace_return` calling `beam_jit_return_to_trace`, `erts_call_trace_return`, `return_trace` (`beam_bp.c`, `beam_jit_common.cpp`) | one hook with a kind index, found through a scheduler register: Arinsal-only. |
| `entry_return`, `trap_return`, `active_code_ix` fields in `SchedulerRegisters` | erts: CP on the Erlang stack, `c_p->i`, `the_active_code_index` read in `process_main` | Arinsal-only fields. |

## Migration order

x86 is built on the target structure from the start: each x86 fragment or emitter that needs a
runtime function declares the erts symbol (above) and the vm box that owns the mechanism
provides the `#[no_mangle]` definition. Order follows the x86 boxes:

1. R7-R10 (global fragments): `handle_error`, `call_error_handler`, `erts_garbage_collect_nobump`,
   `beam_jit_handle_unloaded_fun`, `save_calls`, `erts_generic_breakpoint`; this replaces
   `DispatchRuntimeHelpers`, `RaiseFragments`, `GcHook`, `ExceptionResolver`.
2. R11 receive: `erts_proc_sig_receive_helper`, `erts_msgq_*`, `beam_jit_remove_message`,
   `beam_jit_wait_*`, `beam_jit_timeout*`, `beam_jit_take_receive_lock`; removes `ReceiveHooks`,
   `ReceiveFragments`, `InlinePeek`, `RECV_MARKER_FETCH`, `LOOP_REC_FETCH` (requires the
   scheduler loop in `process_main`, `scheduler_loop_in_jit.md`).
3. I2-I6 arithmetic/float: the `erts_mixed_*` family, `big_to_double`; removes `ArithHelper`.
4. I9-I12 guards, BIFs, calls: guard BIF C functions, `beam_jit_call_bif`, `fixed_apply`,
   `apply`, `erts_gc_after_bif_call_lhf`; removes `GuardHelper*`, `ApplyRuntime`,
   `ApplyResolution`, the dispatch identities.
5. I14-I15 maps: `get_map_element*`, `beam_jit_get_map_elements`, `erts_gc_new_map`,
   `erts_gc_update_map_*`, `erts_maps_put/update` with `embed_vararg_rodata`; removes
   `MapRuntime`, X6 staging, `MapFragments`.
6. I16 records, I18-I21 bit syntax: the `erl_*record*` and `erts_bs_*`/`beam_jit_bs_*` sets;
   removes `RecordRuntime`, `BsMatchHelper`, `BsMatchCmdHelper` + `match_staging`,
   `BsCreateBinHelpers`.
7. arm (later, on a Mac): the same steps in the same order on `jit/arm`, deleting each hook
   struct/`ModuleEnv` method once no arm emitter uses it; `ModuleEnv` shrinks to the loader
   queries erts' `BeamFile`/loader provide (atoms, literals, imports, lambdas).

Until the arm migration, the hook types stay in `arm/`. Of the arch-neutral move candidates
none survives the design as a shared type: function-pointer types and hook structs are
replaced by direct symbols; `ApplyResolution` is replaced by erts' `const Export *` return;
`ApplyKind` selects between one shared Arinsal apply emitter where erts has separate emitters
(`emit_i_apply`, `emit_i_apply_fun`, `emit_apply`); `MapLookup*` is replaced by the rodata
vararg table; the static MFAs are per-arch file statics in erts; `ExportEntry` is already in
`arinsal_term`. So nothing moves to `common/` for now: moving these would make Arinsal-only
contracts shared by x86.
