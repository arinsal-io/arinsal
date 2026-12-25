//! Port of the C prototypes erts/emulator/beam/jit/beam_jit_common.hpp brings into both
//! BeamAsm targets: its own `beam_jit_*` declarations and the erts headers of its
//! `extern "C" { #include .. }` block (global.h, bif.h, big.h, beam_common.h, erl_bits.h,
//! erl_map.h, erl_process.h, beam_bp.h, ...), OTP-29.1.1. As there, one prototype serves the
//! declaration both emitters link and the definition the VM exports: the declarations
//! check themselves with `const _: XFn = x;` and so does each VM definition, so a
//! signature drift fails the build instead of linking a wrong C ABI.

use arinsal_term::Term;

/// `ErtsBifFunc` (bif.h): the C entry of a BIF.
pub type ErtsBifFunc = arinsal_spec::erl_bif_table::Bif;

/// `enum beam_jit_nif_load_ret`.
// Port of erts/emulator/beam/jit/beam_jit_common.hpp:517, OTP-29.1.1.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BeamJitNifLoadRet {
    /// `RET_NIF_success`.
    Success = 0,
    /// `RET_NIF_error`.
    Error = 1,
    /// `RET_NIF_yield`.
    Yield = 2,
}

/// `Uint erts_system_monitor_long_schedule` (erl_process.h), read by the generated
/// `schedule_next` through its address.
pub type ErtsSystemMonitorLongSchedule = core::sync::atomic::AtomicU64;

/// `Eterm add_stacktrace(Process *c_p, Eterm Value, Eterm exc)`.
pub type AddStacktraceFn = extern "C" fn(*mut crate::ProcessHeader, Term, Term) -> Term;
/// `const Export *apply(Process *p, Eterm *reg, ErtsCodePtr I, Uint flags)`.
pub type ApplyFn = extern "C" fn(
    *mut crate::ProcessHeader,
    *mut u64,
    u64,
    u64,
) -> Option<&'static arinsal_term::ExportEntry>;
/// `unsigned beam_catches_cons(ErtsCodePtr cp, unsigned cdr, ErtsCodePtr **)`.
pub type BeamCatchesConsFn = extern "C" fn(usize, u32, *mut *mut usize) -> u32;
/// `Sint beam_jit_bs_bit_size(Eterm)`.
pub type BeamJitBsBitSizeFn = extern "C" fn(arinsal_term::Term) -> i64;
/// `void beam_jit_bs_construct_fail_info(Process *, Uint, Eterm, Eterm)`.
pub type BeamJitBsConstructFailInfoFn =
    extern "C" fn(*mut crate::ProcessHeader, u64, arinsal_term::Term, arinsal_term::Term);
/// `void beam_jit_bs_field_size_argument_error(Process *c_p, Eterm size)`.
pub type BeamJitBsFieldSizeArgumentErrorFn =
    extern "C" fn(*mut crate::ProcessHeader, arinsal_term::Term);
/// `Eterm beam_jit_bs_get_integer(Process *, Eterm *, Eterm, Uint, Uint, Uint)`.
pub type BeamJitBsGetIntegerFn = extern "C" fn(
    *mut crate::ProcessHeader,
    *mut arinsal_term::Term,
    arinsal_term::Term,
    u64,
    u64,
    u64,
) -> arinsal_term::Term;
/// `Eterm beam_jit_bs_init_bits(Process *, Eterm *, ErlBitsState *, Uint, Uint, unsigned)`.
pub type BeamJitBsInitBitsFn = extern "C" fn(
    *mut crate::ProcessHeader,
    *mut arinsal_term::Term,
    *mut u64,
    u64,
    u64,
    u32,
) -> arinsal_term::Term;
/// `void beam_jit_bs_put_binary_all(ErlBitsState *, Process *, Eterm)`.
pub type BeamJitBsPutBinaryAllFn =
    extern "C" fn(*mut u64, *mut crate::ProcessHeader, arinsal_term::Term);
/// `Eterm beam_jit_build_argument_list(Process *c_p, const Eterm *regs, int arity)`.
pub type BeamJitBuildArgumentListFn =
    extern "C" fn(*mut crate::ProcessHeader, *const Term, i32) -> Term;
