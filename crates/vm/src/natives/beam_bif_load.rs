//! The module-table query BIFs and the literal-area copy checks of beam_bif_load.c.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (loaded_0, pre_loaded_0 via erts_preloaded,
//! module_loaded_1, check_old_code_1, erts_copy_literals_gc,
//! erts_check_copy_literals_gc_need, erts_check_copy_literals_gc_need_max_reds), OTP-29.1.1.

use crate::code_ix::erts_active_code_ix;
use crate::natives::bif::bif_badarg;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, HeapReservation, Term, TermBuilder, atoms};

/// `call_on_load_function/1` is lowered to `i_call_on_load_function` by BEAMASM.
// Port of erts/emulator/beam/beam_bif_load.c:793-800, OTP-29.1.1.
pub(crate) extern "C" fn call_on_load_function_1(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(bif_badarg(c_p))
}

/// `erlang:loaded/0`: every module with current or old code, consed in `module_code(i)` order.
// Port of erts/emulator/beam/beam_bif_load.c (loaded_0), OTP-29.1.1.
pub(crate) extern "C" fn loaded_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let mut process = crate::CP::bif_p(c_p);
    let code_ix = erts_active_code_ix();
    let modules = (0..crate::module::module_code_size(code_ix))
        .filter_map(|i| crate::module::module_code(i, code_ix))
        .filter(|entry| entry.curr().is_some() || entry.old().is_some());
    let count = modules.clone().count();
    if count == 0 {
        return crate::native_hooks::from_raw(Term::NIL.word());
    }
    let mut heap = crate::ProcessHeapHandle(process.heap_mut());
    let mut block = HeapReservation::new(&mut heap, count * 2);
    let mut builder = TermBuilder::new(&mut block);
    crate::native_hooks::from_raw(
        modules
            .fold(Term::NIL, |list, module| {
                builder.cons(Term::atom(module.module), list)
            })
            .word(),
    )
}

/// `erlang:pre_loaded/0`: the names of the preloaded modules (`sys_preloaded()`).
// Port of erts/emulator/beam/erl_init.c (erts_preloaded) called from bif.c (pre_loaded_0),
// OTP-29.1.1.
pub(crate) extern "C" fn pre_loaded_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let mut process = crate::CP::bif_p(c_p);
    const PRELOADED: [&str; 22] = [
        "persistent_term",
        "counters",
        "atomics",
        "erts_dirty_process_signal_handler",
        "erts_trace_cleaner",
        "erts_literal_area_collector",
        "erl_tracer",
        "erts_internal",
        "erlang",
        "erl_prim_loader",
        "prim_zip",
        "prim_net",
        "prim_socket",
        "socket_registry",
        "zlib",
        "prim_file",
        "prim_inet",
        "prim_eval",
        "prim_buffer",
        "init",
        "erl_init",
        "erts_code_purger",
    ];
    let mut heap = crate::ProcessHeapHandle(process.heap_mut());
    let mut block = HeapReservation::new(&mut heap, PRELOADED.len() * 2);
    let mut builder = TermBuilder::new(&mut block);
    crate::native_hooks::from_raw(
        PRELOADED
            .into_iter()
            .rev()
            .fold(Term::NIL, |list, name| {
                builder.cons(crate::atom_cache::put(name), list)
            })
            .word(),
    )
}

/// `erlang:module_loaded/1`: the module table of the active code index.
// Port of erts/emulator/beam/beam_bif_load.c (module_loaded_1), OTP-29.1.1.
pub(crate) extern "C" fn module_loaded_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [module] = crate::bif_table::bif_args::<1>(reg);
    let Some(atom) = module.as_atom() else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let loaded = crate::module::erts_get_module(&atom, erts_active_code_ix())
        .is_some_and(|module| module.curr().is_some());
    crate::native_hooks::from_raw(
        Term::atom(if loaded { atoms::TRUE } else { atoms::FALSE }).word(),
    )
}

