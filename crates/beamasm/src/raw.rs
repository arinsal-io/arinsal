//! Port of the runtime ABIs in `erts/emulator/beam/erl_bits.c`, `beam_jit_bs.cpp`,
//! `beam_jit_common.cpp`, and the ARM `instr_*.cpp` / `process_main.cpp` sources.
//! Raw declarations and the trace return stubs used by AArch64 BeamAsm and its fixtures.

use crate::{ProcessHeader, SchedulerRegisters};
use core::ffi::c_void;

/// ABI of `build_stacktrace` in beam_common.c.
pub type BuildStacktraceHook = unsafe extern "C" fn(*mut ProcessHeader, u64) -> u64;

/// ABI of `big_to_double` in big.c.
pub type BigToFloat = unsafe extern "C" fn(u64, *mut f64) -> i32;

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
    pub fn beam_jit_load_nif(
        c_p: *mut ProcessHeader,
        instruction: usize,
        registers: *mut u64,
    ) -> i32;
}

// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:985-1008 (get_on_load_address), OTP-29.1.1.
// The VM exports this static erts helper's C symbol to generated code, as on x86.
unsafe extern "C" {
    /// `ErtsCodePtr get_on_load_address(Process *, Eterm)`: the module's on_load code, or
    /// null with `freason` BADARG.
    pub fn get_on_load_address(c_p: *mut ProcessHeader, module: u64) -> usize;
}

// Port of erts/emulator/beam/jit/arm/instr_common.cpp and instr_guard_bifs.cpp (`extern "C"
// { #include "erl_bif_op.h" #include "erl_map.h" }`), OTP-29.1.1: the runtime functions
// the guard emitters call by address (`runtime_call`). The VM defines them with these erts
// names and C signatures, the same symbols the x86 backend links (x86/rt.rs).
unsafe extern "C" {
    /// `Eterm erl_is_function(Process *p, Eterm term, Eterm arity)` (erl_bif_op.h).
    pub fn erl_is_function(c_p: *mut ProcessHeader, term: u64, arity: u64) -> u64;
    /// `Eterm get_map_element(Eterm map, Eterm key)` (beam_common.h): the value, or
    /// THE_NON_VALUE.
    pub fn get_map_element(map: u64, key: u64) -> u64;
    /// `Eterm get_map_element_hash(Eterm map, Eterm key, erts_ihash_t hx)` (beam_common.h).
    pub fn get_map_element_hash(map: u64, key: u64, hash: u64) -> u64;
    /// `const Export *apply(Process *p, Eterm *reg, ErtsCodePtr I, Uint flags)`
    /// (beam_common.h); the export address, or null after setting the process exception.
    pub fn apply(c_p: *mut ProcessHeader, reg: *mut u64, i: usize, flags: u64) -> usize;
    /// `const Export *fixed_apply(Process *p, Eterm *reg, Uint arity, ErtsCodePtr I,
    /// Uint flags)` (beam_common.h); the export address, or null after setting the process
    /// exception.
    pub fn fixed_apply(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        arity: u64,
        i: usize,
        flags: u64,
    ) -> usize;
}

// Port of erts/emulator/beam/jit/arm/instr_bif.cpp (emit_i_length_common:
// `runtime_call<..., erts_trapping_length_1>`), OTP-29.1.1.
unsafe extern "C" {
    /// `Eterm erts_trapping_length_1(Process *p, Eterm *args)` (erl_bif_guard.c): the length,
    /// or THE_NON_VALUE with `freason` TRAP (state updated in `args`) or an error.
    pub fn erts_trapping_length_1(c_p: *mut ProcessHeader, args: *mut u64) -> u64;
}

// Port of erts/emulator/beam/jit/arm/instr_trace.cpp (emit_i_hibernate:
// `runtime_call<void (*)(Process *, Eterm *, int), erts_hibernate>`), OTP-29.1.1.
unsafe extern "C" {
    /// `void erts_hibernate(Process *c_p, Eterm *reg, int arity)` (beam_common.c).
    pub fn erts_hibernate(c_p: *mut ProcessHeader, registers: *mut u64, arity: i32);
}

// Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_normal_exit, emit_continue_exit:
// `runtime_call<..., erts_do_exit_process>`, `erts_continue_exit_process`), OTP-29.1.1.
unsafe extern "C" {
    /// `void erts_do_exit_process(Process *p, Eterm reason)` (erl_process.c).
    pub fn erts_do_exit_process(c_p: *mut ProcessHeader, reason: u64);
    /// `void erts_continue_exit_process(Process *p)` (erl_process.c).
    pub fn erts_continue_exit_process(c_p: *mut ProcessHeader);
}

// Port of erts/emulator/beam/jit/arm/instr_trace.cpp (emit_return_trace,
// emit_i_call_trace_return, emit_i_return_to_trace runtime calls), OTP-29.1.1.
unsafe extern "C" {
    /// `void erts_trace_return(Process *, ErtsCodeMFA *, Eterm, ErtsTracer, Eterm)`
    /// (erl_trace.c).
    pub fn erts_trace_return(
        c_p: *mut ProcessHeader,
        mfa: *mut arinsal_term::ErtsCodeMfa,
        value: u64,
        tracer: u64,
        session_id: u64,
    );
    /// `void erts_call_trace_return(Process *, const ErtsCodeInfo *, Eterm, Eterm)`
    /// (beam_bp.c).
    pub fn erts_call_trace_return(
        c_p: *mut ProcessHeader,
        prev_info: *const core::ffi::c_void,
        bp_flags: u64,
        session_id: u64,
    );
    /// `void beam_jit_return_to_trace(Process *, Eterm, Eterm *)` (beam_jit_common.cpp).
    pub fn beam_jit_return_to_trace(c_p: *mut ProcessHeader, session_id: u64, frame: *mut u64);
}

