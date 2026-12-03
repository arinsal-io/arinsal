//! Checked raw-term access needed by native BIF bodies.
//!
//! Port of erts/emulator/beam/erl_term.h (typed term accessors) and
//! erts/emulator/beam/erl_bif_lists.c (append/reverse heap loops), OTP-29.1.1. Heap terms passed
//! here are live in the running process and stay unmoved until the accessor returns.

use super::erl_bif_lists::{AppendContext, SubtractContext};
use arinsal_etf::BigInt;
use arinsal_term::Term;

/// Save and clear the heap fragment and off-heap lists of a process-bound tracer callback.
// Port of erts/emulator/beam/erl_nif.c:5431-5450 (erts_nif_call_function), OTP-29.1.1.
pub(super) fn save_nif_heap(c_p: *mut crate::Process) -> arinsal_term::NifCallSaved {
    // SAFETY: the trace caller holds MAIN and the borrow ends before entering the callback.
    unsafe { (*c_p).heap.begin_nif_call() }
}

/// Discard the callback's transient heap allocations and restore the caller's heap state.
// Port of erts/emulator/beam/erl_nif.c:5461-5473 (erts_nif_call_function), OTP-29.1.1.
pub(super) fn restore_nif_heap(c_p: *mut crate::Process, saved: arinsal_term::NifCallSaved) {
    // SAFETY: the trace caller holds MAIN and the callback has flushed its environment.
    unsafe { (*c_p).heap.end_nif_call(saved) }
}

/// Cache heap cursors for a callback on a MAIN-locked process.
// Port of erts/emulator/beam/erl_nif.c:249-282 (erts_pre_nif), OTP-29.1.1.
pub(super) fn erts_pre_nif(
    c_p: *mut crate::Process,
    library: &arinsal_nif::NifLibrary,
    tracee: *const std::ffi::c_void,
) -> arinsal_nif::ErlNifEnv {
    // SAFETY: MAIN covers construction of the env, and only its raw heap pointer survives it.
    unsafe { library.pre_nif(&raw mut (*c_p).heap, tracee) }
}

/// Set the MFA for error handling before calling the NIF.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:634 (beam_jit_call_nif), OTP-29.1.1.
pub(crate) fn set_nif_current(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    codemfa: *const arinsal_term::ErtsCodeMfa,
) {
    // SAFETY: BeamAsm passes the live, MAIN-locked process with its register state spilled.
    unsafe { (*c_p).current = codemfa.cast() };
}

/// MAIN-protected heap used to build the load error term after the NIF callback returns.
// Port of erts/emulator/beam/erl_nif.c (load_nif_error), OTP-29.1.1.
pub(super) fn load_nif_heap<'a>(c_p: *mut crate::Process) -> &'a mut arinsal_term::ProcessHeap {
    // SAFETY: the live caller holds MAIN and the load error builder is the sole heap borrower.
    unsafe { &mut (*c_p).heap }
}

/// Read `c_p->common.id`, initialized before the process was published.
// Port of erts/emulator/beam/erl_nif.c (execution_state, enif_self), OTP-29.1.1.
pub(super) fn nif_process_id(c_p: *const crate::Process) -> Term {
    // SAFETY: the caller keeps the process alive and common.id is immutable.
    crate::native_hooks::from_raw(unsafe { (*c_p).heap.abi.self_pid })
}

/// Read the live calling process's runtime for NIF code publication.
// Port of erts/emulator/beam/erl_nif.c (erts_load_nif), OTP-29.1.1.
pub(super) fn load_nif_runtime(c_p: *const crate::Process) -> &'static crate::process::Runtime {
    // SAFETY: the caller holds MAIN on the live process and runtime is immutable.
    unsafe { (*c_p).runtime }
}

// Port of erts/emulator/beam/erl_nif.c:1023 (enif_send, env->tracee), OTP-29.1.1.
pub(super) fn with_nif_tracee<R>(
    tracee: *const std::ffi::c_void,
    f: impl FnOnce(&crate::erl_process::Process<crate::Process>) -> R,
) -> R {
    assert!(!tracee.is_null());
    // SAFETY: only the synchronous tracer call initializes env->tracee, from a live process
    // borrowed until the NIF returns. enif_send does not let the reference escape the call.
    f(unsafe { &*tracee.cast::<crate::erl_process::Process<crate::Process>>() })
}

