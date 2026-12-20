//! Direct C ABI runtime imports for native x86-64 fragments.
//!
//! Port of erts/emulator/beam/jit/x86/beam_asm_global.cpp (C headers), OTP-29.1.1.

use arinsal_term::Term;
use core::ffi::c_void;

// The pointer exposes the fixed C-layout prefix; trailing BIF bookkeeping is Rust-only.
#[allow(improper_ctypes)]
// SAFETY: ErtsScheduleFn checks this declaration against the VM definition.
unsafe extern "C" {
    /// `Process *erts_schedule(ErtsSchedulerData *esdp, Process *p, int calls)` (VM), the
    /// call at `schedule_next` of `process_main`.
    pub safe fn erts_schedule(
        esdp: *mut core::ffi::c_void,
        p: *mut crate::ProcessHeader,
        calls: i32,
    ) -> *mut crate::ProcessHeader;
}
const _: crate::common::beam_jit_common_hpp::ErtsScheduleFn = erts_schedule;

// Port of erts/emulator/beam/jit/x86/instr_bif.cpp:1136 (get_on_load_address), OTP-29.1.1.
// The VM exports this static erts helper's C symbol to generated code.
// SAFETY: GetOnLoadAddressFn checks the ABI on both sides of the link.
unsafe extern "C" {
    /// `ErtsCodePtr get_on_load_address(Process *, Eterm)`.
    pub safe fn get_on_load_address(c_p: *mut crate::ProcessHeader, module: Term) -> usize;
}
const _: crate::common::beam_jit_common_hpp::GetOnLoadAddressFn = get_on_load_address;

// Port of erts/emulator/beam/jit/x86/beam_asm_global.cpp:28-32 (`extern "C" { #include
// "bif.h" #include "beam_common.h" }`) and erl_gc.h, OTP-29.1.1: the runtime functions the
// fragments of this file call by address (`runtime_call`). They are defined with these erts
// names and C signatures by the VM (priv-docs/design/jit_runtime_symbols.md); fragments take their
// address with `addr(f as *const ())`. `beam_asm_global` re-exports them.
// SAFETY: the signature aliases below are checked by the declarations and VM definitions.
unsafe extern "C" {
    /// `ErtsCodePtr handle_error(Process *c_p, ErtsCodePtr pc, Eterm *reg,
    /// const ErtsCodeMFA *bif_mfa)` (beam_common.h): the handler to continue at, or null.
    pub safe fn handle_error(
        c_p: *mut crate::ProcessHeader,
        pc: usize,
        reg: *mut u64,
        bif_mfa: *const arinsal_term::ErtsCodeMfa,
    ) -> usize;
    /// `const Export *call_error_handler(Process *p, const ErtsCodeMFA *mfa, Eterm *reg,
    /// Eterm func)` (beam_common.h): the `Export` address, or null. `Export` is read only by
    /// native code, so it crosses as an address.
    pub safe fn call_error_handler(
        c_p: *mut crate::ProcessHeader,
        mfa: *const arinsal_term::ErtsCodeMfa,
        reg: *mut Term,
        func: Term,
    ) -> usize;
    /// `int erts_garbage_collect_nobump(Process *p, Uint need, Eterm *objv, int nobj,
    /// int fcalls)` (erl_gc.h:171): reductions spent.
    pub safe fn erts_garbage_collect_nobump(
        c_p: *mut crate::ProcessHeader,
        need: usize,
        objv: *mut u64,
        nobj: i32,
        fcalls: i32,
    ) -> i32;
}
const _: crate::common::beam_jit_common_hpp::HandleErrorFn = handle_error;
const _: crate::common::beam_jit_common_hpp::CallErrorHandlerFn = call_error_handler;
const _: crate::common::beam_jit_common_hpp::ErtsGarbageCollectNobumpFn =
    erts_garbage_collect_nobump;

// Port of erts/emulator/beam/jit/x86/instr_bif.cpp runtime-call declarations (erl_gc.h),
// OTP-29.1.1.
// SAFETY: the signature aliases below also check the VM definitions.
unsafe extern "C" {
    /// `Eterm erts_gc_after_bif_call_lhf(Process *p, ErlHeapFragment *live_hf_end,
    /// Eterm result, Eterm *regs, Uint arity)` (erl_gc.h): collects after a BIF whose result
    /// left a collection desired; `live_hf_end` is `c_p->mbuf` before the call.
    pub safe fn erts_gc_after_bif_call_lhf(
        c_p: *mut crate::ProcessHeader,
        live_hf_end: usize,
        result: arinsal_term::Term,
        regs: *mut arinsal_term::Term,
        arity: u64,
    ) -> arinsal_term::Term;
}
const _: crate::common::beam_jit_common_hpp::ErtsGcAfterBifCallLhfFn = erts_gc_after_bif_call_lhf;

