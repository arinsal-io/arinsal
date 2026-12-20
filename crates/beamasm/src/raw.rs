//! Port of the runtime ABIs in `erts/emulator/beam/erl_bits.c`, `beam_jit_bs.cpp`,
//! `beam_jit_common.cpp`, and the ARM `instr_*.cpp` / `process_main.cpp` sources.
//! Raw declarations used by AArch64 BeamAsm.

use arinsal_term::Term;

/// `erts_atomic32_t the_active_code_index` (code_ix.c).
pub use arinsal_term::code_ix::the_active_code_index;

/// ABI of `build_stacktrace` in beam_common.c.
pub type BuildStacktraceHook = crate::common::beam_jit_common_hpp::BuildStacktraceFn;

/// ABI of `big_to_double` in big.c.
pub type BigToFloat = crate::common::beam_jit_common_hpp::BigToDoubleFn;

/// Code address of an erts runtime symbol for BeamAsm `runtime_call`.
///
/// `f` is an `extern "C"` function item coerced to `*const ()` at the call site. This does
/// not call the function; generated code calls the C symbol.
#[inline(always)]
pub fn addr(f: *const ()) -> usize {
    f as usize
}

// Port of erts/emulator/beam/jit/beam_jit_common.cpp:679-704, OTP-29.1.1.
unsafe extern "C" {
    /// `beam_jit_load_nif(Process *, ErtsCodePtr, Eterm *)`.
    pub safe fn beam_jit_load_nif(
        c_p: *mut crate::ProcessHeader,
        instruction: usize,
        registers: *mut Term,
    ) -> crate::common::beam_jit_common_hpp::BeamJitNifLoadRet;
}
const _: crate::common::beam_jit_common_hpp::BeamJitLoadNifFn = beam_jit_load_nif;

// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:985-1008 (get_on_load_address), OTP-29.1.1.
// The VM exports this static erts helper's C symbol to generated code, as on x86.
unsafe extern "C" {
    /// `ErtsCodePtr get_on_load_address(Process *, Eterm)`: the module's on_load code, or
    /// null with `freason` BADARG.
    pub safe fn get_on_load_address(c_p: *mut crate::ProcessHeader, module: Term) -> usize;
}
const _: crate::common::beam_jit_common_hpp::GetOnLoadAddressFn = get_on_load_address;