// SAFETY: a context lives on the BIF's stack or in the magic binary of its trap state, which only
// the owning process reaches, on one scheduler thread at a time (see `TrapContext`).
unsafe impl Sync for AppendContext {}
// SAFETY: as for `AppendContext`.
unsafe impl Sync for SubtractContext {}

/// `*result_cdr = make_list(hp); CAR(hp) = value`, then the new `result_cdr`, `&CDR(hp)`.
///
/// Contract: `hp[0..2]` is reserved by the running BIF and `result_cdr` is the address of the
/// context's result field or of the open CDR slot of the cell linked before.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_append_onheap, lists_append_alloc,
// subtract_naive_rhs, subtract_set_finish), OTP-29.1.1.
#[inline(always)]
pub(crate) fn link_cell(result_cdr: usize, hp: *mut u64, value: Term) -> usize {
    // SAFETY: the contract above.
    unsafe {
        (result_cdr as *mut u64).write(hp.wrapping_byte_add(1) as u64);
        hp.write(value.tagged_word());
    }
    hp.wrapping_add(1) as usize
}

/// `*result_cdr = tail`, under the [`link_cell`] contract.
// Port of erts/emulator/beam/erl_bif_lists.c (append, subtract), OTP-29.1.1.
#[inline(always)]
pub(crate) fn set_result_cdr(result_cdr: usize, tail: Term) {
    // SAFETY: the contract above.
    unsafe { (result_cdr as *mut u64).write(tail.tagged_word()) };
}

/// `CONS(hp, car, cdr)`; `hp[0..2]` is reserved by the running BIF.
// Port of erts/emulator/beam/erl_term.h (CONS), OTP-29.1.1.
#[inline(always)]
pub(crate) fn cons(hp: *mut u64, car: Term, cdr: Term) -> Term {
    // SAFETY: the contract above.
    unsafe {
        hp.write(car.tagged_word());
        hp.add(1).write(cdr.tagged_word());
    }
    crate::native_hooks::from_raw(hp.wrapping_byte_add(1) as u64)
}

/// Read an Erlang term pointer passed through the NIF C ABI.
pub(crate) fn nif_term(term: *const Term) -> Option<Term> {
    if term.is_null() {
        return None;
    }
    // SAFETY: the NIF API requires its pid and port arguments to remain readable for the call.
    Some(unsafe { *term })
}

/// Write an Erlang term through a NIF C ABI output pointer.
pub(crate) fn put_nif_term(out: *mut Term, value: Term) {
    if !out.is_null() {
        // SAFETY: the NIF API requires a non-null output pointer to be writable for the call.
        unsafe { *out = value };
    }
}

/// Copy the first `N` terms and the arity of a live tuple.
pub(crate) fn tuple_prefix<const N: usize>(term: Term) -> Option<(usize, [Term; N])> {
    // SAFETY: callers pass a BIF argument rooted in the running process heap, which stays live
    // and unmoved until the BIF returns.
    let tuple = unsafe { term.tuple_ref() }?;
    let mut prefix = [Term::NIL; N];
    for (index, slot) in prefix.iter_mut().enumerate() {
        let Some(element) = tuple.get(index) else {
            break;
        };
        *slot = element;
    }
    Some((tuple.len(), prefix))
}

/// The integer represented by a small integer or live bignum.
pub(crate) fn integer(term: Term) -> Option<BigInt> {
    if let Some(value) = term.as_small() {
        return Some(BigInt::from(value));
    }
    arinsal_term::raw::with_bignum_digits(term, |digits, negative| {
        BigInt::from_digits(digits.to_vec(), negative)
    })
}

/// Check the float header before the caller reads the double.
// Port of erts/emulator/beam/erl_term.h (is_float, GET_DOUBLE), OTP-29.1.1.
#[inline]
pub(crate) fn float_ref(term: &Term) -> Option<arinsal_term::FloatRef<'_>> {
    // SAFETY: BIF arguments are rooted in the running process heap for the whole call.
    unsafe { term.float_ref() }
}

/// Arity of a local or exported function term.
pub(crate) fn fun_arity(term: Term) -> Option<u32> {
    term.fun_arity().map(u32::from)
}

/// `is_not_any_fun`: reject non-fun terms before `fun_val` reads the heap object.
// Port of erts/emulator/beam/erl_term.h (`is_any_fun`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_not_any_fun(term: Term) -> bool {
    term.fun_arity().is_none()
}