// Port of erts/emulator/beam/jit/x86/instr_arith.cpp runtime-call declarations, OTP-29.1.1.
// SAFETY: the signature aliases below also check the runtime definitions.
unsafe extern "C" {
    /// `Eterm erts_band(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_band(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bnot(Process *p, Eterm arg)`.
    pub safe fn erts_bnot(
        c_p: *mut crate::ProcessHeader,
        arg: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bor(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_bor(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bsl(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_bsl(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bsr(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_bsr(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bxor(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_bxor(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `int erts_int_div_rem(Process *p, Eterm arg1, Eterm arg2, Eterm *q, Eterm *r)`.
    pub safe fn erts_int_div_rem(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
        quotient: *mut arinsal_term::Term,
        remainder: *mut arinsal_term::Term,
    ) -> i32;
    /// `Eterm erts_mixed_div(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_mixed_div(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_mixed_minus(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_mixed_minus(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_mixed_plus(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_mixed_plus(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_mixed_times(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_mixed_times(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_mul_add(Process *p, Eterm arg1, Eterm arg2, Eterm arg3, Eterm *pp)`.
    pub safe fn erts_mul_add(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
        arg3: arinsal_term::Term,
        result: *mut arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_unary_minus(Process *p, Eterm arg1)`.
    pub safe fn erts_unary_minus(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
    ) -> arinsal_term::Term;
}
const _: crate::common::beam_jit_common_hpp::ErtsBandFn = erts_band;
const _: crate::common::beam_jit_common_hpp::ErtsBnotFn = erts_bnot;
const _: crate::common::beam_jit_common_hpp::ErtsBorFn = erts_bor;
const _: crate::common::beam_jit_common_hpp::ErtsBslFn = erts_bsl;
const _: crate::common::beam_jit_common_hpp::ErtsBsrFn = erts_bsr;
const _: crate::common::beam_jit_common_hpp::ErtsBxorFn = erts_bxor;
const _: crate::common::beam_jit_common_hpp::ErtsIntDivRemFn = erts_int_div_rem;
const _: crate::common::beam_jit_common_hpp::ErtsMixedDivFn = erts_mixed_div;
const _: crate::common::beam_jit_common_hpp::ErtsMixedMinusFn = erts_mixed_minus;
const _: crate::common::beam_jit_common_hpp::ErtsMixedPlusFn = erts_mixed_plus;
const _: crate::common::beam_jit_common_hpp::ErtsMixedTimesFn = erts_mixed_times;
const _: crate::common::beam_jit_common_hpp::ErtsMulAddFn = erts_mul_add;
const _: crate::common::beam_jit_common_hpp::ErtsUnaryMinusFn = erts_unary_minus;

// Port of erts/emulator/beam/jit/x86/instr_float.cpp (`extern "C" { #include "big.h" }`),
// OTP-29.1.1: `big_to_double` writes the converted float to TMP_MEM1.
// SAFETY: BigToDoubleFn checks the ABI on both sides of the link.
unsafe extern "C" {
    /// `int big_to_double(Eterm x, double *resp)` (big.h).
    pub safe fn big_to_double(x: arinsal_term::Term, resp: *mut f64) -> i32;
}
const _: crate::common::beam_jit_common_hpp::BigToDoubleFn = big_to_double;

// Port of erts/emulator/beam/jit/x86/instr_guard_bifs.cpp (`erl_utils.h`), OTP-29.1.1:
// exact comparison runtime function called by address. The map lookup declaration is shared
// with instr_map below.
// SAFETY: the signature alias below also checks the runtime definition.
unsafe extern "C" {
    /// `int eq(Eterm a, Eterm b)` (erl_utils.h / utils.c).
    pub safe fn eq(a: arinsal_term::Term, b: arinsal_term::Term) -> i32;
}
const _: crate::common::beam_jit_common_hpp::EqFn = eq;

// Port of erts/emulator/beam/erl_process_dict.h, erl_bif_op.h, erl_utils.h and
// erts/emulator/sys/{unix/erl_unix_sys.h,win32/erl_win_sys.h}: runtime calls and the
// perf-counter callback table consumed by instr_common.cpp, OTP-29.1.1.
// SAFETY: the signature aliases below also check the runtime definitions.
unsafe extern "C" {
    /// `Eterm erts_pd_hash_get(Process *p, Eterm id)` (erl_process_dict.h).
    pub safe fn erts_pd_hash_get(
        c_p: *mut crate::ProcessHeader,
        id: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_pd_hash_get_with_hx(Process *p, erts_ihash_t hx, Eterm id)`
    /// (erl_process_dict.h); `erts_ihash_t` is a machine word.
    pub safe fn erts_pd_hash_get_with_hx(
        c_p: *mut crate::ProcessHeader,
        hx: u64,
        id: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erl_is_function(Process *p, Eterm term, Eterm arity)` (erl_bif_op.h).
    pub safe fn erl_is_function(
        c_p: *mut crate::ProcessHeader,
        term: arinsal_term::Term,
        arity: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Sint erts_cmp_compound(Eterm a, Eterm b, int exact, int eq_only)` (utils.h).
    pub safe fn erts_cmp_compound(
        a: arinsal_term::Term,
        b: arinsal_term::Term,
        exact: i32,
        eq_only: i32,
    ) -> isize;
    /// `int erts_cmp_atoms(Eterm a, Eterm b)` (erl_utils.h).
    pub safe fn erts_cmp_atoms(a: arinsal_term::Term, b: arinsal_term::Term) -> i32;
}
const _: crate::common::beam_jit_common_hpp::ErtsPdHashGetFn = erts_pd_hash_get;
const _: crate::common::beam_jit_common_hpp::ErtsPdHashGetWithHxFn = erts_pd_hash_get_with_hx;
const _: crate::common::beam_jit_common_hpp::ErlIsFunctionFn = erl_is_function;
const _: crate::common::beam_jit_common_hpp::ErtsCmpCompoundFn = erts_cmp_compound;
const _: crate::common::beam_jit_common_hpp::ErtsCmpAtomsFn = erts_cmp_atoms;

// Port of erts/emulator/beam/jit/x86/beam_asm_module.cpp:397-399 (i_emit_nyi) and
// erts/emulator/beam/beam_catches.h:38 (beam_catches_cons), OTP-29.1.1. erts defines
// `i_emit_nyi` static in beam_asm_module.cpp around `erts_exit(ERTS_ERROR_EXIT, "NYI: %s\n",
// msg)`; `erts_exit` belongs to the VM, which therefore defines the symbol. `beam_catches_cons`
// is called by the loader side of `patchCatches`. `beam_asm_module` re-exports both.
// SAFETY: the signature aliases below also check the VM definitions.
unsafe extern "C" {
    /// `static void i_emit_nyi(char *msg)`: halts the emulator with `NYI: <msg>`.
    pub safe fn i_emit_nyi(msg: *const core::ffi::c_char);
    /// `unsigned beam_catches_cons(ErtsCodePtr cp, unsigned cdr, ErtsCodePtr **)`: a new
    /// catch index for the handler `cp`, chained to `cdr`.
    pub safe fn beam_catches_cons(cp: usize, cdr: u32, cdrpp: *mut *mut usize) -> u32;
}
const _: crate::common::beam_jit_common_hpp::IEmitNyiFn = i_emit_nyi;
const _: crate::common::beam_jit_common_hpp::BeamCatchesConsFn = beam_catches_cons;

// Port of erts/emulator/beam/jit/x86/instr_common.cpp and instr_call.cpp (`extern "C" {
// #include "beam_common.h" }`), OTP-29.1.1: the beam_common.h functions their global fragments
// call by address. `instr_common` and `instr_call` re-export them.
// SAFETY: the signature aliases below also check the VM definitions.
unsafe extern "C" {
    /// `Eterm add_stacktrace(Process *c_p, Eterm Value, Eterm exc)` (beam_common.h).
    pub safe fn add_stacktrace(c_p: *mut crate::ProcessHeader, value: Term, exc: Term) -> Term;
    /// `void erts_sanitize_freason(Process *c_p, Eterm exc)` (beam_common.h).
    pub safe fn erts_sanitize_freason(c_p: *mut crate::ProcessHeader, exc: Term);
    /// `void save_calls(Process *p, const Export *)` (beam_common.h). `Export` crosses as an
    /// address, as for `call_error_handler`.
    pub safe fn save_calls(c_p: *mut crate::ProcessHeader, export: usize);
    /// `const Export *fixed_apply(Process *p, Eterm *reg, Uint arity, ErtsCodePtr I,
    /// Uint flags)` (beam_common.h); the export address, or null after setting the process
    /// exception.
    pub safe fn fixed_apply(
        c_p: *mut crate::ProcessHeader,
        reg: *mut u64,
        arity: u64,
        i: u64,
        flags: u64,
    ) -> Option<&'static arinsal_term::ExportEntry>;
    /// `const Export *apply(Process *p, Eterm *reg, ErtsCodePtr I, Uint flags)`
    /// (beam_common.h); the export address, or null after setting the process exception.
    pub safe fn apply(
        c_p: *mut crate::ProcessHeader,
        reg: *mut u64,
        i: u64,
        flags: u64,
    ) -> Option<&'static arinsal_term::ExportEntry>;
}
const _: crate::common::beam_jit_common_hpp::AddStacktraceFn = add_stacktrace;
const _: crate::common::beam_jit_common_hpp::ErtsSanitizeFreasonFn = erts_sanitize_freason;
const _: crate::common::beam_jit_common_hpp::SaveCallsFn = save_calls;
const _: crate::common::beam_jit_common_hpp::FixedApplyFn = fixed_apply;
const _: crate::common::beam_jit_common_hpp::ApplyFn = apply;

// Port of erts/emulator/beam/jit/x86/instr_common.cpp runtime declarations, OTP-29.1.1.
// SAFETY: the signature aliases below also check the VM definitions.
unsafe extern "C" {
    /// `int raw_raise(Eterm stacktrace, Eterm exc_class, Eterm value, Process *c_p)`
    /// (beam_common.h).
    pub safe fn raw_raise(
        stacktrace: arinsal_term::Term,
        exc_class: arinsal_term::Term,
        value: arinsal_term::Term,
        c_p: *mut crate::ProcessHeader,
    ) -> i32;
    /// `Eterm build_stacktrace(Process *c_p, Eterm exc)` (global.h).
    pub safe fn build_stacktrace(
        c_p: *mut crate::ProcessHeader,
        exc: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `void erts_do_exit_process(Process *p, Eterm reason)` (erl_process.h).
    pub safe fn erts_do_exit_process(c_p: *mut crate::ProcessHeader, reason: Term);
    /// `void erts_continue_exit_process(Process *p)` (erl_process.h).
    pub safe fn erts_continue_exit_process(c_p: *mut crate::ProcessHeader);
}
const _: crate::common::beam_jit_common_hpp::RawRaiseFn = raw_raise;
const _: crate::common::beam_jit_common_hpp::BuildStacktraceFn = build_stacktrace;
const _: crate::common::beam_jit_common_hpp::ErtsDoExitProcessFn = erts_do_exit_process;
const _: crate::common::beam_jit_common_hpp::ErtsContinueExitProcessFn = erts_continue_exit_process;

// Port of erts/emulator/beam/jit/x86/instr_records.cpp and instr_trace.cpp runtime-call
// declarations, OTP-29.1.1. These helpers are part of the BeamAsm runtime ABI.
// SAFETY: the signature aliases below also check the VM definitions.
unsafe extern "C" {
    /// `bool erl_get_record_elements(Process *, Eterm *, Eterm, Uint, const Eterm *)`.
    pub safe fn erl_get_record_elements(
        c_p: *mut crate::ProcessHeader,
        registers: *mut Term,
        source: Term,
        count: usize,
        elements: *const Term,
    ) -> bool;
    /// `Eterm erl_create_local_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
    pub safe fn erl_create_local_native_record(
        c_p: *mut crate::ProcessHeader,
        registers: *mut Term,
        definition: Term,
        live: usize,
        count: usize,
        elements: *const Term,
    ) -> Term;
    /// `Eterm erl_create_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
    pub safe fn erl_create_native_record(
        c_p: *mut crate::ProcessHeader,
        registers: *mut Term,
        definition_id: Term,
        live: usize,
        count: usize,
        elements: *const Term,
    ) -> Term;
    /// `Eterm erl_update_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
    pub safe fn erl_update_native_record(
        c_p: *mut crate::ProcessHeader,
        registers: *mut Term,
        source: Term,
        live: usize,
        count: usize,
        elements: *const Term,
    ) -> Term;
    /// `Eterm erl_get_local_record_field(Process *, Eterm, Eterm, Eterm)`.
    pub safe fn erl_get_local_record_field(
        c_p: *mut crate::ProcessHeader,
        source: Term,
        definition_id: Term,
        name: Term,
    ) -> Term;
    /// `Eterm erl_get_record_field(Process *, Eterm, Eterm, Eterm)`.
    pub safe fn erl_get_record_field(
        c_p: *mut crate::ProcessHeader,
        source: Term,
        definition_id: Term,
        name: Term,
    ) -> Term;
    /// `void erts_call_trace_return(Process *, const ErtsCodeInfo *, Eterm, Eterm)`.
    pub safe fn erts_call_trace_return(
        c_p: *mut crate::ProcessHeader,
        previous_info: *const core::ffi::c_void,
        bp_flags: Term,
        session_id: Term,
    );
    /// `void erts_trace_return(Process *, ErtsCodeMFA *, Eterm, ErtsTracer, Eterm)`.
    pub safe fn erts_trace_return(
        c_p: *mut crate::ProcessHeader,
        mfa: *mut arinsal_term::ErtsCodeMfa,
        value: Term,
        tracer: Term,
        session_id: Term,
    );
    /// `void erts_hibernate(Process *, Eterm *, int)`.
    pub safe fn erts_hibernate(c_p: *mut crate::ProcessHeader, registers: *mut u64, arg: i32);
    /// `void beam_jit_return_to_trace(Process *, Eterm, Eterm *)`.
    pub safe fn beam_jit_return_to_trace(
        c_p: *mut crate::ProcessHeader,
        session_id: Term,
        continuation: *mut u64,
    );
}
const _: crate::common::beam_jit_common_hpp::ErlGetRecordElementsFn = erl_get_record_elements;
const _: crate::common::beam_jit_common_hpp::ErlCreateLocalNativeRecordFn =
    erl_create_local_native_record;
const _: crate::common::beam_jit_common_hpp::ErlCreateNativeRecordFn = erl_create_native_record;
const _: crate::common::beam_jit_common_hpp::ErlUpdateNativeRecordFn = erl_update_native_record;
const _: crate::common::beam_jit_common_hpp::ErlGetLocalRecordFieldFn = erl_get_local_record_field;
const _: crate::common::beam_jit_common_hpp::ErlGetRecordFieldFn = erl_get_record_field;
const _: crate::common::beam_jit_common_hpp::ErtsCallTraceReturnFn = erts_call_trace_return;
const _: crate::common::beam_jit_common_hpp::ErtsTraceReturnFn = erts_trace_return;
const _: crate::common::beam_jit_common_hpp::ErtsHibernateFn = erts_hibernate;
const _: crate::common::beam_jit_common_hpp::BeamJitReturnToTraceFn = beam_jit_return_to_trace;

/// The runtime wrapper around `erts_trace_return` used by the static helper in erts.
///
/// # Safety
/// Generated code calls this with the live process and the return-trace frame; the same
/// contract as erts `return_trace` in instr_trace.cpp.
// Port of erts/emulator/beam/jit/x86/instr_trace.cpp:172-180 (return_trace), OTP-29.1.1.
pub unsafe extern "C" fn return_trace(
    c_p: *mut crate::ProcessHeader,
    mfa: *mut arinsal_term::ErtsCodeMfa,
    value: Term,
    tracer: Term,
    session_id: Term,
) {
    // `ERTS_UNREQ_PROC_MAIN_LOCK` / `ERTS_REQ_PROC_MAIN_LOCK` compile to no-ops in release
    // builds without ERTS_ENABLE_LOCK_CHECK, which is the runtime this assembler emits for.
    erts_trace_return(c_p, mfa, value, tracer, session_id)
}

// Port of erts/emulator/beam/jit/x86/instr_bif.cpp runtime-call declarations, OTP-29.1.1.
// SAFETY: the signature aliases below also check the VM definitions.
unsafe extern "C" {
    /// `Eterm erts_trapping_length_1(Process *, Eterm *)`.
    pub safe fn erts_trapping_length_1(
        c_p: *mut crate::ProcessHeader,
        args: *mut arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `ErtsCodeMFA *ubif2mfa(void *)`.
    pub safe fn ubif2mfa(function: *const core::ffi::c_void) -> *const arinsal_term::ErtsCodeMfa;
    /// `ErtsCodePtr erts_call_nif_early(Process *, const ErtsCodeInfo *)`.
    pub safe fn erts_call_nif_early(
        c_p: *mut crate::ProcessHeader,
        code_info: *const crate::common::beam_asm_h::ErtsCodeInfo,
    ) -> usize;
    /// `ErtsCodePtr erts_printable_return_address(const Process *, const Eterm *)`.
    pub safe fn erts_printable_return_address(
        c_p: *const crate::ProcessHeader,
        stack: *const u64,
    ) -> usize;
    /// `Eterm beam_jit_call_bif(Process *, Eterm *, ErtsCodePtr, ErtsBifFunc, Uint)`.
    pub safe fn beam_jit_call_bif(
        c_p: *mut crate::ProcessHeader,
        registers: *mut arinsal_term::Term,
        instruction: arinsal_term::ErtsCodePtr,
        function: crate::common::beam_jit_common_hpp::ErtsBifFunc,
        arity: usize,
    ) -> arinsal_term::Term;
    /// `Eterm beam_jit_call_nif(Process *, ErtsCodePtr, Eterm *, BeamJitNifF *, erl_module_nif *)`.
    pub safe fn beam_jit_call_nif(
        c_p: *mut crate::ProcessHeader,
        instruction: usize,
        registers: *mut Term,
        function: usize,
        module: usize,
    ) -> Term;
    /// `enum beam_jit_nif_load_ret beam_jit_load_nif(Process *, ErtsCodePtr, Eterm *)`.
    pub safe fn beam_jit_load_nif(
        c_p: *mut crate::ProcessHeader,
        instruction: usize,
        registers: *mut Term,
    ) -> crate::common::beam_jit_common_hpp::BeamJitNifLoadRet;
    /// `int erts_alcu_enable_code_atags`.
    pub safe static erts_alcu_enable_code_atags: i32;
}
const _: crate::common::beam_jit_common_hpp::ErtsTrappingLength1Fn = erts_trapping_length_1;
const _: crate::common::beam_jit_common_hpp::Ubif2mfaFn = ubif2mfa;
const _: crate::common::beam_jit_common_hpp::ErtsCallNifEarlyFn = erts_call_nif_early;
const _: crate::common::beam_jit_common_hpp::ErtsPrintableReturnAddressFn =
    erts_printable_return_address;
const _: crate::common::beam_jit_common_hpp::BeamJitCallBifFn = beam_jit_call_bif;
const _: crate::common::beam_jit_common_hpp::BeamJitCallNifFn = beam_jit_call_nif;
const _: crate::common::beam_jit_common_hpp::BeamJitLoadNifFn = beam_jit_load_nif;

// Port of erts/emulator/beam/jit/beam_jit_common.hpp, OTP-29.1.1: the JIT-only runtime
// helpers of jit/beam_jit_common.cpp the x86 fragments call by address. `instr_fun` re-exports
// them.
// SAFETY: the signature aliases below also check the VM definitions.
unsafe extern "C" {
    /// `const Export *beam_jit_handle_unloaded_fun(Process *c_p, Eterm *reg, int arity,
    /// Eterm fun_thing, ErtsCodeIndex code_ix)`: the export to call, or null with
    /// `c_p->freason` set. `Export` crosses as an address.
    pub safe fn beam_jit_handle_unloaded_fun(
        c_p: *mut crate::ProcessHeader,
        reg: *mut Term,
        arity: i32,
        fun_thing: Term,
        code_ix: u32,
    ) -> usize;
    /// `Eterm beam_jit_build_argument_list(Process *c_p, const Eterm *regs, int arity)`.
    pub safe fn beam_jit_build_argument_list(
        c_p: *mut crate::ProcessHeader,
        regs: *const Term,
        arity: i32,
    ) -> Term;
}
const _: crate::common::beam_jit_common_hpp::BeamJitHandleUnloadedFunFn =
    beam_jit_handle_unloaded_fun;
const _: crate::common::beam_jit_common_hpp::BeamJitBuildArgumentListFn =
    beam_jit_build_argument_list;

// Port of erts/emulator/beam/jit/beam_jit_common.hpp, global.h and beam_bp.h, OTP-29.1.1:
// runtime entries called by the x86 BIF, NIF and export-breakpoint fragments.
// SAFETY: the signature aliases below also check the VM definitions.
unsafe extern "C" {
    /// `BeamInstr erts_generic_breakpoint(Process *, ErtsCodeInfo *, Eterm *)`.
    pub safe fn erts_generic_breakpoint(
        c_p: *mut crate::ProcessHeader,
        code_info: *mut arinsal_term::ErtsCodeInfo,
        reg: *mut u64,
    ) -> usize;
    /// `int erts_call_dirty_nif(ErtsSchedulerData *, Process *, ErtsCodePtr, const Eterm *)`.
    pub fn erts_call_dirty_nif(
        scheduler_data: *mut c_void,
        c_p: *mut crate::ProcessHeader,
        instruction: usize,
        reg: *const u64,
    ) -> i32;
}
const _: crate::common::beam_jit_common_hpp::ErtsGenericBreakpointFn = erts_generic_breakpoint;

// Port of erts/emulator/beam/jit/x86/instr_bs.cpp (`extern "C" { #include "erl_binary.h"
// #include "erl_bits.h" #include "beam_common.h" }` and the beam_jit_bs_* helpers of
// jit/beam_jit_common.hpp), OTP-29.1.1: the runtime functions the bit syntax emitters and
// fragments call by address. `ErlSubBits *` and `const BinRef *` cross as addresses (native
// code only passes them on); `instr_bs` re-exports them.
// SAFETY: the signature aliases below also check the runtime definitions.
unsafe extern "C" {
    /// `void beam_jit_bs_field_size_argument_error(Process *c_p, Eterm size)`
    /// (beam_jit_common.hpp).
    pub safe fn beam_jit_bs_field_size_argument_error(
        c_p: *mut crate::ProcessHeader,
        size: arinsal_term::Term,
    );
    /// `Eterm beam_jit_bs_get_integer(Process *c_p, Eterm *reg, Eterm context, Uint flags,
    /// Uint size, Uint Live)` (beam_jit_common.hpp).
    pub safe fn beam_jit_bs_get_integer(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        context: arinsal_term::Term,
        flags: u64,
        size: u64,
        live: u64,
    ) -> arinsal_term::Term;
    /// `void beam_jit_bs_construct_fail_info(Process *c_p, Uint packed_error_info,
    /// Eterm arg3, Eterm arg1)` (beam_jit_common.hpp).
    pub safe fn beam_jit_bs_construct_fail_info(
        c_p: *mut crate::ProcessHeader,
        packed_error_info: u64,
        arg3: arinsal_term::Term,
        arg1: arinsal_term::Term,
    );
    /// `Eterm beam_jit_bs_init_bits(Process *c_p, Eterm *reg, struct erl_bits_state *EBS,
    /// Uint num_bits, Uint alloc, unsigned Live)` (beam_jit_common.hpp).
    pub safe fn beam_jit_bs_init_bits(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        ebs: *mut u64,
        num_bits: u64,
        alloc: u64,
        live: u32,
    ) -> arinsal_term::Term;
    /// `ErlSubBits *erts_bs_start_match_3(Process *p, Eterm Bin)` (erl_bits.h).
    pub safe fn erts_bs_start_match_3(
        c_p: *mut crate::ProcessHeader,
        bin: arinsal_term::Term,
    ) -> *mut u64;
    /// `Eterm erts_bs_get_integer_2(Process *p, Uint num_bits, unsigned flags,
    /// ErlSubBits *sb)` (erl_bits.h).
    pub safe fn erts_bs_get_integer_2(
        c_p: *mut crate::ProcessHeader,
        num_bits: u64,
        flags: u32,
        sb: *mut u64,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bs_get_float_2(Process *p, Uint num_bits, unsigned flags,
    /// ErlSubBits *sb)` (erl_bits.h).
    pub safe fn erts_bs_get_float_2(
        c_p: *mut crate::ProcessHeader,
        num_bits: u64,
        flags: u32,
        sb: *mut u64,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bs_get_binary_2(Process *p, Uint num_bits, ErlSubBits *sb)` (erl_bits.h).
    pub safe fn erts_bs_get_binary_2(
        c_p: *mut crate::ProcessHeader,
        num_bits: u64,
        sb: *mut u64,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bs_get_utf8(ErlSubBits *sb)` (erl_bits.h).
    pub safe fn erts_bs_get_utf8(sb: *mut u64) -> arinsal_term::Term;
    /// `Eterm erts_bs_get_utf16(ErlSubBits *sb, Uint flags)` (erl_bits.h).
    pub safe fn erts_bs_get_utf16(sb: *mut u64, flags: u64) -> arinsal_term::Term;
    /// `Eterm erts_bs_init_writable(Process *p, Eterm sz)` (erl_bits.h).
    pub safe fn erts_bs_init_writable(
        c_p: *mut crate::ProcessHeader,
        sz: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `int erts_cmp_bits(const byte *a_ptr, Uint a_offs, const byte *b_ptr, Uint b_offs,
    /// Uint size)` (erl_bits.h).
    pub safe fn erts_cmp_bits(
        a_ptr: *const u8,
        a_offs: u64,
        b_ptr: *const u8,
        b_offs: u64,
        size: u64,
    ) -> i32;
    /// `Eterm erts_build_sub_bitstring(Eterm **hp, Eterm br_flags, const BinRef *br,
    /// const byte *base, Uint offset, Uint size)` (erl_bits.h).
    pub safe fn erts_build_sub_bitstring(
        hp: *mut *mut u64,
        br_flags: u64,
        br: *const u64,
        base: *const u8,
        offset: u64,
        size: u64,
    ) -> arinsal_term::Term;
}
const _: crate::common::beam_jit_common_hpp::BeamJitBsFieldSizeArgumentErrorFn =
    beam_jit_bs_field_size_argument_error;
const _: crate::common::beam_jit_common_hpp::BeamJitBsGetIntegerFn = beam_jit_bs_get_integer;
const _: crate::common::beam_jit_common_hpp::BeamJitBsConstructFailInfoFn =
    beam_jit_bs_construct_fail_info;
const _: crate::common::beam_jit_common_hpp::BeamJitBsInitBitsFn = beam_jit_bs_init_bits;
const _: crate::common::beam_jit_common_hpp::ErtsBsStartMatch3Fn = erts_bs_start_match_3;
const _: crate::common::beam_jit_common_hpp::ErtsBsGetInteger2Fn = erts_bs_get_integer_2;
const _: crate::common::beam_jit_common_hpp::ErtsBsGetFloat2Fn = erts_bs_get_float_2;
const _: crate::common::beam_jit_common_hpp::ErtsBsGetBinary2Fn = erts_bs_get_binary_2;
const _: crate::common::beam_jit_common_hpp::ErtsBsGetUtf8Fn = erts_bs_get_utf8;
const _: crate::common::beam_jit_common_hpp::ErtsBsGetUtf16Fn = erts_bs_get_utf16;
const _: crate::common::beam_jit_common_hpp::ErtsBsInitWritableFn = erts_bs_init_writable;
const _: crate::common::beam_jit_common_hpp::ErtsCmpBitsFn = erts_cmp_bits;
const _: crate::common::beam_jit_common_hpp::ErtsBuildSubBitstringFn = erts_build_sub_bitstring;

// Port of erts/emulator/beam/jit/x86/instr_bs.cpp (emit_i_bs_create_bin), OTP-29.1.1.
// These are the erts bit-syntax construction entry points addressed by `runtime_call`.
// SAFETY: the signature aliases below also check the runtime definitions.
unsafe extern "C" {
    /// `Eterm erts_bs_append_checked(Process *p, Eterm *reg, Uint live, Uint size,
    /// Uint extra_words, Uint unit)` (erl_bits.h).
    pub safe fn erts_bs_append_checked(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        live: u64,
        size: u64,
        extra_words: u64,
        unit: u64,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bs_private_append_checked(ErlBitsState *EBS, Process *p, Eterm bin,
    /// Uint size)` (erl_bits.h).
    pub safe fn erts_bs_private_append_checked(
        ebs: *mut u64,
        c_p: *mut crate::ProcessHeader,
        bin: arinsal_term::Term,
        size: u64,
    ) -> arinsal_term::Term;
    /// `int erts_bs_put_binary(ErlBitsState *EBS, Process *p, Eterm bin, Uint num_bits)`
    /// (erl_bits.h).
    pub safe fn erts_bs_put_binary(
        ebs: *mut u64,
        c_p: *mut crate::ProcessHeader,
        bin: arinsal_term::Term,
        num_bits: u64,
    ) -> i32;
    /// `int erts_bs_put_binary_all(ErlBitsState *EBS, Process *p, Eterm bin, Uint unit)`
    /// (erl_bits.h).
    pub safe fn erts_bs_put_binary_all(
        ebs: *mut u64,
        c_p: *mut crate::ProcessHeader,
        bin: arinsal_term::Term,
        unit: u64,
    ) -> i32;
    /// `void beam_jit_bs_put_binary_all(ErlBitsState *EBS, Process *p, Eterm bin)`
    /// (beam_jit_common.hpp).
    pub safe fn beam_jit_bs_put_binary_all(
        ebs: *mut u64,
        c_p: *mut crate::ProcessHeader,
        bin: arinsal_term::Term,
    );
    /// `Eterm erts_bs_put_float(ErlBitsState *EBS, Process *p, Eterm float, Uint num_bits,
    /// int flags)` (erl_bits.h).
    pub safe fn erts_bs_put_float(
        ebs: *mut u64,
        c_p: *mut crate::ProcessHeader,
        float: arinsal_term::Term,
        num_bits: u64,
        flags: i32,
    ) -> arinsal_term::Term;
    /// `int erts_bs_put_integer_be(ErlBitsState *EBS, Eterm integer, Uint num_bits)`
    /// (erl_bits.h).
    pub safe fn erts_bs_put_integer_be(
        ebs: *mut u64,
        integer: arinsal_term::Term,
        num_bits: u64,
    ) -> i32;
    /// `int erts_bs_put_integer_le(ErlBitsState *EBS, Eterm integer, Uint num_bits)`
    /// (erl_bits.h).
    pub safe fn erts_bs_put_integer_le(
        ebs: *mut u64,
        integer: arinsal_term::Term,
        num_bits: u64,
    ) -> i32;
    /// `int erts_bs_put_utf16(ErlBitsState *EBS, Eterm integer, Uint flags)` (erl_bits.h).
    pub safe fn erts_bs_put_utf16(ebs: *mut u64, integer: arinsal_term::Term, flags: u64) -> i32;
    /// `void erts_bs_put_string(ErlBitsState *EBS, byte *iptr, Uint num_bytes)` (erl_bits.h).
    pub safe fn erts_bs_put_string(ebs: *mut u64, string: *const u8, num_bytes: u64);
}
const _: crate::common::beam_jit_common_hpp::ErtsBsAppendCheckedFn = erts_bs_append_checked;
const _: crate::common::beam_jit_common_hpp::ErtsBsPrivateAppendCheckedFn =
    erts_bs_private_append_checked;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutBinaryFn = erts_bs_put_binary;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutBinaryAllFn = erts_bs_put_binary_all;
const _: crate::common::beam_jit_common_hpp::BeamJitBsPutBinaryAllFn = beam_jit_bs_put_binary_all;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutFloatFn = erts_bs_put_float;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutIntegerBeFn = erts_bs_put_integer_be;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutIntegerLeFn = erts_bs_put_integer_le;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutUtf16Fn = erts_bs_put_utf16;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutStringFn = erts_bs_put_string;

// Port of erts/emulator/beam/jit/x86/instr_msg.cpp (`extern "C" { #include "bif.h"
// #include "code_ix.h" #include "erl_proc_sig_queue.h" }` and the beam_jit_* receive helpers
// of jit/beam_jit_common.hpp) and jit/x86/process_main.cpp (`copy_out_registers` of
// beam_common.h), OTP-29.1.1: the runtime functions the receive emitters, `i_loop_rec_shared`
// and the schedule-out half of `process_main` call by address. `ErtsMessage *` crosses as an
// address (native code only loads `m[0]` and passes it on); `instr_msg` re-exports them.
// SAFETY: the signature aliases below also check the VM definitions.
unsafe extern "C" {
    /// `int erts_proc_sig_receive_helper(Process *c_p, int fcalls, int neg_o_reds,
    /// ErtsMessage **msgpp, int *get_outp)` (erl_proc_sig_queue.h): reductions used.
    pub safe fn erts_proc_sig_receive_helper(
        c_p: *mut crate::ProcessHeader,
        fcalls: i32,
        neg_o_reds: i32,
        msgpp: *mut u64,
        get_outp: *mut i32,
    ) -> i32;
    /// `ErtsMessage *beam_jit_decode_dist(Process *c_p, ErtsMessage *msgp)`
    /// (beam_jit_common.hpp): the decoded message, or null when it was dropped.
    pub safe fn beam_jit_decode_dist(
        c_p: *mut crate::ProcessHeader,
        msgp: *mut crate::ErtsMessage,
    ) -> *mut crate::ErtsMessage;
    /// `Eterm erts_msgq_recv_marker_insert(Process *c_p)` (erl_proc_sig_queue.h).
    pub safe fn erts_msgq_recv_marker_insert(c_p: *mut crate::ProcessHeader) -> arinsal_term::Term;
    /// `void erts_msgq_recv_marker_bind(Process *c_p, Eterm insert_id, Eterm bind_id)`
    /// (erl_proc_sig_queue.h).
    pub safe fn erts_msgq_recv_marker_bind(
        c_p: *mut crate::ProcessHeader,
        insert_id: arinsal_term::Term,
        bind_id: arinsal_term::Term,
    );
    /// `void erts_msgq_recv_marker_clear(Process *c_p, Eterm id)` (erl_proc_sig_queue.h).
    pub safe fn erts_msgq_recv_marker_clear(c_p: *mut crate::ProcessHeader, id: arinsal_term::Term);
    /// `void erts_msgq_recv_marker_set_save(Process *c_p, Eterm id)` (erl_proc_sig_queue.h).
    pub safe fn erts_msgq_recv_marker_set_save(
        c_p: *mut crate::ProcessHeader,
        id: arinsal_term::Term,
    );
    /// `void erts_msgq_set_save_next(Process *c_p)` (erl_proc_sig_queue.h).
    pub safe fn erts_msgq_set_save_next(c_p: *mut crate::ProcessHeader);
    /// `Sint32 beam_jit_remove_message(Process *c_p, Sint32 FCALLS, Eterm *HTOP, Eterm *E,
    /// Uint32 active_code_ix)` (beam_jit_common.hpp): the remaining reductions.
    pub safe fn beam_jit_remove_message(
        c_p: *mut crate::ProcessHeader,
        fcalls: i32,
        htop: *mut u64,
        e: *mut u64,
        active_code_ix: u32,
    ) -> i32;
    /// `void beam_jit_wait_unlocked(Process *c_p, ErtsCodePtr cp)` (beam_jit_common.hpp).
    pub safe fn beam_jit_wait_unlocked(
        c_p: *mut crate::ProcessHeader,
        cp: arinsal_term::ErtsCodePtr,
    );
    /// `void beam_jit_wait_locked(Process *c_p, ErtsCodePtr cp)` (beam_jit_common.hpp).
    pub safe fn beam_jit_wait_locked(c_p: *mut crate::ProcessHeader, cp: arinsal_term::ErtsCodePtr);
    /// `void beam_jit_take_receive_lock(Process *c_p)` (beam_jit_common.hpp).
    pub safe fn beam_jit_take_receive_lock(c_p: *mut crate::ProcessHeader);
    /// `enum beam_jit_tmo_ret beam_jit_wait_timeout(Process *c_p, Eterm timeout_value,
    /// ErtsCodePtr next)` (beam_jit_common.hpp): `RET_next` 0, `RET_wait` 1, `RET_badarg` 2.
    pub safe fn beam_jit_wait_timeout(
        c_p: *mut crate::ProcessHeader,
        timeout_value: Term,
        next: arinsal_term::ErtsCodePtr,
    ) -> i32;
    /// `void beam_jit_timeout(Process *c_p)` (beam_jit_common.hpp).
    pub safe fn beam_jit_timeout(c_p: *mut crate::ProcessHeader);
    /// `void beam_jit_timeout_locked(Process *c_p)` (beam_jit_common.hpp).
    pub safe fn beam_jit_timeout_locked(c_p: *mut crate::ProcessHeader);
    /// `void copy_out_registers(Process *c_p, Eterm *reg)` (beam_common.h): saves the
    /// `c_p->arity` live X registers into the process before it is scheduled out.
    pub safe fn copy_out_registers(c_p: *mut crate::ProcessHeader, reg: *mut u64);
    /// `void copy_in_registers(Process *c_p, Eterm *reg)` (beam_common.h): loads the saved
    /// argument registers into the scheduler's array after `erts_schedule`.
    pub safe fn copy_in_registers(c_p: *mut crate::ProcessHeader, reg: *mut u64);
    /// `void *erts_psd_get(Process *p, int ix)` (erl_process.h): the process-specific
    /// pointer at `ix`, or null.
    pub safe fn erts_psd_get(c_p: *mut crate::ProcessHeader, ix: i32) -> *mut core::ffi::c_void;
    /// `void check_monitor_long_schedule(Process *c_p, Uint64 start_time, ErtsCodePtr
    /// start_time_i)` (beam_common.h): the long_schedule system monitor test of a slice.
    pub safe fn check_monitor_long_schedule(
        c_p: *mut crate::ProcessHeader,
        start_time: u64,
        start_time_i: usize,
    );
    /// `Uint64 erts_timestamp_millis(void)` (global.h).
    pub safe fn erts_timestamp_millis() -> u64;
    /// `Uint erts_system_monitor_long_schedule` (erl_process.h): the lowest long_schedule
    /// limit, 0 when off.
    pub safe static erts_system_monitor_long_schedule:
        crate::common::beam_jit_common_hpp::ErtsSystemMonitorLongSchedule;
}
const _: fn() -> *const crate::common::beam_jit_common_hpp::ErtsSystemMonitorLongSchedule =
    || &raw const erts_system_monitor_long_schedule;
const _: crate::common::beam_jit_common_hpp::ErtsProcSigReceiveHelperFn =
    erts_proc_sig_receive_helper;
const _: crate::common::beam_jit_common_hpp::BeamJitDecodeDistFn = beam_jit_decode_dist;
const _: crate::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerInsertFn =
    erts_msgq_recv_marker_insert;
const _: crate::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerBindFn = erts_msgq_recv_marker_bind;
const _: crate::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerClearFn =
    erts_msgq_recv_marker_clear;
const _: crate::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerSetSaveFn =
    erts_msgq_recv_marker_set_save;
const _: crate::common::beam_jit_common_hpp::ErtsMsgqSetSaveNextFn = erts_msgq_set_save_next;
const _: crate::common::beam_jit_common_hpp::BeamJitRemoveMessageFn = beam_jit_remove_message;
const _: crate::common::beam_jit_common_hpp::BeamJitWaitUnlockedFn = beam_jit_wait_unlocked;
const _: crate::common::beam_jit_common_hpp::BeamJitWaitLockedFn = beam_jit_wait_locked;
const _: crate::common::beam_jit_common_hpp::BeamJitTakeReceiveLockFn = beam_jit_take_receive_lock;
const _: crate::common::beam_jit_common_hpp::BeamJitWaitTimeoutFn = beam_jit_wait_timeout;
const _: crate::common::beam_jit_common_hpp::BeamJitTimeoutFn = beam_jit_timeout;
const _: crate::common::beam_jit_common_hpp::BeamJitTimeoutLockedFn = beam_jit_timeout_locked;
const _: crate::common::beam_jit_common_hpp::CopyOutRegistersFn = copy_out_registers;
const _: crate::common::beam_jit_common_hpp::CopyInRegistersFn = copy_in_registers;
const _: crate::common::beam_jit_common_hpp::ErtsPsdGetFn = erts_psd_get;
const _: crate::common::beam_jit_common_hpp::CheckMonitorLongScheduleFn =
    check_monitor_long_schedule;
const _: crate::common::beam_jit_common_hpp::ErtsTimestampMillisFn = erts_timestamp_millis;

// Port of erts/emulator/beam/jit/x86/instr_map.cpp runtime call prototypes, OTP-29.1.1.
// SAFETY: the signature aliases below also check the runtime definitions.
unsafe extern "C" {
    /// `Eterm erts_gc_new_map(Process *, Eterm *, Uint, Uint, const Eterm *)`.
    pub safe fn erts_gc_new_map(
        c_p: *mut crate::ProcessHeader,
        reg: *mut Term,
        live: u64,
        n: u64,
        data: *const Term,
    ) -> Term;
    /// `Eterm erts_gc_update_map_assoc(Process *, Eterm *, Uint, Uint, const Eterm *)`.
    pub safe fn erts_gc_update_map_assoc(
        c_p: *mut crate::ProcessHeader,
        reg: *mut Term,
        live: u64,
        n: u64,
        data: *const Term,
    ) -> Term;
    /// `Eterm erts_gc_update_map_exact(Process *, Eterm *, Uint, Uint, const Eterm *)`.
    pub safe fn erts_gc_update_map_exact(
        c_p: *mut crate::ProcessHeader,
        reg: *mut Term,
        live: u64,
        n: u64,
        data: *const Term,
    ) -> Term;
    /// `Eterm get_map_element(Eterm, Eterm)`.
    pub safe fn get_map_element(map: Term, key: Term) -> Term;
    /// `Eterm get_map_element_hash(Eterm, Eterm, erts_ihash_t)`.
    pub safe fn get_map_element_hash(map: Term, key: Term, hash: u64) -> Term;
    /// `Uint beam_jit_get_map_elements(Eterm, Eterm *, Eterm *, Uint, Eterm *)`.
    pub safe fn beam_jit_get_map_elements(
        map: arinsal_term::Term,
        reg: *mut arinsal_term::Term,
        stack: *mut arinsal_term::Term,
        n: u64,
        fs: *mut u64,
    ) -> u64;
    /// `Eterm erts_maps_put(Process *, Eterm, Eterm, Eterm)`.
    pub safe fn erts_maps_put(
        c_p: *mut crate::ProcessHeader,
        key: arinsal_term::Term,
        value: arinsal_term::Term,
        map: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `int erts_maps_update(Process *, Eterm, Eterm, Eterm, Eterm *)`.
    pub safe fn erts_maps_update(
        c_p: *mut crate::ProcessHeader,
        key: arinsal_term::Term,
        value: arinsal_term::Term,
        map: arinsal_term::Term,
        result: *mut arinsal_term::Term,
    ) -> i32;
    /// Beyond erts: `erts_maps_put` for an update proven to own its source
    /// (`map_ownership`), which may write a flatmap source in place.
    pub safe fn erts_maps_put_owned(
        c_p: *mut crate::ProcessHeader,
        key: arinsal_term::Term,
        value: arinsal_term::Term,
        map: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// Beyond erts: `erts_maps_update` for an update proven to own its source.
    pub safe fn erts_maps_update_owned(
        c_p: *mut crate::ProcessHeader,
        key: arinsal_term::Term,
        value: arinsal_term::Term,
        map: arinsal_term::Term,
        result: *mut arinsal_term::Term,
    ) -> i32;
    /// Beyond erts: `erts_gc_update_map_assoc` for an update proven to own its source.
    pub safe fn erts_gc_update_map_assoc_owned(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        live: u64,
        n: u64,
        data: *const arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// Beyond erts: `erts_gc_update_map_exact` for an update proven to own its source.
    pub safe fn erts_gc_update_map_exact_owned(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        live: u64,
        n: u64,
        data: *const arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// Beyond erts: a linear fun's `erts_maps_put` that its token test did not refuse
    /// (docs/runtime/maps-in-place-update.md); `caller` points to the frame offset and lambda.
    pub safe fn erts_maps_put_linear(
        c_p: *mut crate::ProcessHeader,
        key: arinsal_term::Term,
        value: arinsal_term::Term,
        map: arinsal_term::Term,
        caller: *const arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// Beyond erts: a linear fun's `erts_maps_update`; see `erts_maps_put_linear`.
    pub safe fn erts_maps_update_linear(
        c_p: *mut crate::ProcessHeader,
        key: arinsal_term::Term,
        value: arinsal_term::Term,
        map: arinsal_term::Term,
        result: *mut arinsal_term::Term,
        caller: *const arinsal_term::Term,
    ) -> i32;
    /// Beyond erts: a linear fun's `erts_gc_update_map_assoc`, whose update vector is followed
    /// by the caller operands; see `erts_maps_put_linear`.
    pub safe fn erts_gc_update_map_assoc_linear(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        live: u64,
        n: u64,
        data: *const arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// Beyond erts: a linear fun's `erts_gc_update_map_exact`; see
    /// `erts_gc_update_map_assoc_linear`.
    pub safe fn erts_gc_update_map_exact_linear(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        live: u64,
        n: u64,
        data: *const arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// Beyond erts: a linear fun's `maps_put_3`, the BIF of `call_maps_put_linear`; see
    /// `LinearBif`.
    pub safe fn maps_put_3_linear(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        i: arinsal_term::ErtsCodePtr,
        bif: usize,
        caller: *const arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// Beyond erts: a linear fun's `maps_update_3`; see `maps_put_3_linear`.
    pub safe fn maps_update_3_linear(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        i: arinsal_term::ErtsCodePtr,
        bif: usize,
        caller: *const arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// Beyond erts: `maps_put_3` for a `call_light_bif` proven to own its map argument.
    pub safe fn maps_put_3_owned(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        i: arinsal_term::ErtsCodePtr,
    ) -> arinsal_term::Term;
    /// Beyond erts: `maps_update_3` for a `call_light_bif` proven to own its map argument.
    pub safe fn maps_update_3_owned(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        i: arinsal_term::ErtsCodePtr,
    ) -> arinsal_term::Term;
}
const _: crate::common::beam_jit_common_hpp::ErtsGcNewMapFn = erts_gc_new_map;
const _: crate::common::beam_jit_common_hpp::ErtsGcUpdateMapAssocFn = erts_gc_update_map_assoc;
const _: crate::common::beam_jit_common_hpp::ErtsGcUpdateMapExactFn = erts_gc_update_map_exact;
const _: crate::common::beam_jit_common_hpp::GetMapElementFn = get_map_element;
const _: crate::common::beam_jit_common_hpp::GetMapElementHashFn = get_map_element_hash;
const _: crate::common::beam_jit_common_hpp::BeamJitGetMapElementsFn = beam_jit_get_map_elements;
const _: crate::common::beam_jit_common_hpp::ErtsMapsPutFn = erts_maps_put;
const _: crate::common::beam_jit_common_hpp::ErtsMapsUpdateFn = erts_maps_update;
const _: crate::common::beam_jit_common_hpp::ErtsMapsPutFn = erts_maps_put_owned;
const _: crate::common::beam_jit_common_hpp::ErtsMapsUpdateFn = erts_maps_update_owned;
const _: crate::common::beam_jit_common_hpp::ErtsGcUpdateMapAssocFn =
    erts_gc_update_map_assoc_owned;
const _: crate::common::beam_jit_common_hpp::ErtsGcUpdateMapExactFn =
    erts_gc_update_map_exact_owned;
const _: crate::common::beam_jit_common_hpp::ErtsMapsPutLinearFn = erts_maps_put_linear;
const _: crate::common::beam_jit_common_hpp::ErtsMapsUpdateLinearFn = erts_maps_update_linear;
const _: crate::common::beam_jit_common_hpp::ErtsGcUpdateMapAssocFn =
    erts_gc_update_map_assoc_linear;
const _: crate::common::beam_jit_common_hpp::ErtsGcUpdateMapExactFn =
    erts_gc_update_map_exact_linear;
const _: crate::common::beam_jit_common_hpp::LinearBif = maps_put_3_linear;
const _: crate::common::beam_jit_common_hpp::LinearBif = maps_update_3_linear;
const _: arinsal_spec::erl_bif_table::Bif = maps_put_3_owned;
const _: arinsal_spec::erl_bif_table::Bif = maps_update_3_owned;

// Port of erts/emulator/beam/jit/x86/beam_asm_module.cpp:299-317, OTP-29.1.1.
// SAFETY: the two signature aliases check these declarations against the VM definitions.
unsafe extern "C" {
    /// `const Export *erts_line_breakpoint_hit__prepare_call(Process *c_p, ErtsCodePtr pc,
    /// Uint live, Eterm *regs, UWord *stk)` (beam_bp.h).
    #[link_name = "erts_line_breakpoint_hit__prepare_call"]
    fn line_breakpoint_hit_prepare_call(
        header: *mut crate::ProcessHeader,
        pc: u64,
        live: u64,
        registers: *mut u64,
        stack: *mut u64,
    ) -> u64;

    /// `Uint erts_line_breakpoint_hit__cleanup(Eterm *regs, UWord *stk)` (beam_bp.h).
    #[link_name = "erts_line_breakpoint_hit__cleanup"]
    fn line_breakpoint_hit_cleanup(registers: *mut u64, stack: *mut u64) -> u64;
}
const _: crate::common::beam_jit_common_hpp::ErtsLineBreakpointHitPrepareCallFn =
    line_breakpoint_hit_prepare_call;
const _: crate::common::beam_jit_common_hpp::ErtsLineBreakpointHitCleanupFn =
    line_breakpoint_hit_cleanup;

pub(crate) fn line_breakpoint_prepare() -> usize {
    line_breakpoint_hit_prepare_call as *const () as usize
}

pub(crate) fn line_breakpoint_cleanup() -> usize {
    line_breakpoint_hit_cleanup as *const () as usize
}