// Port of erts/emulator/beam/jit/arm/instr_bif.cpp (emit_i_bif_body_shared:
// `runtime_call<ErtsCodeMFA *(*)(void *), ubif2mfa>`), OTP-29.1.1.
unsafe extern "C" {
    /// `ErtsCodeMFA *ubif2mfa(void *uf)` (beam_common.c): the MFA of a `bif.tab` ubif.
    pub fn ubif2mfa(function: *const c_void) -> *const arinsal_term::ErtsCodeMfa;
}

// Port of erts/emulator/beam/jit/arm/instr_arith.cpp (`runtime_call<..., erts_mixed_plus>` and
// the other erl_arith.c entries), OTP-29.1.1: the arithmetic runtime functions the emitters and
// global fragments call by address. Each returns THE_NON_VALUE (or 0) on failure with the
// exception in `c_p->freason`; the VM defines them in erl_arith.rs, the symbols x86 links.
unsafe extern "C" {
    /// `Eterm erts_mixed_plus(Process *p, Eterm arg1, Eterm arg2)`.
    pub fn erts_mixed_plus(c_p: *mut ProcessHeader, arg1: u64, arg2: u64) -> u64;
    /// `Eterm erts_mixed_minus(Process *p, Eterm arg1, Eterm arg2)`.
    pub fn erts_mixed_minus(c_p: *mut ProcessHeader, arg1: u64, arg2: u64) -> u64;
    /// `Eterm erts_mixed_times(Process *p, Eterm arg1, Eterm arg2)`.
    pub fn erts_mixed_times(c_p: *mut ProcessHeader, arg1: u64, arg2: u64) -> u64;
    /// `Eterm erts_mixed_div(Process *p, Eterm arg1, Eterm arg2)`.
    pub fn erts_mixed_div(c_p: *mut ProcessHeader, arg1: u64, arg2: u64) -> u64;
    /// `Eterm erts_mul_add(Process *p, Eterm arg1, Eterm arg2, Eterm arg3, Eterm *pp)`.
    pub fn erts_mul_add(
        c_p: *mut ProcessHeader,
        arg1: u64,
        arg2: u64,
        arg3: u64,
        pp: *mut u64,
    ) -> u64;
    /// `int erts_int_div_rem(Process *p, Eterm arg1, Eterm arg2, Eterm *q, Eterm *r)`.
    pub fn erts_int_div_rem(
        c_p: *mut ProcessHeader,
        arg1: u64,
        arg2: u64,
        q: *mut u64,
        r: *mut u64,
    ) -> i32;
    /// `Eterm erts_unary_minus(Process *p, Eterm arg1)`.
    pub fn erts_unary_minus(c_p: *mut ProcessHeader, arg1: u64) -> u64;
    /// `Eterm erts_band(Process *p, Eterm arg1, Eterm arg2)`.
    pub fn erts_band(c_p: *mut ProcessHeader, arg1: u64, arg2: u64) -> u64;
    /// `Eterm erts_bor(Process *p, Eterm arg1, Eterm arg2)`.
    pub fn erts_bor(c_p: *mut ProcessHeader, arg1: u64, arg2: u64) -> u64;
    /// `Eterm erts_bxor(Process *p, Eterm arg1, Eterm arg2)`.
    pub fn erts_bxor(c_p: *mut ProcessHeader, arg1: u64, arg2: u64) -> u64;
    /// `Eterm erts_bsl(Process *p, Eterm arg1, Eterm arg2)`.
    pub fn erts_bsl(c_p: *mut ProcessHeader, arg1: u64, arg2: u64) -> u64;
    /// `Eterm erts_bsr(Process *p, Eterm arg1, Eterm arg2)`.
    pub fn erts_bsr(c_p: *mut ProcessHeader, arg1: u64, arg2: u64) -> u64;
    /// `Eterm erts_bnot(Process *p, Eterm arg)`.
    pub fn erts_bnot(c_p: *mut ProcessHeader, arg: u64) -> u64;
    /// `Eterm beam_jit_int128_to_big(Process *p, Uint sign, Uint low, Uint high)`
    /// (beam_jit_common.cpp).
    pub fn beam_jit_int128_to_big(c_p: *mut ProcessHeader, sign: u64, low: u64, high: u64) -> u64;
}

