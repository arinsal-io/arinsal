//! Checked raw-term access needed by native BIF bodies.
//!
//! Port of erts/emulator/beam/erl_term.h (typed term accessors) and
//! erts/emulator/beam/erl_bif_lists.c (append/reverse heap loops), OTP-29.1.1. Heap terms passed
//! here are live in the running process and stay unmoved until the accessor returns.

use arinsal_term::{Term, raw::Cons};
use num_bigint::BigInt;

/// `lists_append_onheap` / `lists_append_alloc`: copy one bounded list chunk and advance
/// `result_cdr` exactly as the C loop does.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_append_onheap, lists_append_alloc), OTP-29.1.1.
pub(crate) fn append_copy_cells(
    result_cdr: &mut usize,
    iterator: &mut Term,
    destination: *mut u64,
    max_cells: usize,
) -> usize {
    // SAFETY: callers pass a live HAlloc region or a bounded unused process-heap window with
    // at least `2 * max_cells` words; `result_cdr` points to the result field or a CDR slot
    // already allocated by this BIF. The source list remains live for the duration of the call.
    let end = unsafe { destination.add(max_cells * 2) };
    let mut alloc_top = destination;
    let mut copied = 0;
    while alloc_top < end {
        let Ok(cons) = Cons::try_from(*iterator) else {
            break;
        };
        let head = cons.head();
        let next = cons.tail();
        // SAFETY: the span and open result CDR are covered by the function contract above.
        unsafe {
            (*(*result_cdr as *mut u64)) = alloc_top as u64 | 1;
            *result_cdr = alloc_top.add(1) as usize;
            alloc_top.write(head.tagged_word());
            alloc_top = alloc_top.add(2);
        }
        *iterator = next;
        copied += 1;
    }
    copied
}

/// Terminate the partial list or attach its final tail through the current `result_cdr`.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_append_onheap, lists_append_alloc), OTP-29.1.1.
pub(crate) fn append_finish(result_cdr: &mut usize, tail: Term) {
    // SAFETY: `result_cdr` points to the result field or a CDR slot in the live partial list.
    unsafe { (*(*result_cdr as *mut u64)) = tail.tagged_word() };
}

/// Copy a bounded chunk of the input list onto the reverse tail.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_onheap, lists_reverse_alloc), OTP-29.1.1.
pub(crate) fn lists_reverse_copy(
    mut list: Term,
    mut tail: u64,
    destination: *mut u64,
    max_cells: usize,
) -> (Term, u64, usize) {
    // SAFETY: callers pass a live HAlloc region or an unused process-heap window with at least
    // `2 * max_cells` words. The source list and tail remain live and unmoved during the copy.
    let end = unsafe { destination.add(max_cells * 2) };
    let mut alloc_top = destination;
    let mut copied = 0;
    while alloc_top < end {
        let Ok(cons) = Cons::try_from(list) else {
            break;
        };
        let head = cons.head();
        list = cons.tail();
        // SAFETY: `alloc_top` and its second word lie in the reserved destination span.
        unsafe {
            alloc_top.write(head.tagged_word());
            alloc_top.add(1).write(tail);
            tail = (alloc_top as u64) | 1;
            alloc_top = alloc_top.add(2);
        }
        copied += 1;
    }
    (list, tail, copied)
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
    big_integer(term)
}

fn big_integer(term: Term) -> Option<BigInt> {
    // SAFETY: BIF arguments are rooted in the running process heap for the whole call.
    unsafe { term.big_ref() }.map(|value| value.to_bigint())
}

/// The IEEE 754 value of a live float term.
pub(crate) fn float(term: Term) -> Option<f64> {
    // SAFETY: BIF arguments are rooted in the running process heap for the whole call.
    unsafe { term.float_ref() }.map(|value| value.get())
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
pub(crate) fn bset_proc_dirty_psflg(c_p: &mut crate::Process, flag: u32) {
    use arinsal_sched::psflg;
    // SAFETY: `PROCESS_STATE_OFFSET` is `offsetof(Process, state)`; `c_p` is a live process.
    let state = unsafe {
        &*std::ptr::from_mut(c_p)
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

/// The process whose heap is `heap`: `Process` is `repr(C)` with `heap` first, as erts'
/// `Process` starts at the same address as the native prefix `call_nif` receives.
pub(crate) fn process_from_heap(
    heap: &mut arinsal_term::ProcessHeap,
) -> Option<&mut crate::Process> {
    crate::native_hooks::process_from_header(std::ptr::from_mut(heap).cast())
}

/// `c_p` of `esdp->current_nif` on a normal scheduler.
pub(crate) fn current_nif_proc<'a>(c_p: *mut crate::Process) -> Option<&'a mut crate::Process> {
    // SAFETY: `beam_jit_call_nif` sets `c_p` to the process it runs for the span of the NIF
    // call on this thread; the NIF code runs inside that call.
    unsafe { c_p.as_mut() }
}

/// `esdp->registers->x_reg_array` of the running NIF call.
pub(crate) fn current_nif_reg<'a>(reg: *mut Term, len: usize) -> &'a mut [Term] {
    // SAFETY: the register array the NIF call was entered with, live for the call.
    unsafe { std::slice::from_raw_parts_mut(reg, len) }
}

/// The dirty shadow process of the running dirty NIF call.
pub(crate) fn shadow_heap<'a>(
    shadow: *mut arinsal_term::ProcessHeap,
) -> &'a mut arinsal_term::ProcessHeap {
    // SAFETY: the dirty job's shadow heap, live for the span of the dirty NIF call.
    unsafe { &mut *shadow }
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