// Port of erts/emulator/beam/jit/arm/instr_common.cpp and instr_guard_bifs.cpp (`extern "C"
// { #include "erl_bif_op.h" #include "erl_map.h" }`), OTP-29.1.1: the runtime functions
// the guard emitters call by address (`runtime_call`). The VM defines them with these erts
// names and C signatures, the same symbols the x86 backend links (x86/rt.rs).
unsafe extern "C" {
    /// `Eterm erl_is_function(Process *p, Eterm term, Eterm arity)` (erl_bif_op.h).
    pub safe fn erl_is_function(
        c_p: *mut crate::ProcessHeader,
        term: arinsal_term::Term,
        arity: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm get_map_element(Eterm map, Eterm key)` (beam_common.h): the value, or
    /// THE_NON_VALUE.
    pub safe fn get_map_element(map: Term, key: Term) -> Term;
    /// `Eterm get_map_element_hash(Eterm map, Eterm key, erts_ihash_t hx)` (beam_common.h).
    pub safe fn get_map_element_hash(map: Term, key: Term, hash: u64) -> Term;
    /// `const Export *apply(Process *p, Eterm *reg, ErtsCodePtr I, Uint flags)`
    /// (beam_common.h); the export address, or null after setting the process exception.
    pub safe fn apply(
        c_p: *mut crate::ProcessHeader,
        reg: *mut u64,
        i: u64,
        flags: u64,
    ) -> Option<&'static arinsal_term::ExportEntry>;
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
}
const _: crate::common::beam_jit_common_hpp::ErlIsFunctionFn = erl_is_function;
const _: crate::common::beam_jit_common_hpp::GetMapElementFn = get_map_element;
const _: crate::common::beam_jit_common_hpp::GetMapElementHashFn = get_map_element_hash;
const _: crate::common::beam_jit_common_hpp::ApplyFn = apply;
const _: crate::common::beam_jit_common_hpp::FixedApplyFn = fixed_apply;

// Port of erts/emulator/beam/jit/arm/instr_bif.cpp (emit_i_length_common:
// `runtime_call<..., erts_trapping_length_1>`), OTP-29.1.1.
unsafe extern "C" {
    /// `Eterm erts_trapping_length_1(Process *p, Eterm *args)` (erl_bif_guard.c): the length,
    /// or THE_NON_VALUE with `freason` TRAP (state updated in `args`) or an error.
    pub safe fn erts_trapping_length_1(
        c_p: *mut crate::ProcessHeader,
        args: *mut arinsal_term::Term,
    ) -> arinsal_term::Term;
}
const _: crate::common::beam_jit_common_hpp::ErtsTrappingLength1Fn = erts_trapping_length_1;

// Port of erts/emulator/beam/jit/arm/instr_trace.cpp (emit_i_hibernate:
// `runtime_call<void (*)(Process *, Eterm *, int), erts_hibernate>`), OTP-29.1.1.
unsafe extern "C" {
    /// `void erts_hibernate(Process *c_p, Eterm *reg, int arity)` (beam_common.c).
    pub safe fn erts_hibernate(c_p: *mut crate::ProcessHeader, registers: *mut u64, arity: i32);
}
const _: crate::common::beam_jit_common_hpp::ErtsHibernateFn = erts_hibernate;

// Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_normal_exit, emit_continue_exit:
// `runtime_call<..., erts_do_exit_process>`, `erts_continue_exit_process`), OTP-29.1.1.
unsafe extern "C" {
    /// `void erts_do_exit_process(Process *p, Eterm reason)` (erl_process.c).
    pub safe fn erts_do_exit_process(c_p: *mut crate::ProcessHeader, reason: Term);
    /// `void erts_continue_exit_process(Process *p)` (erl_process.c).
    pub safe fn erts_continue_exit_process(c_p: *mut crate::ProcessHeader);
}
const _: crate::common::beam_jit_common_hpp::ErtsDoExitProcessFn = erts_do_exit_process;
const _: crate::common::beam_jit_common_hpp::ErtsContinueExitProcessFn = erts_continue_exit_process;

// Port of erts/emulator/beam/jit/arm/instr_trace.cpp (emit_return_trace,
// emit_i_call_trace_return, emit_i_return_to_trace runtime calls), OTP-29.1.1.
unsafe extern "C" {
    /// `void erts_trace_return(Process *, ErtsCodeMFA *, Eterm, ErtsTracer, Eterm)`
    /// (erl_trace.c).
    pub safe fn erts_trace_return(
        c_p: *mut crate::ProcessHeader,
        mfa: *mut arinsal_term::ErtsCodeMfa,
        value: Term,
        tracer: Term,
        session_id: Term,
    );
    /// `void erts_call_trace_return(Process *, const ErtsCodeInfo *, Eterm, Eterm)`
    /// (beam_bp.c).
    pub safe fn erts_call_trace_return(
        c_p: *mut crate::ProcessHeader,
        prev_info: *const core::ffi::c_void,
        bp_flags: Term,
        session_id: Term,
    );
    /// `void beam_jit_return_to_trace(Process *, Eterm, Eterm *)` (beam_jit_common.cpp).
    pub safe fn beam_jit_return_to_trace(
        c_p: *mut crate::ProcessHeader,
        session_id: Term,
        frame: *mut u64,
    );
}
const _: crate::common::beam_jit_common_hpp::ErtsTraceReturnFn = erts_trace_return;
const _: crate::common::beam_jit_common_hpp::ErtsCallTraceReturnFn = erts_call_trace_return;
const _: crate::common::beam_jit_common_hpp::BeamJitReturnToTraceFn = beam_jit_return_to_trace;

// Port of erts/emulator/beam/jit/arm/instr_bif.cpp (emit_i_bif_body_shared:
// `runtime_call<ErtsCodeMFA *(*)(void *), ubif2mfa>`), OTP-29.1.1.
unsafe extern "C" {
    /// `ErtsCodeMFA *ubif2mfa(void *uf)` (beam_common.c): the MFA of a `bif.tab` ubif.
    pub safe fn ubif2mfa(function: *const core::ffi::c_void) -> *const arinsal_term::ErtsCodeMfa;
}
const _: crate::common::beam_jit_common_hpp::Ubif2mfaFn = ubif2mfa;

// Port of erts/emulator/beam/jit/arm/instr_arith.cpp (`runtime_call<..., erts_mixed_plus>` and
// the other erl_arith.c entries), OTP-29.1.1: the arithmetic runtime functions the emitters and
// global fragments call by address. Each returns THE_NON_VALUE (or 0) on failure with the
// exception in `c_p->freason`; the VM defines them in erl_arith.rs, the symbols x86 links.
unsafe extern "C" {
    /// `Eterm erts_mixed_plus(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_mixed_plus(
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
    /// `Eterm erts_mixed_times(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_mixed_times(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_mixed_div(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_mixed_div(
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
        pp: *mut arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `int erts_int_div_rem(Process *p, Eterm arg1, Eterm arg2, Eterm *q, Eterm *r)`.
    pub safe fn erts_int_div_rem(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
        q: *mut arinsal_term::Term,
        r: *mut arinsal_term::Term,
    ) -> i32;
    /// `Eterm erts_unary_minus(Process *p, Eterm arg1)`.
    pub safe fn erts_unary_minus(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_band(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_band(
        c_p: *mut crate::ProcessHeader,
        arg1: arinsal_term::Term,
        arg2: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bor(Process *p, Eterm arg1, Eterm arg2)`.
    pub safe fn erts_bor(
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
    /// `Eterm erts_bnot(Process *p, Eterm arg)`.
    pub safe fn erts_bnot(
        c_p: *mut crate::ProcessHeader,
        arg: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm beam_jit_int128_to_big(Process *p, Uint sign, Uint low, Uint high)`
    /// (beam_jit_common.cpp).
    pub safe fn beam_jit_int128_to_big(
        c_p: *mut crate::ProcessHeader,
        sign: u64,
        low: u64,
        high: u64,
    ) -> arinsal_term::Term;
}
const _: crate::common::beam_jit_common_hpp::ErtsMixedPlusFn = erts_mixed_plus;
const _: crate::common::beam_jit_common_hpp::ErtsMixedMinusFn = erts_mixed_minus;
const _: crate::common::beam_jit_common_hpp::ErtsMixedTimesFn = erts_mixed_times;
const _: crate::common::beam_jit_common_hpp::ErtsMixedDivFn = erts_mixed_div;
const _: crate::common::beam_jit_common_hpp::ErtsMulAddFn = erts_mul_add;
const _: crate::common::beam_jit_common_hpp::ErtsIntDivRemFn = erts_int_div_rem;
const _: crate::common::beam_jit_common_hpp::ErtsUnaryMinusFn = erts_unary_minus;
const _: crate::common::beam_jit_common_hpp::ErtsBandFn = erts_band;
const _: crate::common::beam_jit_common_hpp::ErtsBorFn = erts_bor;
const _: crate::common::beam_jit_common_hpp::ErtsBxorFn = erts_bxor;
const _: crate::common::beam_jit_common_hpp::ErtsBslFn = erts_bsl;
const _: crate::common::beam_jit_common_hpp::ErtsBsrFn = erts_bsr;
const _: crate::common::beam_jit_common_hpp::ErtsBnotFn = erts_bnot;
const _: crate::common::beam_jit_common_hpp::BeamJitInt128ToBigFn = beam_jit_int128_to_big;

// Port of erts/emulator/beam/jit/arm/instr_bs.cpp runtime_call targets and their
// erl_bits.c / beam_jit_common.cpp declarations, OTP-29.1.1. The VM defines these Rust ports
// with the original runtime names and argument order.
unsafe extern "C" {
    /// `ErlSubBits *erts_bs_start_match_3(Process *, Eterm)`.
    pub safe fn erts_bs_start_match_3(
        c_p: *mut crate::ProcessHeader,
        value: arinsal_term::Term,
    ) -> *mut u64;
    /// `Eterm erts_bs_get_integer_2(Process *, Uint, unsigned, ErlSubBits *)`.
    pub safe fn erts_bs_get_integer_2(
        c_p: *mut crate::ProcessHeader,
        num_bits: u64,
        flags: u32,
        sub_bits: *mut u64,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bs_get_binary_2(Process *, Uint, ErlSubBits *)`.
    pub safe fn erts_bs_get_binary_2(
        c_p: *mut crate::ProcessHeader,
        num_bits: u64,
        sub_bits: *mut u64,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bs_get_float_2(Process *, Uint, unsigned, ErlSubBits *)`.
    pub safe fn erts_bs_get_float_2(
        c_p: *mut crate::ProcessHeader,
        num_bits: u64,
        flags: u32,
        sub_bits: *mut u64,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bs_get_utf8(ErlSubBits *)`.
    pub safe fn erts_bs_get_utf8(sub_bits: *mut u64) -> arinsal_term::Term;
    /// `Eterm erts_bs_get_utf16(ErlSubBits *, Uint)`.
    pub safe fn erts_bs_get_utf16(sub_bits: *mut u64, flags: u64) -> arinsal_term::Term;
    /// `Eterm erts_build_sub_bitstring(Eterm **, Eterm, const BinRef *, const byte *, Uint, Uint)`.
    pub safe fn erts_build_sub_bitstring(
        hp: *mut *mut u64,
        br_flags: u64,
        br: *const u64,
        base: *const u8,
        offset: u64,
        size: u64,
    ) -> arinsal_term::Term;
    /// `int erts_cmp_bits(const byte *, Uint, const byte *, Uint, Uint)`.
    pub safe fn erts_cmp_bits(
        a: *const u8,
        a_offset: u64,
        b: *const u8,
        b_offset: u64,
        size: u64,
    ) -> i32;
    /// `Eterm beam_jit_bs_get_integer(Process *, Eterm *, Eterm, Uint, Uint, Uint)`.
    pub safe fn beam_jit_bs_get_integer(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        context: arinsal_term::Term,
        flags: u64,
        size: u64,
        live: u64,
    ) -> arinsal_term::Term;
    /// `Eterm beam_jit_bs_init_bits(Process *, Eterm *, ErlBitsState *, Uint, Uint, unsigned)`.
    pub safe fn beam_jit_bs_init_bits(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        ebs: *mut u64,
        num_bits: u64,
        alloc: u64,
        live: u32,
    ) -> arinsal_term::Term;
    /// `void beam_jit_bs_construct_fail_info(Process *, Uint, Eterm, Eterm)`.
    pub safe fn beam_jit_bs_construct_fail_info(
        c_p: *mut crate::ProcessHeader,
        packed_error_info: u64,
        arg3: arinsal_term::Term,
        arg1: arinsal_term::Term,
    );
    /// `Sint beam_jit_bs_bit_size(Eterm)`; `-1` means the term is not a bitstring.
    pub safe fn beam_jit_bs_bit_size(term: arinsal_term::Term) -> i64;
    /// `Eterm erts_bs_append_checked(Process *, Eterm *, Uint, Uint, Uint, Uint)`.
    pub safe fn erts_bs_append_checked(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        live: u64,
        build_size_in_bits: u64,
        extra_words: u64,
        unit: u64,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bs_private_append_checked(ErlBitsState *, Process *, Eterm, Uint)`.
    pub safe fn erts_bs_private_append_checked(
        ebs: *mut u64,
        c_p: *mut crate::ProcessHeader,
        bin: arinsal_term::Term,
        extra_bits: u64,
    ) -> arinsal_term::Term;
    /// `Eterm erts_bs_init_writable(Process *, Eterm)`.
    pub safe fn erts_bs_init_writable(
        c_p: *mut crate::ProcessHeader,
        size: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `int erts_bs_put_integer_be(ErlBitsState *, Eterm, Uint)`.
    pub safe fn erts_bs_put_integer_be(
        ebs: *mut u64,
        value: arinsal_term::Term,
        num_bits: u64,
    ) -> i32;
    /// `int erts_bs_put_integer_le(ErlBitsState *, Eterm, Uint)`.
    pub safe fn erts_bs_put_integer_le(
        ebs: *mut u64,
        value: arinsal_term::Term,
        num_bits: u64,
    ) -> i32;
    /// `int erts_bs_put_binary(ErlBitsState *, Process *, Eterm, Uint)`.
    pub safe fn erts_bs_put_binary(
        ebs: *mut u64,
        c_p: *mut crate::ProcessHeader,
        value: arinsal_term::Term,
        num_bits: u64,
    ) -> i32;
    /// `int erts_bs_put_binary_all(ErlBitsState *, Process *, Eterm, Uint)`.
    pub safe fn erts_bs_put_binary_all(
        ebs: *mut u64,
        c_p: *mut crate::ProcessHeader,
        value: arinsal_term::Term,
        unit: u64,
    ) -> i32;
    /// `void beam_jit_bs_put_binary_all(ErlBitsState *, Process *, Eterm)`.
    pub safe fn beam_jit_bs_put_binary_all(
        ebs: *mut u64,
        c_p: *mut crate::ProcessHeader,
        value: arinsal_term::Term,
    );
    /// `Eterm erts_bs_put_float(ErlBitsState *, Process *, Eterm, Uint, int)`.
    pub safe fn erts_bs_put_float(
        ebs: *mut u64,
        c_p: *mut crate::ProcessHeader,
        value: arinsal_term::Term,
        num_bits: u64,
        flags: i32,
    ) -> arinsal_term::Term;
    /// `int erts_bs_put_utf16(ErlBitsState *, Eterm, Uint)`.
    pub safe fn erts_bs_put_utf16(ebs: *mut u64, value: arinsal_term::Term, flags: u64) -> i32;
    /// `void erts_bs_put_string(ErlBitsState *, byte *, Uint)`.
    pub safe fn erts_bs_put_string(ebs: *mut u64, source: *const u8, num_bytes: u64);
}
const _: crate::common::beam_jit_common_hpp::ErtsBsStartMatch3Fn = erts_bs_start_match_3;
const _: crate::common::beam_jit_common_hpp::ErtsBsGetInteger2Fn = erts_bs_get_integer_2;
const _: crate::common::beam_jit_common_hpp::ErtsBsGetBinary2Fn = erts_bs_get_binary_2;
const _: crate::common::beam_jit_common_hpp::ErtsBsGetFloat2Fn = erts_bs_get_float_2;
const _: crate::common::beam_jit_common_hpp::ErtsBsGetUtf8Fn = erts_bs_get_utf8;
const _: crate::common::beam_jit_common_hpp::ErtsBsGetUtf16Fn = erts_bs_get_utf16;
const _: crate::common::beam_jit_common_hpp::ErtsBuildSubBitstringFn = erts_build_sub_bitstring;
const _: crate::common::beam_jit_common_hpp::ErtsCmpBitsFn = erts_cmp_bits;
const _: crate::common::beam_jit_common_hpp::BeamJitBsGetIntegerFn = beam_jit_bs_get_integer;
const _: crate::common::beam_jit_common_hpp::BeamJitBsInitBitsFn = beam_jit_bs_init_bits;
const _: crate::common::beam_jit_common_hpp::BeamJitBsConstructFailInfoFn =
    beam_jit_bs_construct_fail_info;
const _: crate::common::beam_jit_common_hpp::BeamJitBsBitSizeFn = beam_jit_bs_bit_size;
const _: crate::common::beam_jit_common_hpp::ErtsBsAppendCheckedFn = erts_bs_append_checked;
const _: crate::common::beam_jit_common_hpp::ErtsBsPrivateAppendCheckedFn =
    erts_bs_private_append_checked;
const _: crate::common::beam_jit_common_hpp::ErtsBsInitWritableFn = erts_bs_init_writable;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutIntegerBeFn = erts_bs_put_integer_be;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutIntegerLeFn = erts_bs_put_integer_le;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutBinaryFn = erts_bs_put_binary;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutBinaryAllFn = erts_bs_put_binary_all;
const _: crate::common::beam_jit_common_hpp::BeamJitBsPutBinaryAllFn = beam_jit_bs_put_binary_all;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutFloatFn = erts_bs_put_float;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutUtf16Fn = erts_bs_put_utf16;
const _: crate::common::beam_jit_common_hpp::ErtsBsPutStringFn = erts_bs_put_string;

// Port of erts/emulator/beam/jit/arm/instr_map.cpp runtime call prototypes, OTP-29.1.1: the map
// runtime functions the map emitters and global fragments call by address (beam_common.c,
// erl_map.c, beam_jit_common.cpp); the VM defines the symbols x86 links.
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

// Port of erts/emulator/beam/jit/arm/instr_records.cpp runtime call prototypes, OTP-29.1.1: the
// erl_record.c functions the record emitters call by address; the VM defines the symbols x86
// links. Each returns THE_NON_VALUE (or false) on failure with the exception in `c_p->freason`.
unsafe extern "C" {
    /// `bool erl_get_record_elements(Process *, Eterm *, Eterm, Uint, const Eterm *)`.
    pub safe fn erl_get_record_elements(
        c_p: *mut crate::ProcessHeader,
        reg: *mut Term,
        source: Term,
        count: usize,
        elements: *const Term,
    ) -> bool;
    /// `Eterm erl_create_local_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
    pub safe fn erl_create_local_native_record(
        c_p: *mut crate::ProcessHeader,
        reg: *mut Term,
        definition: Term,
        live: usize,
        count: usize,
        elements: *const Term,
    ) -> Term;
    /// `Eterm erl_create_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
    pub safe fn erl_create_native_record(
        c_p: *mut crate::ProcessHeader,
        reg: *mut Term,
        definition_id: Term,
        live: usize,
        count: usize,
        elements: *const Term,
    ) -> Term;
    /// `Eterm erl_update_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
    pub safe fn erl_update_native_record(
        c_p: *mut crate::ProcessHeader,
        reg: *mut Term,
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
}
const _: crate::common::beam_jit_common_hpp::ErlGetRecordElementsFn = erl_get_record_elements;
const _: crate::common::beam_jit_common_hpp::ErlCreateLocalNativeRecordFn =
    erl_create_local_native_record;
const _: crate::common::beam_jit_common_hpp::ErlCreateNativeRecordFn = erl_create_native_record;
const _: crate::common::beam_jit_common_hpp::ErlUpdateNativeRecordFn = erl_update_native_record;
const _: crate::common::beam_jit_common_hpp::ErlGetLocalRecordFieldFn = erl_get_local_record_field;
const _: crate::common::beam_jit_common_hpp::ErlGetRecordFieldFn = erl_get_record_field;

// Port of erts/emulator/beam/jit/arm/instr_msg.cpp (`runtime_call` of erl_proc_sig_queue.h
// and beam_jit_common.hpp), OTP-29.1.1: the receive instructions call these runtime functions
// by address. The VM defines them with these erts names, the symbols x86 (x86/rt.rs) links.
unsafe extern "C" {
    /// `Eterm erts_msgq_recv_marker_insert(Process *c_p)` (erl_proc_sig_queue.h).
    pub safe fn erts_msgq_recv_marker_insert(c_p: *mut crate::ProcessHeader) -> arinsal_term::Term;
    /// `void erts_msgq_recv_marker_bind(Process *c_p, Eterm insert_id, Eterm bind_id)`.
    pub safe fn erts_msgq_recv_marker_bind(
        c_p: *mut crate::ProcessHeader,
        insert_id: arinsal_term::Term,
        bind_id: arinsal_term::Term,
    );
    /// `void erts_msgq_recv_marker_clear(Process *c_p, Eterm id)`.
    pub safe fn erts_msgq_recv_marker_clear(c_p: *mut crate::ProcessHeader, id: arinsal_term::Term);
    /// `void erts_msgq_recv_marker_set_save(Process *c_p, Eterm id)`.
    pub safe fn erts_msgq_recv_marker_set_save(
        c_p: *mut crate::ProcessHeader,
        id: arinsal_term::Term,
    );
    /// `void erts_msgq_set_save_next(Process *c_p)`.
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
    /// `void beam_jit_take_receive_lock(Process *c_p)` (beam_jit_common.hpp).
    pub safe fn beam_jit_take_receive_lock(c_p: *mut crate::ProcessHeader);
    /// `enum beam_jit_tmo_ret beam_jit_wait_timeout(Process *c_p, Eterm timeout_value,
    /// ErtsCodePtr next)`: `RET_next` 0, `RET_wait` 1, `RET_badarg` 2.
    pub safe fn beam_jit_wait_timeout(
        c_p: *mut crate::ProcessHeader,
        timeout_value: Term,
        next: arinsal_term::ErtsCodePtr,
    ) -> i32;
    /// `void beam_jit_timeout(Process *c_p)` (beam_jit_common.hpp).
    pub safe fn beam_jit_timeout(c_p: *mut crate::ProcessHeader);
    /// `void beam_jit_timeout_locked(Process *c_p)` (beam_jit_common.hpp).
    pub safe fn beam_jit_timeout_locked(c_p: *mut crate::ProcessHeader);
    /// `int erts_proc_sig_receive_helper(Process *c_p, int fcalls, int neg_o_reds,
    /// ErtsMessage **msgpp, int *get_outp)` (erl_proc_sig_queue.h): the reductions consumed.
    pub safe fn erts_proc_sig_receive_helper(
        c_p: *mut crate::ProcessHeader,
        fcalls: i32,
        neg_o_reds: i32,
        msgpp: *mut u64,
        get_outp: *mut i32,
    ) -> i32;
    /// `ErtsMessage *beam_jit_decode_dist(Process *c_p, ErtsMessage *msgp)`: the decoded
    /// message, or null when it was corrupt and removed.
    pub safe fn beam_jit_decode_dist(
        c_p: *mut crate::ProcessHeader,
        msgp: *mut crate::ErtsMessage,
    ) -> *mut crate::ErtsMessage;
    /// `void beam_jit_wait_unlocked(Process *c_p, ErtsCodePtr cp)` (beam_jit_common.hpp).
    pub safe fn beam_jit_wait_unlocked(
        c_p: *mut crate::ProcessHeader,
        cp: arinsal_term::ErtsCodePtr,
    );
    /// `void beam_jit_wait_locked(Process *c_p, ErtsCodePtr cp)` (beam_jit_common.hpp).
    pub safe fn beam_jit_wait_locked(c_p: *mut crate::ProcessHeader, cp: arinsal_term::ErtsCodePtr);
}
const _: crate::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerInsertFn =
    erts_msgq_recv_marker_insert;
const _: crate::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerBindFn = erts_msgq_recv_marker_bind;
const _: crate::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerClearFn =
    erts_msgq_recv_marker_clear;
const _: crate::common::beam_jit_common_hpp::ErtsMsgqRecvMarkerSetSaveFn =
    erts_msgq_recv_marker_set_save;
const _: crate::common::beam_jit_common_hpp::ErtsMsgqSetSaveNextFn = erts_msgq_set_save_next;
const _: crate::common::beam_jit_common_hpp::BeamJitRemoveMessageFn = beam_jit_remove_message;
const _: crate::common::beam_jit_common_hpp::BeamJitTakeReceiveLockFn = beam_jit_take_receive_lock;
const _: crate::common::beam_jit_common_hpp::BeamJitWaitTimeoutFn = beam_jit_wait_timeout;
const _: crate::common::beam_jit_common_hpp::BeamJitTimeoutFn = beam_jit_timeout;
const _: crate::common::beam_jit_common_hpp::BeamJitTimeoutLockedFn = beam_jit_timeout_locked;
const _: crate::common::beam_jit_common_hpp::ErtsProcSigReceiveHelperFn =
    erts_proc_sig_receive_helper;
const _: crate::common::beam_jit_common_hpp::BeamJitDecodeDistFn = beam_jit_decode_dist;
const _: crate::common::beam_jit_common_hpp::BeamJitWaitUnlockedFn = beam_jit_wait_unlocked;
const _: crate::common::beam_jit_common_hpp::BeamJitWaitLockedFn = beam_jit_wait_locked;

// Port of erts/emulator/beam/jit/arm/instr_fun.cpp (`runtime_call` of beam_jit_common.hpp in
// emit_unloaded_fun and emit_handle_call_fun_error), OTP-29.1.1. The VM defines them in
// beam_jit_common.rs, the symbols x86 (x86/rt.rs) links.
unsafe extern "C" {
    /// `const Export *beam_jit_handle_unloaded_fun(Process *c_p, Eterm *reg, int arity,
    /// Eterm fun_thing, ErtsCodeIndex code_ix)`. `Export` crosses as an address.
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

// Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:28-32 (`extern "C" { #include
// "bif.h" #include "beam_common.h" }`) and erl_gc.h, OTP-29.1.1: the runtime functions the
// raise, garbage-collection and comparison fragments `runtime_call`. The VM defines them in
// beam_common.rs, erl_gc.rs, utils.rs and native_hooks.rs, the symbols x86 (x86/rt.rs) links.
unsafe extern "C" {
    /// `ErtsCodePtr handle_error(Process *c_p, ErtsCodePtr pc, Eterm *reg,
    /// const ErtsCodeMFA *bif_mfa)` (beam_common.h): the handler to continue at, or null.
    pub safe fn handle_error(
        c_p: *mut crate::ProcessHeader,
        pc: usize,
        reg: *mut u64,
        bif_mfa: *const arinsal_term::ErtsCodeMfa,
    ) -> usize;
    /// `void erts_sanitize_freason(Process *c_p, Eterm exc)` (beam_common.h).
    pub safe fn erts_sanitize_freason(c_p: *mut crate::ProcessHeader, exc: Term);
    /// `void save_calls(Process *p, const Export *)` (erl_trace.h), called by
    /// `dispatch_save_calls_export`. `Export` crosses as an address.
    pub safe fn save_calls(c_p: *mut crate::ProcessHeader, export: usize);
    /// `int erts_garbage_collect_nobump(Process *p, Uint need, Eterm *objv, int nobj,
    /// int fcalls)` (erl_gc.h): reductions spent. A byte-test binary defines its own
    /// collector under this name.
    pub safe fn erts_garbage_collect_nobump(
        c_p: *mut crate::ProcessHeader,
        need: usize,
        objv: *mut u64,
        nobj: i32,
        fcalls: i32,
    ) -> i32;
    /// `int eq(Eterm, Eterm)` (utils.c): non-zero when the terms are exactly equal, called by
    /// `bif_is_eq_exact_shared`, `bif_is_ne_exact_shared` and the general path of
    /// `is_eq_exact` / `is_ne_exact`. A byte-test binary defines its own under this name.
    pub safe fn eq(a: arinsal_term::Term, b: arinsal_term::Term) -> i32;
    /// `int erts_cmp_atoms(Eterm, Eterm)` (erl_utils.h), called by `arith_compare_shared`.
    pub safe fn erts_cmp_atoms(a: arinsal_term::Term, b: arinsal_term::Term) -> i32;
    /// `Sint erts_cmp_compound(Eterm, Eterm, int exact, int eq_only)` (utils.c), called by
    /// `arith_compare_shared`.
    pub safe fn erts_cmp_compound(
        a: arinsal_term::Term,
        b: arinsal_term::Term,
        exact: i32,
        eq_only: i32,
    ) -> isize;
}
const _: crate::common::beam_jit_common_hpp::HandleErrorFn = handle_error;
const _: crate::common::beam_jit_common_hpp::ErtsSanitizeFreasonFn = erts_sanitize_freason;
const _: crate::common::beam_jit_common_hpp::SaveCallsFn = save_calls;
const _: crate::common::beam_jit_common_hpp::ErtsGarbageCollectNobumpFn =
    erts_garbage_collect_nobump;
const _: crate::common::beam_jit_common_hpp::EqFn = eq;
const _: crate::common::beam_jit_common_hpp::ErtsCmpAtomsFn = erts_cmp_atoms;
const _: crate::common::beam_jit_common_hpp::ErtsCmpCompoundFn = erts_cmp_compound;

// Port of erts/emulator/beam/jit/arm/instr_bif.cpp, instr_call.cpp, beam_asm_global.cpp and
// beam_asm_module.cpp (the `runtime_call<..., fn>()` targets of the dispatch, breakpoint and
// catch fragments), erl_gc.h, beam_common.h, beam_bp.h and erl_nfunc_sched.h, OTP-29.1.1. The
// VM defines them in raw/gc_ffi.rs, beam_common.rs, beam_jit_common.rs, natives/nif.rs,
// trace_bp.rs and raw/line_breakpoint.rs. `ErtsCodeInfo` and `Export` cross as addresses.
unsafe extern "C" {
    /// `Eterm erts_gc_after_bif_call_lhf(Process *p, ErlHeapFragment *live_hf_end,
    /// Eterm result, Eterm *regs, Uint arity)`, called by `call_light_bif_shared` when the BIF
    /// left a collection desired.
    pub safe fn erts_gc_after_bif_call_lhf(
        c_p: *mut crate::ProcessHeader,
        live_hf_end: usize,
        result: arinsal_term::Term,
        regs: *mut arinsal_term::Term,
        arity: u64,
    ) -> arinsal_term::Term;
    /// `const Export *call_error_handler(Process *p, const ErtsCodeMFA *mfa, Eterm *reg,
    /// Eterm func)`, called by the export trampoline's `error_handler` path and `debug_bp`.
    pub safe fn call_error_handler(
        c_p: *mut crate::ProcessHeader,
        mfa: *const arinsal_term::ErtsCodeMfa,
        reg: *mut Term,
        func: Term,
    ) -> usize;
    /// `Eterm beam_jit_call_nif(Process *c_p, ErtsCodePtr I, Eterm *reg, BeamJitNifF *fp,
    /// struct erl_module_nif *NifMod)`, called by `call_nif_shared`.
    pub safe fn beam_jit_call_nif(
        c_p: *mut crate::ProcessHeader,
        i: usize,
        reg: *mut Term,
        fp: usize,
        nif_mod: usize,
    ) -> Term;
    /// `Eterm beam_jit_call_bif(Process *c_p, Eterm *reg, ErtsCodePtr I, ErtsBifFunc vbf,
    /// Uint arity)`, called by `call_bif_shared`.
    pub safe fn beam_jit_call_bif(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        i: arinsal_term::ErtsCodePtr,
        vbf: crate::common::beam_jit_common_hpp::ErtsBifFunc,
        arity: usize,
    ) -> arinsal_term::Term;
    /// `Eterm add_stacktrace(Process *c_p, Eterm Value, Eterm exc)`, called by
    /// `catch_end_shared`. A byte-test binary defines its own under this name.
    pub safe fn add_stacktrace(
        c_p: *mut crate::ProcessHeader,
        value: Term,
        exception: Term,
    ) -> Term;
    /// `ErtsCodePtr erts_call_nif_early(Process *c_p, const ErtsCodeInfo *ci)`, called by
    /// `call_nif_early`.
    pub safe fn erts_call_nif_early(
        c_p: *mut crate::ProcessHeader,
        ci: *const crate::common::beam_asm_h::ErtsCodeInfo,
    ) -> usize;
    /// `BeamInstr erts_generic_breakpoint(Process *c_p, ErtsCodeInfo *ci, Eterm *reg)`,
    /// called by `generic_bp_local` and the export trampoline.
    pub safe fn erts_generic_breakpoint(
        c_p: *mut crate::ProcessHeader,
        ci: *mut arinsal_term::ErtsCodeInfo,
        reg: *mut u64,
    ) -> usize;
    /// `ErtsCodePtr erts_printable_return_address(Process *p, Eterm *E)`, called by the error
    /// path of `emit_bif_nif_epilogue`.
    pub safe fn erts_printable_return_address(
        c_p: *const crate::ProcessHeader,
        e: *const u64,
    ) -> usize;
    /// `const Export *erts_line_breakpoint_hit__prepare_call(Process *c_p, ErtsCodePtr pc,
    /// Uint live, Eterm *regs, UWord *stk)` (beam_bp.h), called by
    /// `i_line_breakpoint_trampoline_shared`.
    pub fn erts_line_breakpoint_hit__prepare_call(
        c_p: *mut crate::ProcessHeader,
        pc: u64,
        live: u64,
        regs: *mut u64,
        stk: *mut u64,
    ) -> u64;
    /// `Uint erts_line_breakpoint_hit__cleanup(Eterm *regs, UWord *stk)` (beam_bp.h), called
    /// by `i_line_breakpoint_cleanup`.
    pub fn erts_line_breakpoint_hit__cleanup(regs: *mut u64, stk: *mut u64) -> u64;
}
const _: crate::common::beam_jit_common_hpp::ErtsGcAfterBifCallLhfFn = erts_gc_after_bif_call_lhf;
const _: crate::common::beam_jit_common_hpp::CallErrorHandlerFn = call_error_handler;
const _: crate::common::beam_jit_common_hpp::BeamJitCallNifFn = beam_jit_call_nif;
const _: crate::common::beam_jit_common_hpp::BeamJitCallBifFn = beam_jit_call_bif;
const _: crate::common::beam_jit_common_hpp::AddStacktraceFn = add_stacktrace;
const _: crate::common::beam_jit_common_hpp::ErtsCallNifEarlyFn = erts_call_nif_early;
const _: crate::common::beam_jit_common_hpp::ErtsGenericBreakpointFn = erts_generic_breakpoint;
const _: crate::common::beam_jit_common_hpp::ErtsPrintableReturnAddressFn =
    erts_printable_return_address;
const _: crate::common::beam_jit_common_hpp::ErtsLineBreakpointHitPrepareCallFn =
    erts_line_breakpoint_hit__prepare_call;
const _: crate::common::beam_jit_common_hpp::ErtsLineBreakpointHitCleanupFn =
    erts_line_breakpoint_hit__cleanup;

#[cfg(target_arch = "aarch64")]
// The pointer exposes the fixed C-layout prefix; trailing BIF bookkeeping is Rust-only.
#[allow(improper_ctypes)]
unsafe extern "C" {
    /// `Process *erts_schedule(ErtsSchedulerData *esdp, Process *p, int calls)`.
    // Port of erts/emulator/beam/jit/arm/process_main.cpp (schedule_next), OTP-29.1.1.
    pub safe fn erts_schedule(
        esdp: *mut core::ffi::c_void,
        p: *mut crate::ProcessHeader,
        calls: i32,
    ) -> *mut crate::ProcessHeader;
    /// `void *erts_psd_get(Process *p, int ix)`.
    pub safe fn erts_psd_get(c_p: *mut crate::ProcessHeader, ix: i32) -> *mut core::ffi::c_void;
    /// `void check_monitor_long_schedule(Process *, Uint64, ErtsCodePtr)`.
    pub safe fn check_monitor_long_schedule(
        c_p: *mut crate::ProcessHeader,
        start_time: u64,
        i: usize,
    );
    /// `Uint64 erts_timestamp_millis(void)`.
    pub safe fn erts_timestamp_millis() -> u64;
    /// `void copy_in_registers(Process *, Eterm *)`.
    pub safe fn copy_in_registers(c_p: *mut crate::ProcessHeader, registers: *mut u64);
    /// `void copy_out_registers(Process *, Eterm *)`.
    pub safe fn copy_out_registers(c_p: *mut crate::ProcessHeader, registers: *mut u64);
    /// `Uint erts_system_monitor_long_schedule`.
    pub safe static erts_system_monitor_long_schedule:
        crate::common::beam_jit_common_hpp::ErtsSystemMonitorLongSchedule;
}
const _: fn() -> *const crate::common::beam_jit_common_hpp::ErtsSystemMonitorLongSchedule =
    || &raw const erts_system_monitor_long_schedule;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::ErtsScheduleFn = erts_schedule;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::ErtsPsdGetFn = erts_psd_get;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::CheckMonitorLongScheduleFn =
    check_monitor_long_schedule;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::ErtsTimestampMillisFn = erts_timestamp_millis;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::CopyInRegistersFn = copy_in_registers;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::CopyOutRegistersFn = copy_out_registers;

/// `BEAM_CATCHES_NIL`.
// Port of erts/emulator/beam/beam_catches.h:28 (BEAM_CATCHES_NIL), OTP-29.1.1.
pub const BEAM_CATCHES_NIL: u32 = u32::MAX;

// Port of erts/emulator/beam/beam_catches.h:38 (beam_catches_cons), OTP-29.1.1: called by the
// loader side of `patchCatches`; the VM owns the catch table and defines the symbol, as on x86.
unsafe extern "C" {
    /// `unsigned beam_catches_cons(ErtsCodePtr cp, unsigned cdr, ErtsCodePtr **)`: a new
    /// catch index for the handler `cp`, chained to `cdr`.
    pub safe fn beam_catches_cons(cp: usize, cdr: u32, cdrpp: *mut *mut usize) -> u32;
}
const _: crate::common::beam_jit_common_hpp::BeamCatchesConsFn = beam_catches_cons;

/// `patchCatches` (`beam_jit_common.cpp:506-531`): `beam_catches_cons(cp, cdr, NULL)`.
pub fn beam_catches_cons_nil(cp: usize, cdr: u32) -> u32 {
    beam_catches_cons(cp, cdr, core::ptr::null_mut())
}

// Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_get_hash, emit_raw_raise,
// emit_build_stacktrace) and instr_float.cpp (emit_fconv), OTP-29.1.1: the runtime functions
// whose addresses the arm module emitters embed.
#[cfg(target_arch = "aarch64")]
unsafe extern "C" {
    /// `Eterm erts_pd_hash_get(Process *p, Eterm id)`.
    pub safe fn erts_pd_hash_get(
        c_p: *mut crate::ProcessHeader,
        id: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `Eterm erts_pd_hash_get_with_hx(Process *p, erts_ihash_t hx, Eterm id)`.
    pub safe fn erts_pd_hash_get_with_hx(
        c_p: *mut crate::ProcessHeader,
        hx: u64,
        id: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `int raw_raise(Eterm stacktrace, Eterm exc_class, Eterm value, Process *c_p)`.
    pub safe fn raw_raise(
        trace: arinsal_term::Term,
        class: arinsal_term::Term,
        value: arinsal_term::Term,
        c_p: *mut crate::ProcessHeader,
    ) -> i32;
    /// `Eterm build_stacktrace(Process *c_p, Eterm exc)`.
    pub safe fn build_stacktrace(
        c_p: *mut crate::ProcessHeader,
        exc: arinsal_term::Term,
    ) -> arinsal_term::Term;
    /// `int big_to_double(Eterm x, double *resp)`.
    pub safe fn big_to_double(x: arinsal_term::Term, resp: *mut f64) -> i32;
    /// `static void i_emit_nyi(char *msg)` (arm/beam_asm_module.cpp:433-435): halts the
    /// emulator with `NYI: <msg>`. erts defines it static around `erts_exit`, which belongs to
    /// the VM, so the VM defines it.
    pub safe fn i_emit_nyi(msg: *const core::ffi::c_char);
}
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::ErtsPdHashGetFn = erts_pd_hash_get;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::ErtsPdHashGetWithHxFn = erts_pd_hash_get_with_hx;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::RawRaiseFn = raw_raise;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::BuildStacktraceFn = build_stacktrace;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::BigToDoubleFn = big_to_double;
#[cfg(target_arch = "aarch64")]
const _: crate::common::beam_jit_common_hpp::IEmitNyiFn = i_emit_nyi;