// Port of erts/emulator/beam/jit/arm/instr_bs.cpp runtime_call targets and their
// erl_bits.c / beam_jit_common.cpp declarations, OTP-29.1.1. The VM defines these Rust ports
// with the original runtime names and argument order.
unsafe extern "C" {
    /// `ErlSubBits *erts_bs_start_match_3(Process *, Eterm)`.
    pub fn erts_bs_start_match_3(c_p: *mut ProcessHeader, value: u64) -> *mut u64;
    /// `Eterm erts_bs_get_integer_2(Process *, Uint, unsigned, ErlSubBits *)`.
    pub fn erts_bs_get_integer_2(
        c_p: *mut ProcessHeader,
        num_bits: u64,
        flags: u32,
        sub_bits: *mut u64,
    ) -> u64;
    /// `Eterm erts_bs_get_binary_2(Process *, Uint, ErlSubBits *)`.
    pub fn erts_bs_get_binary_2(c_p: *mut ProcessHeader, num_bits: u64, sub_bits: *mut u64) -> u64;
    /// `Eterm erts_bs_get_float_2(Process *, Uint, unsigned, ErlSubBits *)`.
    pub fn erts_bs_get_float_2(
        c_p: *mut ProcessHeader,
        num_bits: u64,
        flags: u32,
        sub_bits: *mut u64,
    ) -> u64;
    /// `Eterm erts_bs_get_utf8(ErlSubBits *)`.
    pub fn erts_bs_get_utf8(sub_bits: *mut u64) -> u64;
    /// `Eterm erts_bs_get_utf16(ErlSubBits *, Uint)`.
    pub fn erts_bs_get_utf16(sub_bits: *mut u64, flags: u64) -> u64;
    /// `Eterm erts_build_sub_bitstring(Eterm **, Eterm, const BinRef *, const byte *, Uint, Uint)`.
    pub fn erts_build_sub_bitstring(
        hp: *mut *mut u64,
        br_flags: u64,
        br: *const u64,
        base: *const u8,
        offset: u64,
        size: u64,
    ) -> u64;
    /// `int erts_cmp_bits(const byte *, Uint, const byte *, Uint, Uint)`.
    pub fn erts_cmp_bits(
        a: *const u8,
        a_offset: u64,
        b: *const u8,
        b_offset: u64,
        size: u64,
    ) -> i32;
    /// `Eterm beam_jit_bs_get_integer(Process *, Eterm *, Eterm, Uint, Uint, Uint)`.
    pub fn beam_jit_bs_get_integer(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        context: u64,
        flags: u64,
        size: u64,
        live: u64,
    ) -> u64;
    /// `Eterm beam_jit_bs_init_bits(Process *, Eterm *, ErlBitsState *, Uint, Uint, unsigned)`.
    pub fn beam_jit_bs_init_bits(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        ebs: *mut u64,
        num_bits: u64,
        alloc: u64,
        live: u32,
    ) -> u64;
    /// `void beam_jit_bs_construct_fail_info(Process *, Uint, Eterm, Eterm)`.
    pub fn beam_jit_bs_construct_fail_info(
        c_p: *mut ProcessHeader,
        packed_error_info: u64,
        arg3: u64,
        arg1: u64,
    );
    /// `Sint beam_jit_bs_bit_size(Eterm)`; `-1` means the term is not a bitstring.
    pub fn beam_jit_bs_bit_size(term: u64) -> i64;
    /// `Eterm erts_bs_append_checked(Process *, Eterm *, Uint, Uint, Uint, Uint)`.
    pub fn erts_bs_append_checked(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        live: u64,
        build_size_in_bits: u64,
        extra_words: u64,
        unit: u64,
    ) -> u64;
    /// `Eterm erts_bs_private_append_checked(ErlBitsState *, Process *, Eterm, Uint)`.
    pub fn erts_bs_private_append_checked(
        ebs: *mut u64,
        c_p: *mut ProcessHeader,
        bin: u64,
        extra_bits: u64,
    ) -> u64;
    /// `Eterm erts_bs_init_writable(Process *, Eterm)`.
    pub fn erts_bs_init_writable(c_p: *mut ProcessHeader, size: u64) -> u64;
    /// `int erts_bs_put_integer_be(ErlBitsState *, Eterm, Uint)`.
    pub fn erts_bs_put_integer_be(ebs: *mut u64, value: u64, num_bits: u64) -> i32;
    /// `int erts_bs_put_integer_le(ErlBitsState *, Eterm, Uint)`.
    pub fn erts_bs_put_integer_le(ebs: *mut u64, value: u64, num_bits: u64) -> i32;
    /// `int erts_bs_put_binary(ErlBitsState *, Process *, Eterm, Uint)`.
    pub fn erts_bs_put_binary(
        ebs: *mut u64,
        c_p: *mut ProcessHeader,
        value: u64,
        num_bits: u64,
    ) -> i32;
    /// `int erts_bs_put_binary_all(ErlBitsState *, Process *, Eterm, Uint)`.
    pub fn erts_bs_put_binary_all(
        ebs: *mut u64,
        c_p: *mut ProcessHeader,
        value: u64,
        unit: u64,
    ) -> i32;
    /// `void beam_jit_bs_put_binary_all(ErlBitsState *, Process *, Eterm)`.
    pub fn beam_jit_bs_put_binary_all(ebs: *mut u64, c_p: *mut ProcessHeader, value: u64);
    /// `Eterm erts_bs_put_float(ErlBitsState *, Process *, Eterm, Uint, int)`.
    pub fn erts_bs_put_float(
        ebs: *mut u64,
        c_p: *mut ProcessHeader,
        value: u64,
        num_bits: u64,
        flags: i32,
    ) -> u64;
    /// `int erts_bs_put_utf16(ErlBitsState *, Eterm, Uint)`.
    pub fn erts_bs_put_utf16(ebs: *mut u64, value: u64, flags: u64) -> i32;
    /// `void erts_bs_put_string(ErlBitsState *, byte *, Uint)`.
    pub fn erts_bs_put_string(ebs: *mut u64, source: *const u8, num_bytes: u64);
}

// Port of erts/emulator/beam/jit/arm/instr_map.cpp runtime call prototypes, OTP-29.1.1: the map
// runtime functions the map emitters and global fragments call by address (beam_common.c,
// erl_map.c, beam_jit_common.cpp); the VM defines the symbols x86 links.
unsafe extern "C" {
    /// `Eterm erts_gc_new_map(Process *, Eterm *, Uint, Uint, const Eterm *)`.
    pub fn erts_gc_new_map(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        live: u64,
        n: u64,
        data: *const u64,
    ) -> u64;
    /// `Eterm erts_gc_update_map_assoc(Process *, Eterm *, Uint, Uint, const Eterm *)`.
    pub fn erts_gc_update_map_assoc(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        live: u64,
        n: u64,
        data: *const u64,
    ) -> u64;
    /// `Eterm erts_gc_update_map_exact(Process *, Eterm *, Uint, Uint, const Eterm *)`.
    pub fn erts_gc_update_map_exact(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        live: u64,
        n: u64,
        data: *const u64,
    ) -> u64;
    /// `Uint beam_jit_get_map_elements(Eterm, Eterm *, Eterm *, Uint, Eterm *)`.
    pub fn beam_jit_get_map_elements(
        map: u64,
        reg: *mut u64,
        stack: *mut u64,
        n: u64,
        fs: *mut u64,
    ) -> u64;
    /// `Eterm erts_maps_put(Process *, Eterm, Eterm, Eterm)`.
    pub fn erts_maps_put(c_p: *mut ProcessHeader, key: u64, value: u64, map: u64) -> u64;
    /// `int erts_maps_update(Process *, Eterm, Eterm, Eterm, Eterm *)`.
    pub fn erts_maps_update(
        c_p: *mut ProcessHeader,
        key: u64,
        value: u64,
        map: u64,
        result: *mut u64,
    ) -> i32;
}