/// `Eterm beam_jit_call_bif(Process *c_p, Eterm *reg, ErtsCodePtr I, ErtsBifFunc vbf, Uint arity)`.
pub type BeamJitCallBifFn = extern "C" fn(
    *mut crate::ProcessHeader,
    *mut arinsal_term::Term,
    arinsal_term::ErtsCodePtr,
    ErtsBifFunc,
    usize,
) -> arinsal_term::Term;
/// `Eterm beam_jit_post_nif(Process *c_p, ErlHeapFragment *live_hf_end, Eterm *reg, Eterm result, const ErtsCodeMFA *codemfa)`:
/// the second half of `beam_jit_call_nif`, for a NIF with an after-effect.
pub type BeamJitPostNifFn = extern "C" fn(
    *mut crate::ProcessHeader,
    usize,
    *mut Term,
    Term,
    *const arinsal_term::ErtsCodeMfa,
) -> Term;
/// `ErtsMessage *beam_jit_decode_dist(Process *c_p, ErtsMessage *msgp)`.
pub type BeamJitDecodeDistFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut crate::ErtsMessage) -> *mut crate::ErtsMessage;
/// `Uint beam_jit_get_map_elements(Eterm, Eterm *, Eterm *, Uint, Eterm *)`.
pub type BeamJitGetMapElementsFn = extern "C" fn(
    arinsal_term::Term,
    *mut arinsal_term::Term,
    *mut arinsal_term::Term,
    u64,
    *mut u64,
) -> u64;
/// `const Export *beam_jit_handle_unloaded_fun(Process *c_p, Eterm *reg, int arity, Eterm fun_thing, ErtsCodeIndex code_ix)`.
pub type BeamJitHandleUnloadedFunFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut Term, i32, Term, u32) -> usize;
/// `Eterm beam_jit_int128_to_big(Process *p, Uint sign, Uint low, Uint high)`.
pub type BeamJitInt128ToBigFn =
    extern "C" fn(*mut crate::ProcessHeader, u64, u64, u64) -> arinsal_term::Term;
/// `beam_jit_load_nif(Process *, ErtsCodePtr, Eterm *)`.
pub type BeamJitLoadNifFn =
    extern "C" fn(*mut crate::ProcessHeader, usize, *mut Term) -> BeamJitNifLoadRet;
/// `Sint32 beam_jit_remove_message(Process *c_p, Sint32 FCALLS, Eterm *HTOP, Eterm *E, Uint32 active_code_ix)`.
pub type BeamJitRemoveMessageFn =
    extern "C" fn(*mut crate::ProcessHeader, i32, *mut u64, *mut u64, u32) -> i32;
/// `void beam_jit_return_to_trace(Process *, Eterm, Eterm *)`.
pub type BeamJitReturnToTraceFn = extern "C" fn(*mut crate::ProcessHeader, Term, *mut u64);
/// `void beam_jit_timeout(Process *c_p)`.
pub type BeamJitTimeoutFn = extern "C" fn(*mut crate::ProcessHeader);
/// Beyond erts (docs/runtime/inet-send.md): the send of `i_inet_send`, its result or
/// `THE_NON_VALUE` when the Erlang code has to do it.
pub type BeamJitInetSendFn = extern "C" fn(*mut crate::ProcessHeader, *mut Term) -> Term;
/// `void beam_jit_wait_locked(Process *c_p, ErtsCodePtr cp)`.
pub type BeamJitWaitLockedFn = extern "C" fn(*mut crate::ProcessHeader, arinsal_term::ErtsCodePtr);
/// `enum beam_jit_tmo_ret beam_jit_wait_timeout(Process *c_p, Eterm timeout_value, ErtsCodePtr next)`.
pub type BeamJitWaitTimeoutFn =
    extern "C" fn(*mut crate::ProcessHeader, Term, arinsal_term::ErtsCodePtr) -> i32;
/// `void beam_jit_wait_unlocked(Process *c_p, ErtsCodePtr cp)`.
pub type BeamJitWaitUnlockedFn =
    extern "C" fn(*mut crate::ProcessHeader, arinsal_term::ErtsCodePtr);