/// `erlang:check_old_code/1`: whether the module has old code.
// Port of erts/emulator/beam/beam_bif_load.c (check_old_code_1), OTP-29.1.1.
pub(crate) extern "C" fn check_old_code_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [module] = crate::bif_table::bif_args::<1>(reg);
    let Some(atom) = module.as_atom() else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let code_ix = erts_active_code_ix();
    let old = crate::module::erts_get_module(&atom, code_ix).is_some_and(|module| {
        let _old_code = crate::module::erts_rlock_old_code(code_ix);
        module.old().is_some()
    });
    crate::native_hooks::from_raw(Term::atom(if old { atoms::TRUE } else { atoms::FALSE }).word())
}

/// Collect the active literal area and return the system task's reduction cost.
// Port of erts/emulator/beam/beam_bif_load.c:1119 (erts_copy_literals_gc) and
// erl_gc.c:1136 (erts_garbage_collect_literals), OTP-29.1.1.
pub(crate) fn copy_literal_area(c_p: *mut crate::Process, fcalls: i32) -> i32 {
    crate::proc_create::raw::garbage_collect_literals(c_p, fcalls)
}

// Return whether the scan found a literal root and the reductions charged by erts.
// Port of erts/emulator/beam/beam_bif_load.c:1012-1113 (`erts_check_copy_literals_gc_need`), OTP-29.1.1.
/// Scan the fields that can still reference the retiring area after checking the queues.
// Port of erts/emulator/beam/beam_bif_load.c:1006 (erts_check_copy_literals_gc_need), OTP-29.1.1.
pub(crate) fn check_copy_literal_area_gc_need(
    heap: &mut arinsal_term::ProcessHeap,
    dictionary: Option<&crate::natives::erl_process_dict::ProcDict>,
    area: &arinsal_term::LiteralAreas,
) -> (bool, i32) {
    let exception_value = crate::native_hooks::from_raw(heap.abi.exc.fvalue);
    if area.contains(exception_value) {
        heap.abi.exc.freason = arinsal_beamasm::exc::EXC_NULL;
        heap.abi.exc.fvalue = 0;
        heap.abi.ftrace = 0;
    }
    let mut scanned = 1_usize;
    let (found, words) = heap.copy_literal_stack_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) = heap.copy_literal_young_heap_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) = heap.copy_literal_abandoned_heap_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) = heap.copy_literal_old_heap_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    if let Some(dictionary) = dictionary {
        let buckets = dictionary.buckets();
        scanned = scanned.saturating_add(buckets.len());
        if buckets.iter().copied().any(|bucket| area.contains(bucket)) {
            return (true, literal_scan_reds(scanned));
        }
    }
    let (found, words) = heap.copy_literal_heap_fragments_reference(|term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let (found, words) =
        crate::Process::copy_literal_message_fragments_reference(heap, |term| area.contains(term));
    scanned = scanned.saturating_add(words);
    if found {
        return (true, literal_scan_reds(scanned));
    }
    let abi = &heap.abi;
    let roots =
        crate::proc_create::raw::arg_reg(abi.arity, abi.max_arg_reg, abi.arg_reg, &abi.def_arg_reg);
    scanned = scanned.saturating_add(roots.len());
    if roots.iter().copied().any(|term| area.contains(term)) {
        return (true, literal_scan_reds(scanned));
    }
    (false, literal_scan_reds(scanned))
}

fn literal_scan_reds(scanned: usize) -> i32 {
    scanned
        .saturating_sub(1)
        .div_euclid(512)
        .saturating_add(1)
        .min(crate::process::CONTEXT_REDS as usize) as i32
}

/// Estimate the root scan in `ERTS_CLA_SCAN_WORDS_PER_RED`, capped at one over the slice limit.
// Port of erts/emulator/beam/beam_bif_load.c:976 (`erts_check_copy_literals_gc_need_max_reds`), OTP-29.1.1.
pub(crate) fn erts_check_copy_literals_gc_need_max_reds(process: &crate::Process) -> i32 {
    let words = 1_usize
        .saturating_add(process.heap.literal_scan_words())
        .saturating_add(
            process
                .dictionary()
                .as_ref()
                .map_or(0, |dictionary| dictionary.buckets().len()),
        );
    words
        .div_ceil(512)
        .min((crate::process::CONTEXT_REDS + 1) as usize) as i32
}