// Port of erts/emulator/beam/jit/arm/instr_records.cpp runtime call prototypes, OTP-29.1.1: the
// erl_record.c functions the record emitters call by address; the VM defines the symbols x86
// links. Each returns THE_NON_VALUE (or false) on failure with the exception in `c_p->freason`.
unsafe extern "C" {
    /// `bool erl_get_record_elements(Process *, Eterm *, Eterm, Uint, const Eterm *)`.
    pub fn erl_get_record_elements(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        source: u64,
        count: usize,
        elements: *const u64,
    ) -> bool;
    /// `Eterm erl_create_local_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
    pub fn erl_create_local_native_record(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        definition: u64,
        live: u64,
        count: usize,
        elements: *const u64,
    ) -> u64;
    /// `Eterm erl_create_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
    pub fn erl_create_native_record(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        definition_id: u64,
        live: u64,
        count: usize,
        elements: *const u64,
    ) -> u64;
    /// `Eterm erl_update_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
    pub fn erl_update_native_record(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        source: u64,
        live: u64,
        count: usize,
        elements: *const u64,
    ) -> u64;
    /// `Eterm erl_get_local_record_field(Process *, Eterm, Eterm, Eterm)`.
    pub fn erl_get_local_record_field(
        c_p: *mut ProcessHeader,
        source: u64,
        definition_id: u64,
        name: u64,
    ) -> u64;
    /// `Eterm erl_get_record_field(Process *, Eterm, Eterm, Eterm)`.
    pub fn erl_get_record_field(
        c_p: *mut ProcessHeader,
        source: u64,
        definition_id: u64,
        name: u64,
    ) -> u64;
}

// Port of erts/emulator/beam/jit/arm/instr_msg.cpp (`runtime_call` of erl_proc_sig_queue.h
// and beam_jit_common.hpp), OTP-29.1.1: the receive instructions call these runtime functions
// by address. The VM defines them with these erts names, the symbols x86 (x86/rt.rs) links.
unsafe extern "C" {
    /// `Eterm erts_msgq_recv_marker_insert(Process *c_p)` (erl_proc_sig_queue.h).
    pub fn erts_msgq_recv_marker_insert(c_p: *mut ProcessHeader) -> u64;
    /// `void erts_msgq_recv_marker_bind(Process *c_p, Eterm insert_id, Eterm bind_id)`.
    pub fn erts_msgq_recv_marker_bind(c_p: *mut ProcessHeader, insert_id: u64, bind_id: u64);
    /// `void erts_msgq_recv_marker_clear(Process *c_p, Eterm id)`.
    pub fn erts_msgq_recv_marker_clear(c_p: *mut ProcessHeader, id: u64);
    /// `void erts_msgq_recv_marker_set_save(Process *c_p, Eterm id)`.
    pub fn erts_msgq_recv_marker_set_save(c_p: *mut ProcessHeader, id: u64);
    /// `void erts_msgq_set_save_next(Process *c_p)`.
    pub fn erts_msgq_set_save_next(c_p: *mut ProcessHeader);
    /// `Sint32 beam_jit_remove_message(Process *c_p, Sint32 FCALLS, Eterm *HTOP, Eterm *E,
    /// Uint32 active_code_ix)` (beam_jit_common.hpp): the remaining reductions.
    pub fn beam_jit_remove_message(
        c_p: *mut ProcessHeader,
        fcalls: i32,
        htop: *mut u64,
        e: *mut u64,
        active_code_ix: u32,
    ) -> i32;
    /// `void beam_jit_take_receive_lock(Process *c_p)` (beam_jit_common.hpp).
    pub fn beam_jit_take_receive_lock(c_p: *mut ProcessHeader);
    /// `enum beam_jit_tmo_ret beam_jit_wait_timeout(Process *c_p, Eterm timeout_value,
    /// ErtsCodePtr next)`: `RET_next` 0, `RET_wait` 1, `RET_badarg` 2.
    pub fn beam_jit_wait_timeout(c_p: *mut ProcessHeader, timeout_value: u64, next: usize) -> i32;
    /// `void beam_jit_timeout(Process *c_p)` (beam_jit_common.hpp).
    pub fn beam_jit_timeout(c_p: *mut ProcessHeader);
    /// `void beam_jit_timeout_locked(Process *c_p)` (beam_jit_common.hpp).
    pub fn beam_jit_timeout_locked(c_p: *mut ProcessHeader);
    /// `int erts_proc_sig_receive_helper(Process *c_p, int fcalls, int neg_o_reds,
    /// ErtsMessage **msgpp, int *get_outp)` (erl_proc_sig_queue.h): the reductions consumed.
    pub fn erts_proc_sig_receive_helper(
        c_p: *mut ProcessHeader,
        fcalls: i32,
        neg_o_reds: i32,
        msgpp: *mut u64,
        get_outp: *mut i32,
    ) -> i32;
    /// `ErtsMessage *beam_jit_decode_dist(Process *c_p, ErtsMessage *msgp)`: the decoded
    /// message, or null when it was corrupt and removed.
    pub fn beam_jit_decode_dist(
        c_p: *mut ProcessHeader,
        msgp: *mut crate::ErtsMessage,
    ) -> *mut crate::ErtsMessage;
    /// `void beam_jit_wait_unlocked(Process *c_p, ErtsCodePtr cp)` (beam_jit_common.hpp).
    pub fn beam_jit_wait_unlocked(c_p: *mut ProcessHeader, cp: usize);
    /// `void beam_jit_wait_locked(Process *c_p, ErtsCodePtr cp)` (beam_jit_common.hpp).
    pub fn beam_jit_wait_locked(c_p: *mut ProcessHeader, cp: usize);
}

