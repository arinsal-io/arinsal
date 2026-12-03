//! The module-table query BIFs of beam_bif_load.c.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (loaded_0, pre_loaded_0 via erts_preloaded,
//! module_loaded_1, check_old_code_1), OTP-29.1.1.

use crate::code_ix::erts_active_code_ix;
use crate::natives::bif::bif_badarg;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{HeapReservation, Term, TermBuilder, atoms};

fn bool_atom(value: bool) -> Term {
    Term::atom(if value { atoms::TRUE } else { atoms::FALSE })
}

/// `call_on_load_function/1` is lowered to `i_call_on_load_function` by BEAMASM.
// Port of erts/emulator/beam/beam_bif_load.c:793-800, OTP-29.1.1.
pub(crate) extern "C" fn call_on_load_function_1(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    bif_badarg(c_p)
}

/// `erlang:loaded/0`: every module with current or old code, consed in `module_code(i)` order.
// Port of erts/emulator/beam/beam_bif_load.c (loaded_0), OTP-29.1.1.
pub(crate) extern "C" fn loaded_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let code_ix = erts_active_code_ix();
    let modules = (0..crate::module::module_code_size(code_ix))
        .filter_map(|i| crate::module::module_code(i, code_ix))
        .filter(|entry| entry.curr().is_some() || entry.old().is_some());
    let count = modules.clone().count();
    if count == 0 {
        return Term::NIL.word();
    }
    let mut heap = crate::ProcessHeapHandle(&mut process.heap);
    let mut block = HeapReservation::new(&mut heap, count * 2);
    let mut builder = TermBuilder::new(&mut block);
    modules
        .fold(Term::NIL, |list, module| {
            builder.cons(Term::atom(module.module), list)
        })
        .word()
}

/// `erlang:pre_loaded/0`: the names of the preloaded modules (`sys_preloaded()`).
// Port of erts/emulator/beam/erl_init.c (erts_preloaded) called from bif.c (pre_loaded_0),
// OTP-29.1.1.
pub(crate) extern "C" fn pre_loaded_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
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
    let mut heap = crate::ProcessHeapHandle(&mut process.heap);
    let mut block = HeapReservation::new(&mut heap, PRELOADED.len() * 2);
    let mut builder = TermBuilder::new(&mut block);
    PRELOADED
        .into_iter()
        .rev()
        .fold(Term::NIL, |list, name| {
            builder.cons(crate::atom_cache::put(name), list)
        })
        .word()
}

/// `erlang:module_loaded/1`: the module table of the active code index.
// Port of erts/emulator/beam/beam_bif_load.c (module_loaded_1), OTP-29.1.1.
pub(crate) extern "C" fn module_loaded_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [module] = crate::bif_table::bif_args::<1>(reg);
    let Some(atom) = module.as_atom() else {
        return bif_badarg(c_p);
    };
    bool_atom(
        crate::module::erts_get_module(&atom, erts_active_code_ix())
            .is_some_and(|module| module.curr().is_some()),
    )
    .word()
}

/// `erlang:check_old_code/1`: whether the module has old code.
// Port of erts/emulator/beam/beam_bif_load.c (check_old_code_1), OTP-29.1.1.
pub(crate) extern "C" fn check_old_code_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [module] = crate::bif_table::bif_args::<1>(reg);
    let Some(atom) = module.as_atom() else {
        return bif_badarg(c_p);
    };
    let code_ix = erts_active_code_ix();
    let old = crate::module::erts_get_module(&atom, code_ix).is_some_and(|module| {
        let _old_code = crate::module::erts_rlock_old_code(code_ix);
        module.old().is_some()
    });
    bool_atom(old).word()
}