/// `int big_to_double(Eterm x, double *resp)`.
pub type BigToDoubleFn = extern "C" fn(arinsal_term::Term, *mut f64) -> i32;
/// `Eterm build_stacktrace(Process *c_p, Eterm exc)`.
pub type BuildStacktraceFn =
    extern "C" fn(*mut crate::ProcessHeader, arinsal_term::Term) -> arinsal_term::Term;
/// `const Export *call_error_handler(Process *p, const ErtsCodeMFA *mfa, Eterm *reg, Eterm func)`.
pub type CallErrorHandlerFn = extern "C" fn(
    *mut crate::ProcessHeader,
    *const arinsal_term::ErtsCodeMfa,
    *mut Term,
    Term,
) -> usize;
/// `void check_monitor_long_schedule(Process *, Uint64, ErtsCodePtr)`.
pub type CheckMonitorLongScheduleFn = extern "C" fn(*mut crate::ProcessHeader, u64, usize);
/// `void copy_in_registers(Process *, Eterm *)`.
pub type CopyInRegistersFn = extern "C" fn(*mut crate::ProcessHeader, *mut u64);
/// `void copy_out_registers(Process *, Eterm *)`.
pub type CopyOutRegistersFn = extern "C" fn(*mut crate::ProcessHeader, *mut u64);
/// `int eq(Eterm, Eterm)`.
pub type EqFn = extern "C" fn(arinsal_term::Term, arinsal_term::Term) -> i32;
/// `Eterm erl_create_local_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
pub type ErlCreateLocalNativeRecordFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut Term, Term, usize, usize, *const Term) -> Term;
/// `Eterm erl_create_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
pub type ErlCreateNativeRecordFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut Term, Term, usize, usize, *const Term) -> Term;
/// `Eterm erl_get_local_record_field(Process *, Eterm, Eterm, Eterm)`.
pub type ErlGetLocalRecordFieldFn =
    extern "C" fn(*mut crate::ProcessHeader, Term, Term, Term) -> Term;
/// `bool erl_get_record_elements(Process *, Eterm *, Eterm, Uint, const Eterm *)`.
pub type ErlGetRecordElementsFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut Term, Term, usize, *const Term) -> bool;
/// `Eterm erl_get_record_field(Process *, Eterm, Eterm, Eterm)`.
pub type ErlGetRecordFieldFn = extern "C" fn(*mut crate::ProcessHeader, Term, Term, Term) -> Term;
/// `Eterm erl_is_function(Process *p, Eterm term, Eterm arity)`.
pub type ErlIsFunctionFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `Eterm erl_update_native_record(Process *, Eterm *, Eterm, Uint, Uint, const Eterm *)`.
pub type ErlUpdateNativeRecordFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut Term, Term, usize, usize, *const Term) -> Term;
/// `Eterm erts_band(Process *p, Eterm arg1, Eterm arg2)`.
pub type ErtsBandFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `Eterm erts_bnot(Process *p, Eterm arg)`.
pub type ErtsBnotFn =
    extern "C" fn(*mut crate::ProcessHeader, arinsal_term::Term) -> arinsal_term::Term;
/// `Eterm erts_bor(Process *p, Eterm arg1, Eterm arg2)`.
pub type ErtsBorFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `Eterm erts_bs_append_checked(Process *, Eterm *, Uint, Uint, Uint, Uint)`.
pub type ErtsBsAppendCheckedFn = extern "C" fn(
    *mut crate::ProcessHeader,
    *mut arinsal_term::Term,
    u64,
    u64,
    u64,
    u64,
) -> arinsal_term::Term;
/// `Eterm erts_bs_get_binary_2(Process *, Uint, ErlSubBits *)`.
pub type ErtsBsGetBinary2Fn =
    extern "C" fn(*mut crate::ProcessHeader, u64, *mut u64) -> arinsal_term::Term;
/// `Eterm erts_bs_get_float_2(Process *, Uint, unsigned, ErlSubBits *)`.
pub type ErtsBsGetFloat2Fn =
    extern "C" fn(*mut crate::ProcessHeader, u64, u32, *mut u64) -> arinsal_term::Term;