/// `fun_val`: the beginning of the validated `ErlFunThing`.
// Port of erts/emulator/beam/erl_term.h (`fun_val`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn fun_val(term: Term) -> *const u64 {
    // SAFETY: the caller first used `is_not_any_fun`; the BIF argument's heap stays live for the
    // whole native call.
    unsafe { term.raw_ptr() }
}

/// `is_local_fun(funp)`: `ErlFunThing.thing_word` has no external-fun kind bit.
// Port of erts/emulator/beam/erl_fun.h:89-91, OTP-29.1.1.
#[inline(always)]
pub(crate) fn is_local_fun(funp: *const u64) -> bool {
    // SAFETY: `funp` is returned by `fun_val` for a live fun argument.
    unsafe { *funp >> 24 & 1 == 0 }
}

/// `fun_arity(funp)` from the validated `ErlFunThing` header.
// Port of erts/emulator/beam/erl_fun.h:93-96, OTP-29.1.1.
#[inline(always)]
pub(crate) fn fun_arity_from(funp: *const u64) -> u8 {
    // SAFETY: `funp` is returned by `fun_val` for a live fun argument.
    unsafe { ((*funp >> 8) & 0xff) as u8 }
}

/// `fun_num_free(funp)` from the validated `ErlFunThing` header.
// Port of erts/emulator/beam/erl_fun.h:95-96, OTP-29.1.1.
#[inline(always)]
pub(crate) fn fun_num_free(funp: *const u64) -> usize {
    // SAFETY: `funp` is returned by `fun_val` for a live fun argument.
    unsafe { ((*funp >> 16) & 0xff) as usize }
}

/// `funp->entry.fun` for a local fun.
// Port of erts/emulator/beam/erl_fun.h (`ErlFunThing.entry.fun`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn local_fun_entry(funp: *const u64) -> &'static arinsal_term::FunEntry {
    // SAFETY: local funs store a permanent `ErlFunEntry` pointer in word one.
    unsafe { &*(*funp.add(1) as *const arinsal_term::FunEntry) }
}

/// `funp->entry.exp` for an external fun.
// Port of erts/emulator/beam/erl_fun.h (`ErlFunThing.entry.exp`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn export_fun_entry(funp: *const u64) -> &'static arinsal_term::ExportEntry {
    // SAFETY: external funs store a permanent `Export` pointer in word one.
    unsafe { &*(*funp.add(1) as *const arinsal_term::ExportEntry) }
}

/// `funp->env[index]` for a local fun.
// Port of erts/emulator/beam/erl_fun.h (`ErlFunThing.env`), OTP-29.1.1.
#[inline(always)]
pub(crate) fn fun_env_at(funp: *const u64, index: usize) -> Term {
    // SAFETY: `fun_num_free` gives the initialized environment size, and callers index below it.
    crate::native_hooks::from_raw(unsafe { *funp.add(index + 2) })
}

/// The `ErtsCodeMFA` at `address`: inside the `ErtsCodeInfo` of loaded native code or of an
/// `ErtsNifBeamStub`.
// Port of erts/emulator/beam/code_ix.h (erts_code_to_codemfa), OTP-29.1.1.
pub(crate) fn code_mfa(address: usize) -> &'static arinsal_term::ErtsCodeMfa {
    // SAFETY: callers pass the MFA of an `ErtsCodeInfo` that stays allocated while its code
    // runs: module code until purge, an `ErtsNifBeamStub` until load_nif_3rd_finisher.
    unsafe { &*(address as *const arinsal_term::ErtsCodeMfa) }
}

/// The `ErtsCodeInfo` at `ci`: in front of loaded native code.
pub(crate) fn code_info(ci: usize) -> &'static arinsal_beamasm::common::beam_asm_h::ErtsCodeInfo {
    // SAFETY: callers pass the `ErtsCodeInfo` of a function of a loaded module, which stays
    // allocated until the module is purged.
    unsafe { &*(ci as *const arinsal_beamasm::common::beam_asm_h::ErtsCodeInfo) }
}

/// The export entry whose `info` is at `ci` (`ErtsContainerStruct(ci, Export, info)`).
pub(crate) fn export_of_info(ci: usize) -> &'static arinsal_term::ExportEntry {
    // SAFETY: callers pass the address of an `Export.info`, the field at `EXPORT_INFO_OFFSET`
    // of an export entry, which the export table never frees.
    unsafe {
        &*((ci - arinsal_term::EXPORT_INFO_OFFSET as usize) as *const arinsal_term::ExportEntry)
    }
}