// Port of erts/emulator/beam/jit/arm/instr_fun.cpp (`runtime_call` of beam_jit_common.hpp in
// emit_unloaded_fun and emit_handle_call_fun_error), OTP-29.1.1. The VM defines them in
// beam_jit_common.rs, the symbols x86 (x86/rt.rs) links.
unsafe extern "C" {
    /// `const Export *beam_jit_handle_unloaded_fun(Process *c_p, Eterm *reg, int arity,
    /// Eterm fun_thing, ErtsCodeIndex code_ix)`. `Export` crosses as an address.
    pub safe fn beam_jit_handle_unloaded_fun(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        arity: i32,
        fun_thing: u64,
        code_ix: u32,
    ) -> usize;
    /// `Eterm beam_jit_build_argument_list(Process *c_p, const Eterm *regs, int arity)`.
    pub safe fn beam_jit_build_argument_list(
        c_p: *mut ProcessHeader,
        regs: *const u64,
        arity: i32,
    ) -> u64;
}

// Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:28-32 (`extern "C" { #include
// "bif.h" #include "beam_common.h" }`) and erl_gc.h, OTP-29.1.1: the runtime functions the
// raise, garbage-collection and comparison fragments `runtime_call`. The VM defines them in
// beam_common.rs, erl_gc.rs, utils.rs and native_hooks.rs, the symbols x86 (x86/rt.rs) links.
unsafe extern "C" {
    /// `ErtsCodePtr handle_error(Process *c_p, ErtsCodePtr pc, Eterm *reg,
    /// const ErtsCodeMFA *bif_mfa)` (beam_common.h): the handler to continue at, or null.
    pub fn handle_error(
        c_p: *mut ProcessHeader,
        pc: usize,
        reg: *mut u64,
        bif_mfa: *const arinsal_term::ErtsCodeMfa,
    ) -> usize;
    /// `void erts_sanitize_freason(Process *c_p, Eterm exc)` (beam_common.h).
    pub fn erts_sanitize_freason(c_p: *mut ProcessHeader, exc: u64);
    /// `void save_calls(Process *p, const Export *)` (erl_trace.h), called by
    /// `dispatch_save_calls_export`. `Export` crosses as an address.
    pub fn save_calls(c_p: *mut ProcessHeader, export: usize);
    /// `int erts_garbage_collect_nobump(Process *p, Uint need, Eterm *objv, int nobj,
    /// int fcalls)` (erl_gc.h): reductions spent. A byte-test binary defines its own
    /// collector under this name.
    pub fn erts_garbage_collect_nobump(
        c_p: *mut ProcessHeader,
        need: usize,
        objv: *mut u64,
        nobj: i32,
        fcalls: i32,
    ) -> i32;
    /// `int eq(Eterm, Eterm)` (utils.c): non-zero when the terms are exactly equal, called by
    /// `bif_is_eq_exact_shared`, `bif_is_ne_exact_shared` and the general path of
    /// `is_eq_exact` / `is_ne_exact`. A byte-test binary defines its own under this name.
    pub fn eq(a: u64, b: u64) -> i32;
    /// `int erts_cmp_atoms(Eterm, Eterm)` (erl_utils.h), called by `arith_compare_shared`.
    pub fn erts_cmp_atoms(a: u64, b: u64) -> i32;
    /// `Sint erts_cmp_compound(Eterm, Eterm, int exact, int eq_only)` (utils.c), called by
    /// `arith_compare_shared`.
    pub fn erts_cmp_compound(a: u64, b: u64, exact: i32, eq_only: i32) -> isize;
}