/// `Eterm erts_bs_get_integer_2(Process *, Uint, unsigned, ErlSubBits *)`.
pub type ErtsBsGetInteger2Fn =
    extern "C" fn(*mut crate::ProcessHeader, u64, u32, *mut u64) -> arinsal_term::Term;
/// `Eterm erts_bs_get_utf16(ErlSubBits *, Uint)`.
pub type ErtsBsGetUtf16Fn = extern "C" fn(*mut u64, u64) -> arinsal_term::Term;
/// `Eterm erts_bs_get_utf8(ErlSubBits *)`.
pub type ErtsBsGetUtf8Fn = extern "C" fn(*mut u64) -> arinsal_term::Term;
/// `Eterm erts_bs_init_writable(Process *, Eterm)`.
pub type ErtsBsInitWritableFn =
    extern "C" fn(*mut crate::ProcessHeader, arinsal_term::Term) -> arinsal_term::Term;
/// `Eterm erts_bs_private_append_checked(ErlBitsState *, Process *, Eterm, Uint)`.
pub type ErtsBsPrivateAppendCheckedFn = extern "C" fn(
    *mut u64,
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    u64,
) -> arinsal_term::Term;
/// `int erts_bs_put_binary(ErlBitsState *, Process *, Eterm, Uint)`.
pub type ErtsBsPutBinaryFn =
    extern "C" fn(*mut u64, *mut crate::ProcessHeader, arinsal_term::Term, u64) -> i32;
/// `int erts_bs_put_binary_all(ErlBitsState *, Process *, Eterm, Uint)`.
pub type ErtsBsPutBinaryAllFn =
    extern "C" fn(*mut u64, *mut crate::ProcessHeader, arinsal_term::Term, u64) -> i32;
/// `Eterm erts_bs_put_float(ErlBitsState *, Process *, Eterm, Uint, int)`.
pub type ErtsBsPutFloatFn = extern "C" fn(
    *mut u64,
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    u64,
    i32,
) -> arinsal_term::Term;
/// `int erts_bs_put_integer_be(ErlBitsState *, Eterm, Uint)`.
pub type ErtsBsPutIntegerBeFn = extern "C" fn(*mut u64, arinsal_term::Term, u64) -> i32;
/// `int erts_bs_put_integer_le(ErlBitsState *, Eterm, Uint)`.
pub type ErtsBsPutIntegerLeFn = extern "C" fn(*mut u64, arinsal_term::Term, u64) -> i32;
/// `void erts_bs_put_string(ErlBitsState *, byte *, Uint)`.
pub type ErtsBsPutStringFn = extern "C" fn(*mut u64, *const u8, u64);
/// `int erts_bs_put_utf16(ErlBitsState *, Eterm, Uint)`.
pub type ErtsBsPutUtf16Fn = extern "C" fn(*mut u64, arinsal_term::Term, u64) -> i32;
/// `ErlSubBits *erts_bs_start_match_3(Process *, Eterm)`.
pub type ErtsBsStartMatch3Fn =
    unsafe extern "C" fn(*mut crate::ProcessHeader, arinsal_term::Term) -> *mut u64;
/// `Eterm erts_bsl(Process *p, Eterm arg1, Eterm arg2)`.
pub type ErtsBslFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `Eterm erts_bsr(Process *p, Eterm arg1, Eterm arg2)`.
pub type ErtsBsrFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `Eterm erts_build_sub_bitstring(Eterm **, Eterm, const BinRef *, const byte *, Uint, Uint)`.
pub type ErtsBuildSubBitstringFn =
    extern "C" fn(*mut *mut u64, u64, *const u64, *const u8, u64, u64) -> arinsal_term::Term;
/// `Eterm erts_bxor(Process *p, Eterm arg1, Eterm arg2)`.
pub type ErtsBxorFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `ErtsCodePtr erts_call_nif_early(Process *c_p, const ErtsCodeInfo *ci)`.
pub type ErtsCallNifEarlyFn = extern "C" fn(
    *mut crate::ProcessHeader,
    *const crate::common::beam_asm_h::ErtsCodeInfo,
) -> usize;
/// `void erts_call_trace_return(Process *, const ErtsCodeInfo *, Eterm, Eterm)`.
pub type ErtsCallTraceReturnFn =
    extern "C" fn(*mut crate::ProcessHeader, *const core::ffi::c_void, Term, Term);