/// The NIF function signature of `ErlNifFunc.fptr`.
pub(crate) type NifFptr = arinsal_nif::NifFn;

/// The NIF function a `call_nif` sequence calls (`Func` of erts).
pub(crate) fn nif_fptr(fp: usize) -> Option<NifFptr> {
    // SAFETY: `fp` is the `Func` word beamasm_emit_call_nif wrote: an `ErlNifFunc.fptr` of a
    // loaded library or a static_schedule_dirty_*_nif function, both with the NIF signature.
    unsafe { std::mem::transmute::<usize, Option<NifFptr>>(fp) }
}

/// A reference to the `struct erl_module_nif` a `call_nif` sequence was built with.
pub(crate) fn nif_mod(nif_mod: usize) -> std::sync::Arc<crate::natives::nif::ModuleNif> {
    let pointer = nif_mod as *const crate::natives::nif::ModuleNif;
    // SAFETY: `call_nif` code carries `Arc::as_ptr` of the library loaded into its module
    // instance, which MODULE_NIFS keeps until the instance is purged; purged code is not run,
    // so the count is above zero while the code calls in.
    unsafe {
        std::sync::Arc::increment_strong_count(pointer);
        std::sync::Arc::from_raw(pointer)
    }
}

/// Take back the `dynlib_refc` reference an `ErtsNativeFunc.m` holds (`nfunc_cleanup_nif_mod`).
pub(crate) fn nif_mod_from_raw(m: usize) -> std::sync::Arc<crate::natives::nif::ModuleNif> {
    // SAFETY: `m` was produced by `Arc::into_raw` in erl_nif.c `schedule()` and is taken back
    // once, when the wrapper is restored or destroyed (the caller zeroes `m`).
    unsafe { std::sync::Arc::from_raw(m as *const crate::natives::nif::ModuleNif) }
}

/// Take the `Arc<ModuleNif>` reference owned by one pending NIF load finisher.
pub(crate) fn nif_mod_from_code_barrier(
    data: *mut (),
) -> std::sync::Arc<crate::natives::nif::ModuleNif> {
    // SAFETY: `data` is the strong reference transferred with `Arc::into_raw` when this code
    // barrier finisher was scheduled; each finisher takes that reference exactly once.
    unsafe { std::sync::Arc::from_raw(data.cast()) }
}

/// `erts_atomic32_read_bset_nob(&proc->state, DIRTY_CPU_PROC | DIRTY_IO_PROC, flag)`.
// Port of erts/emulator/beam/erl_nif.c:3466 (static_schedule_dirty_nif), OTP-29.1.1.
pub(crate) fn bset_proc_dirty_psflg(c_p: *mut crate::Process, flag: u32) {
    use arinsal_sched::psflg;
    // SAFETY: `PROCESS_STATE_OFFSET` is `offsetof(Process, state)`; `c_p` is a live process.
    let state = unsafe {
        &*c_p
            .cast::<u8>()
            .add(crate::PROCESS_STATE_OFFSET)
            .cast::<std::sync::atomic::AtomicU32>()
    };
    let _ = state.fetch_update(
        std::sync::atomic::Ordering::AcqRel,
        std::sync::atomic::Ordering::Acquire,
        |word| Some((word & !(psflg::DIRTY_CPU_PROC | psflg::DIRTY_IO_PROC)) | flag),
    );
}

/// `c_p->current` while MAIN is held.
// Port of erts/emulator/beam/erl_nif.c:386 (schedule), OTP-29.1.1.
pub(crate) fn nfunc_current(c_p: *const crate::Process) -> *const arinsal_term::ErtsCodeMfa {
    // SAFETY: the live caller holds MAIN and reads only the current MFA.
    unsafe { (*c_p).heap.abi.current.cast() }
}

/// `ERTS_PSD_NFUNC_TRAP_WRAPPER` is part of the real process's specific data.
// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_get_proc_nfunc), OTP-29.1.1.
pub(crate) fn nfunc_psd<'a>(
    c_p: *mut crate::Process,
) -> &'a mut std::sync::atomic::AtomicPtr<crate::proc_create::raw::ErtsPSD> {
    // SAFETY: the caller holds MAIN and exclusively accesses this process's PSD slot.
    unsafe { &mut (*c_p).psd }
}