// Port of erts/emulator/beam/jit/arm/instr_bif.cpp, instr_call.cpp, beam_asm_global.cpp and
// beam_asm_module.cpp (the `runtime_call<..., fn>()` targets of the dispatch, breakpoint and
// catch fragments), erl_gc.h, beam_common.h, beam_bp.h and erl_nfunc_sched.h, OTP-29.1.1. The
// VM defines them in raw/gc_ffi.rs, beam_common.rs, beam_jit_common.rs, natives/nif.rs,
// trace_bp.rs and raw/line_breakpoint.rs. `ErtsCodeInfo` and `Export` cross as addresses.
unsafe extern "C" {
    /// `Eterm erts_gc_after_bif_call_lhf(Process *p, ErlHeapFragment *live_hf_end,
    /// Eterm result, Eterm *regs, Uint arity)`, called by `call_light_bif_shared` when the BIF
    /// left a collection desired.
    pub fn erts_gc_after_bif_call_lhf(
        c_p: *mut ProcessHeader,
        live_hf_end: usize,
        result: u64,
        regs: *mut u64,
        arity: u64,
    ) -> u64;
    /// `const Export *call_error_handler(Process *p, const ErtsCodeMFA *mfa, Eterm *reg,
    /// Eterm func)`, called by the export trampoline's `error_handler` path and `debug_bp`.
    pub fn call_error_handler(
        c_p: *mut ProcessHeader,
        mfa: *const arinsal_term::ErtsCodeMfa,
        reg: *mut u64,
        func: u64,
    ) -> usize;
    /// `Eterm beam_jit_call_nif(Process *c_p, ErtsCodePtr I, Eterm *reg, BeamJitNifF *fp,
    /// struct erl_module_nif *NifMod)`, called by `call_nif_shared`.
    pub fn beam_jit_call_nif(
        c_p: *mut ProcessHeader,
        i: usize,
        reg: *mut u64,
        fp: usize,
        nif_mod: usize,
    ) -> u64;
    /// `Eterm beam_jit_call_bif(Process *c_p, Eterm *reg, ErtsCodePtr I, ErtsBifFunc vbf,
    /// Uint arity)`, called by `call_bif_shared`.
    pub fn beam_jit_call_bif(
        c_p: *mut ProcessHeader,
        reg: *mut u64,
        i: usize,
        vbf: usize,
        arity: usize,
    ) -> u64;
    /// `Eterm add_stacktrace(Process *c_p, Eterm Value, Eterm exc)`, called by
    /// `catch_end_shared`. A byte-test binary defines its own under this name.
    pub fn add_stacktrace(c_p: *mut ProcessHeader, value: u64, exception: u64) -> u64;
    /// `ErtsCodePtr erts_call_nif_early(Process *c_p, const ErtsCodeInfo *ci)`, called by
    /// `call_nif_early`.
    pub fn erts_call_nif_early(c_p: *mut ProcessHeader, ci: usize) -> usize;
    /// `BeamInstr erts_generic_breakpoint(Process *c_p, ErtsCodeInfo *ci, Eterm *reg)`,
    /// called by `generic_bp_local` and the export trampoline.
    pub fn erts_generic_breakpoint(c_p: *mut ProcessHeader, ci: usize, reg: *mut u64) -> usize;
    /// `ErtsCodePtr erts_printable_return_address(Process *p, Eterm *E)`, called by the error
    /// path of `emit_bif_nif_epilogue`.
    pub fn erts_printable_return_address(c_p: *const ProcessHeader, e: *const u64) -> usize;
    /// `const Export *erts_line_breakpoint_hit__prepare_call(Process *c_p, ErtsCodePtr pc,
    /// Uint live, Eterm *regs, UWord *stk)` (beam_bp.h), called by
    /// `i_line_breakpoint_trampoline_shared`.
    pub fn erts_line_breakpoint_hit__prepare_call(
        c_p: *mut ProcessHeader,
        pc: u64,
        live: u64,
        regs: *mut u64,
        stk: *mut u64,
    ) -> u64;
    /// `Uint erts_line_breakpoint_hit__cleanup(Eterm *regs, UWord *stk)` (beam_bp.h), called
    /// by `i_line_breakpoint_cleanup`.
    pub fn erts_line_breakpoint_hit__cleanup(regs: *mut u64, stk: *mut u64) -> u64;
}

#[cfg(any(test, feature = "test-runtime-stubs"))]
mod test_stubs {
    use super::ProcessHeader;