/// `int erts_cmp_atoms(Eterm, Eterm)`.
pub type ErtsCmpAtomsFn = extern "C" fn(arinsal_term::Term, arinsal_term::Term) -> i32;
/// `int erts_cmp_bits(const byte *, Uint, const byte *, Uint, Uint)`.
pub type ErtsCmpBitsFn = extern "C" fn(*const u8, u64, *const u8, u64, u64) -> i32;
/// `Sint erts_cmp_compound(Eterm, Eterm, int exact, int eq_only)`.
pub type ErtsCmpCompoundFn =
    extern "C" fn(arinsal_term::Term, arinsal_term::Term, i32, i32) -> isize;
/// `void erts_continue_exit_process(Process *p)`.
pub type ErtsContinueExitProcessFn = extern "C" fn(*mut crate::ProcessHeader);
/// `void erts_do_exit_process(Process *p, Eterm reason)`.
pub type ErtsDoExitProcessFn = extern "C" fn(*mut crate::ProcessHeader, Term);
/// `int erts_garbage_collect_nobump(Process *p, Uint need, Eterm *objv, int nobj, int fcalls)`.
pub type ErtsGarbageCollectNobumpFn =
    extern "C" fn(*mut crate::ProcessHeader, usize, *mut u64, i32, i32) -> i32;
/// `Eterm erts_gc_after_bif_call_lhf(Process *p, ErlHeapFragment *live_hf_end, Eterm result, Eterm *regs, Uint arity)`.
pub type ErtsGcAfterBifCallLhfFn = extern "C" fn(
    *mut crate::ProcessHeader,
    usize,
    arinsal_term::Term,
    *mut arinsal_term::Term,
    u64,
) -> arinsal_term::Term;
/// `Eterm erts_gc_new_map(Process *, Eterm *, Uint, Uint, const Eterm *)`.
pub type ErtsGcNewMapFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut Term, u64, u64, *const Term) -> Term;
/// `Eterm erts_gc_update_map_assoc(Process *, Eterm *, Uint, Uint, const Eterm *)`.
pub type ErtsGcUpdateMapAssocFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut Term, u64, u64, *const Term) -> Term;
/// `Eterm erts_gc_update_map_exact(Process *, Eterm *, Uint, Uint, const Eterm *)`.
pub type ErtsGcUpdateMapExactFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut Term, u64, u64, *const Term) -> Term;
/// `BeamInstr erts_generic_breakpoint(Process *c_p, ErtsCodeInfo *ci, Eterm *reg)`.
pub type ErtsGenericBreakpointFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut arinsal_term::ErtsCodeInfo, *mut u64) -> usize;
/// `void erts_hibernate(Process *c_p, Eterm *reg, int arity)`.
pub type ErtsHibernateFn = extern "C" fn(*mut crate::ProcessHeader, *mut u64, i32);
/// `int erts_int_div_rem(Process *p, Eterm arg1, Eterm arg2, Eterm *q, Eterm *r)`.
pub type ErtsIntDivRemFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
    *mut arinsal_term::Term,
    *mut arinsal_term::Term,
) -> i32;
/// `Uint erts_line_breakpoint_hit__cleanup(Eterm *regs, UWord *stk)`.
pub type ErtsLineBreakpointHitCleanupFn = unsafe extern "C" fn(*mut u64, *mut u64) -> u64;
/// `const Export *erts_line_breakpoint_hit__prepare_call(Process *c_p, ErtsCodePtr pc, Uint live, Eterm *regs, UWord *stk)`.
pub type ErtsLineBreakpointHitPrepareCallFn =
    unsafe extern "C" fn(*mut crate::ProcessHeader, u64, u64, *mut u64, *mut u64) -> u64;