/// The continuation in the RA-layout Erlang stack frame above the scheduled NIF.
// Port of erts/emulator/beam/erl_nif.c:383 (schedule, erts_inspect_frame), OTP-29.1.1.
pub(super) fn nfunc_caller(c_p: *mut crate::Process) -> usize {
    // SAFETY: the normal or dirty caller holds real MAIN and the current frame is live.
    unsafe {
        let abi = &raw const (*c_p).heap.abi;
        if (*abi).stop < (*abi).hend {
            (*abi).stop.read() as usize
        } else {
            0
        }
    }
}

/// Project the fields written by `erts_nfunc_schedule` on its used process.
// Port of erts/emulator/beam/erl_nfunc_sched.c (erts_nfunc_schedule), OTP-29.1.1.
pub(super) fn used_proc<'a>(proc: *mut crate::Process) -> crate::erl_nfunc_sched::UsedProc<'a> {
    // SAFETY: the caller owns the dirty shadow or holds MAIN on the real process.
    unsafe {
        crate::erl_nfunc_sched::UsedProc {
            i: &mut (*proc).heap.abi.i,
            arity: &mut (*proc).heap.abi.arity,
            freason: &mut (*proc).heap.abi.exc.freason,
        }
    }
}

/// Restore the current MFA saved in the process's native trampoline.
// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_nfunc_restore), OTP-29.1.1.
pub(super) fn nfunc_restore_current(
    c_p: *mut crate::Process,
    ep: &mut crate::erl_nfunc_sched::ErtsNativeFunc,
) {
    // SAFETY: the caller holds MAIN and the wrapper is disjoint from the MFA field.
    crate::erl_nfunc_sched::erts_nfunc_restore(unsafe { &mut (*c_p).heap.abi.current }, ep);
}

/// Give up the rest of the slice without charging it as executed Erlang work.
// Port of erts/emulator/beam/bif.h:99-104 (ERTS_VBUMP_ALL_REDS), OTP-29.1.1.
pub(crate) fn erts_vbump_all_reds(c_p: *mut crate::Process) {
    // SAFETY: the live caller owns the reduction budget and scheduler assignment under MAIN.
    unsafe {
        let fcalls = &mut (*c_p).heap.abi.fcalls;
        if *fcalls > 0 {
            (*c_p)
                .scheduler_data
                .erts_proc_sched_data(|esdp| esdp.add_virtual_reds(*fcalls as u32))
                .expect("erts_proc_sched_data: called on a scheduler thread");
        }
        *fcalls = 0;
    }
}

/// Charge the bounded message copy against the process's current reduction budget.
// Port of erts/emulator/beam/erl_nif.c:1007-1012 (enif_send), OTP-29.1.1.
pub(super) fn enif_send_bump_reds(c_p: *mut crate::Process, words: usize) {
    // SAFETY: the normal scheduler owns MAIN and the reduction and PSD fields are disjoint.
    unsafe {
        super::bif::bump_reds(
            &mut (*c_p).heap.abi.fcalls,
            &(*c_p).psd,
            (words / 64).min(4000) as i32,
        );
    }
}

/// The dirty shadow process of the running dirty NIF call.
pub(crate) fn shadow_heap<'a>(shadow: *mut crate::Process) -> &'a mut arinsal_term::ProcessHeap {
    // SAFETY: the dirty job's shadow heap, live for the span of the dirty NIF call.
    unsafe { &mut (*shadow).heap }
}

/// `(*fp)(env, argc, argv)` for the function word of an `ErtsNativeFunc`.
pub(crate) fn call_nif_fn(
    fp: usize,
    env: *mut arinsal_nif::ErlNifEnv,
    argc: std::ffi::c_int,
    argv: *const Term,
) -> Term {
    let Some(fp) = nif_fptr(fp) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    // SAFETY: `fp` is the NIF `enif_schedule_nif` scheduled; `env` and `argv` are the live
    // arguments the call_nif trampoline passed.
    unsafe { fp(env, argc, argv) }
}

/// `argv[0 .. argc]` of a NIF call.
pub(crate) fn nif_argv<'a>(argv: *const Term, argc: usize) -> &'a [Term] {
    if argc == 0 || argv.is_null() {
        return &[];
    }
    // SAFETY: a NIF passes a live array of `argc` terms.
    unsafe { std::slice::from_raw_parts(argv, argc) }
}