    /// The crate's own unit tests never compare compound terms; every byte-test binary
    /// defines its own.
    #[cfg(test)]
    #[unsafe(no_mangle)]
    extern "C" fn eq(_: u64, _: u64) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_gc_after_bif_call_lhf(
        _: *mut ProcessHeader,
        _: usize,
        _: u64,
        _: *mut u64,
        _: u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn call_error_handler(
        _: *mut ProcessHeader,
        _: *const arinsal_term::ErtsCodeMfa,
        _: *mut u64,
        _: u64,
    ) -> usize {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_call_nif(
        _: *mut ProcessHeader,
        _: usize,
        _: *mut u64,
        _: usize,
        _: usize,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_call_bif(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: usize,
        _: usize,
        _: usize,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    /// The crate's own unit tests never end a catch; every byte-test binary defines its own.
    #[cfg(test)]
    #[unsafe(no_mangle)]
    extern "C" fn add_stacktrace(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_call_nif_early(_: *mut ProcessHeader, _: usize) -> usize {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_generic_breakpoint(_: *mut ProcessHeader, _: usize, _: *mut u64) -> usize {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_printable_return_address(_: *const ProcessHeader, _: *const u64) -> usize {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_line_breakpoint_hit__prepare_call(
        _: *mut ProcessHeader,
        _: u64,
        _: u64,
        _: *mut u64,
        _: *mut u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_line_breakpoint_hit__cleanup(_: *mut u64, _: *mut u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_cmp_atoms(_: u64, _: u64) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_cmp_compound(_: u64, _: u64, _: i32, _: i32) -> isize {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_sanitize_freason(_: *mut ProcessHeader, _: u64) {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn save_calls(_: *mut ProcessHeader, _: usize) {
        unreachable!("byte-test fixture")
    }

    /// The crate's own unit tests never collect; every byte-test binary defines its own.
    #[cfg(test)]
    #[unsafe(no_mangle)]
    extern "C" fn erts_garbage_collect_nobump(
        _: *mut ProcessHeader,
        _: usize,
        _: *mut u64,
        _: i32,
        _: i32,
    ) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_handle_unloaded_fun(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: i32,
        _: u64,
        _: u32,
    ) -> usize {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_build_argument_list(
        _: *mut ProcessHeader,
        _: *const u64,
        _: i32,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_msgq_recv_marker_insert(_: *mut ProcessHeader) -> u64 {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn erts_msgq_recv_marker_bind(_: *mut ProcessHeader, _: u64, _: u64) {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn erts_msgq_recv_marker_clear(_: *mut ProcessHeader, _: u64) {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn erts_msgq_recv_marker_set_save(_: *mut ProcessHeader, _: u64) {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn erts_msgq_set_save_next(_: *mut ProcessHeader) {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_remove_message(
        _: *mut ProcessHeader,
        _: i32,
        _: *mut u64,
        _: *mut u64,
        _: u32,
    ) -> i32 {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_take_receive_lock(_: *mut ProcessHeader) {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_wait_timeout(_: *mut ProcessHeader, _: u64, _: usize) -> i32 {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_timeout(_: *mut ProcessHeader) {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_timeout_locked(_: *mut ProcessHeader) {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn erts_proc_sig_receive_helper(
        _: *mut ProcessHeader,
        _: i32,
        _: i32,
        _: *mut u64,
        _: *mut i32,
    ) -> i32 {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_decode_dist(
        _: *mut ProcessHeader,
        _: *mut crate::ErtsMessage,
    ) -> *mut crate::ErtsMessage {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_wait_unlocked(_: *mut ProcessHeader, _: usize) {
        unreachable!("byte-test fixture")
    }
    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_wait_locked(_: *mut ProcessHeader, _: usize) {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_load_nif(_: *mut ProcessHeader, _: usize, _: *mut u64) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn get_on_load_address(_: *mut ProcessHeader, _: u64) -> usize {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erl_is_function(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn get_map_element(_: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn ubif2mfa(_: *const core::ffi::c_void) -> *const arinsal_term::ErtsCodeMfa {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_hibernate(_: *mut ProcessHeader, _: *mut u64, _: i32) {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_do_exit_process(_: *mut ProcessHeader, _: u64) {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_continue_exit_process(_: *mut ProcessHeader) {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_trace_return(
        _: *mut ProcessHeader,
        _: *mut arinsal_term::ErtsCodeMfa,
        _: u64,
        _: u64,
        _: u64,
    ) {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_call_trace_return(
        _: *mut ProcessHeader,
        _: *const core::ffi::c_void,
        _: u64,
        _: u64,
    ) {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_return_to_trace(_: *mut ProcessHeader, _: u64, _: *mut u64) {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_trapping_length_1(_: *mut ProcessHeader, _: *mut u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn get_map_element_hash(_: u64, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    /// Fixture for BeamAsm apply tests: `c_p->id` holds the Export* the emitter dispatches.
    #[unsafe(no_mangle)]
    extern "C" fn apply(c_p: *mut ProcessHeader, _: *mut u64, _: usize, _: u64) -> usize {
        super::process_header_mut(c_p, |header| header.self_pid as usize)
    }

    /// Fixture for BeamAsm fixed-apply tests: records arity in `fvalue` and returns the Export*.
    #[unsafe(no_mangle)]
    extern "C" fn fixed_apply(
        c_p: *mut ProcessHeader,
        _: *mut u64,
        arity: u64,
        _: usize,
        _: u64,
    ) -> usize {
        super::process_header_mut(c_p, |header| {
            header.exc.fvalue = arity;
            header.self_pid as usize
        })
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_mixed_plus(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_mixed_minus(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_mixed_times(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_mixed_div(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_mul_add(_: *mut ProcessHeader, _: u64, _: u64, _: u64, _: *mut u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_int_div_rem(
        _: *mut ProcessHeader,
        _: u64,
        _: u64,
        _: *mut u64,
        _: *mut u64,
    ) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_unary_minus(_: *mut ProcessHeader, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_band(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bor(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bxor(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bsl(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bsr(_: *mut ProcessHeader, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bnot(_: *mut ProcessHeader, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_int128_to_big(_: *mut ProcessHeader, _: u64, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_gc_new_map(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: u64,
        _: u64,
        _: *const u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_gc_update_map_assoc(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: u64,
        _: u64,
        _: *const u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_gc_update_map_exact(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: u64,
        _: u64,
        _: *const u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_get_map_elements(
        _: u64,
        _: *mut u64,
        _: *mut u64,
        _: u64,
        _: *mut u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erl_get_record_elements(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: u64,
        _: usize,
        _: *const u64,
    ) -> bool {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erl_create_local_native_record(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: u64,
        _: u64,
        _: usize,
        _: *const u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erl_create_native_record(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: u64,
        _: u64,
        _: usize,
        _: *const u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erl_update_native_record(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: u64,
        _: u64,
        _: usize,
        _: *const u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erl_get_local_record_field(_: *mut ProcessHeader, _: u64, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erl_get_record_field(_: *mut ProcessHeader, _: u64, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_maps_put(_: *mut ProcessHeader, _: u64, _: u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_maps_update(
        _: *mut ProcessHeader,
        _: u64,
        _: u64,
        _: u64,
        _: *mut u64,
    ) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_start_match_3(_: *mut ProcessHeader, _: u64) -> *mut u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_get_integer_2(_: *mut ProcessHeader, _: u64, _: u32, _: *mut u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_get_binary_2(_: *mut ProcessHeader, _: u64, _: *mut u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_get_float_2(_: *mut ProcessHeader, _: u64, _: u32, _: *mut u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_get_utf8(_: *mut u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_get_utf16(_: *mut u64, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_build_sub_bitstring(
        _: *mut *mut u64,
        _: u64,
        _: *const u64,
        _: *const u8,
        _: u64,
        _: u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_cmp_bits(_: *const u8, _: u64, _: *const u8, _: u64, _: u64) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_bs_get_integer(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_bs_init_bits(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: *mut u64,
        _: u64,
        _: u64,
        _: u32,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_bs_construct_fail_info(_: *mut ProcessHeader, _: u64, _: u64, _: u64) {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_bs_bit_size(_: u64) -> i64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_append_checked(
        _: *mut ProcessHeader,
        _: *mut u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_private_append_checked(
        _: *mut u64,
        _: *mut ProcessHeader,
        _: u64,
        _: u64,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_init_writable(_: *mut ProcessHeader, _: u64) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_put_integer_be(_: *mut u64, _: u64, _: u64) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_put_integer_le(_: *mut u64, _: u64, _: u64) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_put_binary(_: *mut u64, _: *mut ProcessHeader, _: u64, _: u64) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_put_binary_all(
        _: *mut u64,
        _: *mut ProcessHeader,
        _: u64,
        _: u64,
    ) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn beam_jit_bs_put_binary_all(_: *mut u64, _: *mut ProcessHeader, _: u64) {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_put_float(
        _: *mut u64,
        _: *mut ProcessHeader,
        _: u64,
        _: u64,
        _: i32,
    ) -> u64 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_put_utf16(_: *mut u64, _: u64, _: u64) -> i32 {
        unreachable!("byte-test fixture")
    }

    #[unsafe(no_mangle)]
    extern "C" fn erts_bs_put_string(_: *mut u64, _: *const u8, _: u64) {
        unreachable!("byte-test fixture")
    }
}

/// Returns the tagged word for a test-owned term whose heap remains live.
pub fn term_bits(term: arinsal_term::Term) -> u64 {
    term.tagged_word()
}

/// Rebuilds a term from a tagged word a test fixture built, for the typed X register array.
pub fn fixture_term(bits: u64) -> arinsal_term::Term {
    // SAFETY: Fixtures pass immediates or tagged pointers into heaps they retain for the call.
    unsafe { arinsal_term::Term::from_raw_bits(bits) }
}

/// Tagged words of typed registers, for comparing them with fixture words.
pub fn fixture_words(terms: &[arinsal_term::Term]) -> Vec<u64> {
    terms.iter().map(|term| term.tagged_word()).collect()
}

/// Stores fixture words into typed registers.
pub fn set_fixture_words(terms: &mut [arinsal_term::Term], words: &[u64]) {
    for (term, &word) in terms.iter_mut().zip(words) {
        *term = fixture_term(word);
    }
}

/// Reads a tuple view for a test-owned term with a live owner heap.
pub fn tuple_ref(term: arinsal_term::Term) -> Option<arinsal_term::TupleRef<'static>> {
    // SAFETY: Integration fixtures retain their heap for the full native helper call.
    unsafe { term.tuple_ref() }
}

/// Reads a cons cell for a test-owned term with a live owner heap.
pub fn cons_ref(term: arinsal_term::Term) -> Option<(arinsal_term::Term, arinsal_term::Term)> {
    // SAFETY: Integration fixtures retain their heap for the full native helper call.
    unsafe { term.cons_ref() }
}

/// Reads a binary view for a test-owned term with a live owner heap.
pub fn binary_bit_len(term: arinsal_term::Term) -> Option<usize> {
    // SAFETY: Integration fixtures retain their heap for the full native helper call.
    unsafe { term.binary_ref() }.map(|view| view.bit_len())
}

/// Reads a flat map view for a test-owned term with a live owner heap.
pub fn flatmap_ref(term: arinsal_term::Term) -> Option<arinsal_term::FlatMapRef<'static>> {
    // SAFETY: Integration fixtures retain their heap for the full native helper call.
    unsafe { term.flatmap_ref() }
}

/// Reads a fun view for a test-owned term with a live owner heap.
pub fn fun_ref(term: arinsal_term::Term) -> Option<arinsal_term::FunRef<'static>> {
    // SAFETY: Integration fixtures retain their heap for the full native helper call.
    unsafe { term.fun_ref() }
}

/// Exposes a native process header to a C ABI hook during its call.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn process_header_mut<R>(
    pointer: *mut ProcessHeader,
    f: impl FnOnce(&mut ProcessHeader) -> R,
) -> R {
    // SAFETY: generated code passes `c_p`, the unique live header pointer of this invocation.
    unsafe { f(&mut *pointer) }
}

/// Exposes the scheduler registers behind the `reg` pointer (x19, `x_reg_array`) native code
/// passed to a C ABI hook during its call.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn scheduler_registers_mut<R>(
    reg: *mut u64,
    f: impl FnOnce(&mut SchedulerRegisters) -> R,
) -> R {
    // SAFETY: native code passes `reg` (load_x_reg_array) of the unique live register area.
    unsafe { f(&mut *SchedulerRegisters::from_reg(reg)) }
}

/// Copies initialized test heap words into a new allocation.
#[allow(clippy::not_unsafe_ptr_arg_deref)]
pub fn copy_words(source: *const u64, destination: *mut u64, count: usize) {
    // SAFETY: Test GC hooks pass live, disjoint allocations and the initialized source prefix.
    unsafe { core::ptr::copy_nonoverlapping(source, destination, count) }
}

/// Reads a heap word from a tagged boxed pointer in a retained test fixture.
pub fn read_heap_word(tagged: u64, index: usize) -> u64 {
    let pointer = (tagged & !7) as *const u64;
    // SAFETY: The test fixture retains the allocated object and callers select a valid field.
    unsafe { *pointer.add(index) }
}

#[cfg(target_arch = "aarch64")]
// The pointer exposes the fixed C-layout prefix; trailing BIF bookkeeping is Rust-only.
#[allow(improper_ctypes)]
unsafe extern "C" {
    /// `Process *erts_schedule(ErtsSchedulerData *esdp, Process *p, int calls)`.
    // Port of erts/emulator/beam/jit/arm/process_main.cpp (schedule_next), OTP-29.1.1.
    pub fn erts_schedule(
        esdp: *mut c_void,
        p: *mut ProcessHeader,
        calls: i32,
    ) -> *mut ProcessHeader;
    /// `void *erts_psd_get(Process *p, int ix)`.
    pub fn erts_psd_get(c_p: *mut ProcessHeader, ix: i32) -> *mut c_void;
    /// `void check_monitor_long_schedule(Process *, Uint64, ErtsCodePtr)`.
    pub fn check_monitor_long_schedule(c_p: *mut ProcessHeader, start_time: u64, i: usize);
    /// `Uint64 erts_timestamp_millis(void)`.
    pub fn erts_timestamp_millis() -> u64;
    /// `void copy_in_registers(Process *, Eterm *)`.
    pub fn copy_in_registers(c_p: *mut ProcessHeader, registers: *mut u64);
    /// `void copy_out_registers(Process *, Eterm *)`.
    pub fn copy_out_registers(c_p: *mut ProcessHeader, registers: *mut u64);
    /// `Uint erts_system_monitor_long_schedule`.
    pub safe static erts_system_monitor_long_schedule: u64;
    /// `erts_atomic32_t the_active_code_index`.
    pub safe static the_active_code_index: u32;
}