/// `Eterm erts_maps_put(Process *, Eterm, Eterm, Eterm)`.
pub type ErtsMapsPutFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `int erts_maps_update(Process *, Eterm, Eterm, Eterm, Eterm *)`.
pub type ErtsMapsUpdateFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
    arinsal_term::Term,
    *mut arinsal_term::Term,
) -> i32;
/// Beyond erts (docs/runtime/maps-in-place-update.md): [`ErtsMapsPutFn`] of a linear fun's
/// update, with a pointer to its return-address offset and `ErlFunEntry`.
pub type ErtsMapsPutLinearFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
    arinsal_term::Term,
    *const Term,
) -> arinsal_term::Term;
/// Beyond erts: [`ErtsMapsUpdateFn`] of a linear fun's update; see [`ErtsMapsPutLinearFn`].
pub type ErtsMapsUpdateLinearFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
    arinsal_term::Term,
    *mut arinsal_term::Term,
    *const Term,
) -> i32;
/// Beyond erts: a linear fun's `maps:put/3` or `maps:update/3`, called by
/// `call_light_bif_shared` as a BIF (`c_p, reg, I`). That fragment does not touch the fifth
/// argument register up to the call, so the BIF receives the caller operands there. The
/// fourth is what the fragment leaves in its register (the BIF on
/// x86-64, the export on arm64).
pub type LinearBif = extern "C" fn(
    *mut crate::ProcessHeader,
    *mut Term,
    arinsal_term::ErtsCodePtr,
    usize,
    *const Term,
) -> Term;
/// `Eterm erts_mixed_div(Process *p, Eterm arg1, Eterm arg2)`.
pub type ErtsMixedDivFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `Eterm erts_mixed_minus(Process *p, Eterm arg1, Eterm arg2)`.
pub type ErtsMixedMinusFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `Eterm erts_mixed_plus(Process *p, Eterm arg1, Eterm arg2)`.
pub type ErtsMixedPlusFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `Eterm erts_mixed_times(Process *p, Eterm arg1, Eterm arg2)`.
pub type ErtsMixedTimesFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
) -> arinsal_term::Term;
/// `void erts_msgq_recv_marker_bind(Process *c_p, Eterm insert_id, Eterm bind_id)`.
pub type ErtsMsgqRecvMarkerBindFn =
    extern "C" fn(*mut crate::ProcessHeader, arinsal_term::Term, arinsal_term::Term);
/// `void erts_msgq_recv_marker_clear(Process *c_p, Eterm id)`.
pub type ErtsMsgqRecvMarkerClearFn = extern "C" fn(*mut crate::ProcessHeader, arinsal_term::Term);
/// `Eterm erts_msgq_recv_marker_insert(Process *c_p)`.
pub type ErtsMsgqRecvMarkerInsertFn =
    extern "C" fn(*mut crate::ProcessHeader) -> arinsal_term::Term;
/// `void erts_msgq_recv_marker_set_save(Process *c_p, Eterm id)`.
pub type ErtsMsgqRecvMarkerSetSaveFn = extern "C" fn(*mut crate::ProcessHeader, arinsal_term::Term);
/// `void erts_msgq_set_save_next(Process *c_p)`.
pub type ErtsMsgqSetSaveNextFn = extern "C" fn(*mut crate::ProcessHeader);
/// `Eterm erts_mul_add(Process *p, Eterm arg1, Eterm arg2, Eterm arg3, Eterm *pp)`.
pub type ErtsMulAddFn = extern "C" fn(
    *mut crate::ProcessHeader,
    arinsal_term::Term,
    arinsal_term::Term,
    arinsal_term::Term,
    *mut arinsal_term::Term,
) -> arinsal_term::Term;
/// `Eterm erts_pd_hash_get(Process *p, Eterm id)`.
pub type ErtsPdHashGetFn =
    extern "C" fn(*mut crate::ProcessHeader, arinsal_term::Term) -> arinsal_term::Term;
/// `Eterm erts_pd_hash_get_with_hx(Process *p, erts_ihash_t hx, Eterm id)`.
pub type ErtsPdHashGetWithHxFn =
    extern "C" fn(*mut crate::ProcessHeader, u64, arinsal_term::Term) -> arinsal_term::Term;
/// `ErtsCodePtr erts_printable_return_address(Process *p, Eterm *E)`.
pub type ErtsPrintableReturnAddressFn =
    extern "C" fn(*const crate::ProcessHeader, *const u64) -> usize;
/// `int erts_proc_sig_receive_helper(Process *c_p, int fcalls, int neg_o_reds, ErtsMessage **msgpp, int *get_outp)`.
pub type ErtsProcSigReceiveHelperFn =
    extern "C" fn(*mut crate::ProcessHeader, i32, i32, *mut u64, *mut i32) -> i32;
/// `void *erts_psd_get(Process *p, int ix)`.
pub type ErtsPsdGetFn = extern "C" fn(*mut crate::ProcessHeader, i32) -> *mut core::ffi::c_void;
/// `void erts_sanitize_freason(Process *c_p, Eterm exc)`.
pub type ErtsSanitizeFreasonFn = extern "C" fn(*mut crate::ProcessHeader, Term);
/// `Process *erts_schedule(ErtsSchedulerData *esdp, Process *p, int calls)`.
pub type ErtsScheduleFn = extern "C" fn(
    *mut core::ffi::c_void,
    *mut crate::ProcessHeader,
    i32,
) -> *mut crate::ProcessHeader;
/// `Uint64 erts_timestamp_millis(void)`.
pub type ErtsTimestampMillisFn = extern "C" fn() -> u64;
/// `void erts_trace_return(Process *, ErtsCodeMFA *, Eterm, ErtsTracer, Eterm)`.
pub type ErtsTraceReturnFn =
    extern "C" fn(*mut crate::ProcessHeader, *mut arinsal_term::ErtsCodeMfa, Term, Term, Term);
/// `Eterm erts_trapping_length_1(Process *p, Eterm *args)`.
pub type ErtsTrappingLength1Fn =
    extern "C" fn(*mut crate::ProcessHeader, *mut arinsal_term::Term) -> arinsal_term::Term;
/// `Eterm erts_unary_minus(Process *p, Eterm arg1)`.
pub type ErtsUnaryMinusFn =
    extern "C" fn(*mut crate::ProcessHeader, arinsal_term::Term) -> arinsal_term::Term;
/// `const Export *fixed_apply(Process *p, Eterm *reg, Uint arity, ErtsCodePtr I, Uint flags)`.
pub type FixedApplyFn = extern "C" fn(
    *mut crate::ProcessHeader,
    *mut u64,
    u64,
    u64,
    u64,
) -> Option<&'static arinsal_term::ExportEntry>;
/// `Eterm get_map_element(Eterm map, Eterm key)`.
pub type GetMapElementFn = extern "C" fn(Term, Term) -> Term;
/// `Eterm get_map_element_hash(Eterm map, Eterm key, erts_ihash_t hx)`.
pub type GetMapElementHashFn = extern "C" fn(Term, Term, u64) -> Term;
/// `ErtsCodePtr get_on_load_address(Process *, Eterm)`.
pub type GetOnLoadAddressFn = extern "C" fn(*mut crate::ProcessHeader, Term) -> usize;
/// `ErtsCodePtr handle_error(Process *c_p, ErtsCodePtr pc, Eterm *reg, const ErtsCodeMFA *bif_mfa)`.
pub type HandleErrorFn = extern "C" fn(
    *mut crate::ProcessHeader,
    usize,
    *mut u64,
    *const arinsal_term::ErtsCodeMfa,
) -> usize;
/// `static void i_emit_nyi(char *msg)`.
pub type IEmitNyiFn = extern "C" fn(*const core::ffi::c_char);
/// `int raw_raise(Eterm stacktrace, Eterm exc_class, Eterm value, Process *c_p)`.
pub type RawRaiseFn = extern "C" fn(
    arinsal_term::Term,
    arinsal_term::Term,
    arinsal_term::Term,
    *mut crate::ProcessHeader,
) -> i32;
/// `void save_calls(Process *p, const Export *)`.
pub type SaveCallsFn = extern "C" fn(*mut crate::ProcessHeader, usize);
/// `Eterm send_2(Process *, Eterm *, ErtsCodePtr)` (bif.h, the `send/2` BIF entry).
pub type Send2Fn = extern "C" fn(
    *mut crate::ProcessHeader,
    *mut arinsal_term::Term,
    arinsal_term::ErtsCodePtr,
) -> arinsal_term::Term;
/// `ErtsCodeMFA *ubif2mfa(void *uf)`.
pub type Ubif2mfaFn = extern "C" fn(*const core::ffi::c_void) -> *const arinsal_term::ErtsCodeMfa;
