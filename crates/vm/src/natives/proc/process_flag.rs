//! `erts_internal:process_flag/3`, the flags shared with `process_flag/2` (`save_calls`, `max_heap_size`) and the
//! priority helpers.
//! Port of erts/emulator/beam/bif.c (`process_flag_aux`, `erts_internal_process_flag_3`), erl_gc.c
//! (`erts_max_heap_size`) and erl_process.c (`erts_get_process_priority`), OTP-29.1.1.

use super::proc_is_exiting;
use crate::natives::bif::erts_bif_prep_error;
use crate::{Pid, Priority, Process};
use arinsal_term::{HeapFactory, Term, TermKind};

/// Read `ERTS_PSFLGS_GET_USR_PRIO(p->state)` for the process.
pub(super) fn user_priority(process: &Process) -> Priority {
    let state = process.heap.abi.state.read_nob();
    Priority::from_index(crate::psflg::usr_prio(state) as u8)
}

/// The `am_*` result for a process's user priority.
// Port of erts/emulator/beam/erl_process.c (erts_get_process_priority), OTP-29.1.1.
pub(crate) fn priority_term(priority: Priority) -> Term {
    use arinsal_term::atoms;
    Term::atom(match priority {
        Priority::Max => atoms::MAX,
        Priority::High => atoms::HIGH,
        Priority::Normal => atoms::NORMAL,
        Priority::Low => atoms::LOW,
    })
}

/// `erts_internal:process_flag/3`.
// Port of erts/emulator/beam/bif.c:2262 (erts_internal_process_flag_3), OTP-29.1.1.
pub(crate) fn process_flag_3(c_p: *mut Process, target: Term, flag: Term, value: Term) -> Term {
    if Pid::from_term(target) == Some(crate::CP::bif_p(c_p.cast()).pid()) {
        return process_flag_aux(c_p, None, flag, value);
    }
    let Some(pid) = Pid::from_term(target) else {
        return Term::atom(arinsal_term::atoms::BADTYPE);
    };
    // `pf3a->flag` and `pf3a->value`, copied into `pf3a->heap`.
    let ([flag, value], heap) = crate::process::copy_struct_own_heap([flag, value]);
    let args = ProcessFlag3Args { flag, value, heap };
    match crate::process::erts_proc_sig_send_rpc_request(
        c_p,
        pid,
        true,
        exec_process_flag_3,
        Some(crate::process::RpcArg::ProcessFlag3(args)),
    ) {
        Some(res) => res,
        None => Term::atom(arinsal_term::atoms::BADTYPE),
    }
}

/// `ErtsProcessFlag3Args`: `flag` and `value` in the argument's own heap (`oh`, `heap`),
/// freed with it once `exec_process_flag_3` has used them in place.
// Port of erts/emulator/beam/bif.c:2238 (ErtsProcessFlag3Args), OTP-29.1.1.
pub(crate) struct ProcessFlag3Args {
    flag: Term,
    value: Term,
    heap: Option<arinsal_term::message::NodeFragment>,
}

/// Handles the flags shared by `process_flag/2` and `process_flag/3` under MAIN.
// Port of erts/emulator/beam/bif.c:1897 (process_flag_aux), OTP-29.1.1.
pub(in crate::natives) fn process_flag_aux(
    c_p: *mut Process,
    mut redsp: Option<&mut i32>,
    flag: Term,
    value: Term,
) -> Term {
    crate::proc_create::raw::set_process_fvalue(c_p, Term::atom(arinsal_term::atoms::BADOPT));
    if let Some(reds) = redsp.as_deref_mut() {
        *reds = 1;
    }
    if flag != Term::atom(arinsal_term::atoms::SAVE_CALLS) {
        return Term::atom(arinsal_term::atoms::BADARG);
    }

    crate::proc_create::raw::set_process_fvalue(c_p, Term::atom(arinsal_term::atoms::NONE));
    let Some(n) = value.as_small().filter(|n| (0..=10_000).contains(n)) else {
        return Term::atom(arinsal_term::atoms::BADARG);
    };
    let old = crate::proc_create::raw::set_saved_calls(c_p, redsp, n as usize);
    Term::make_small(old as i64)
}

// Port of erts/emulator/beam/bif.c:2245 (exec_process_flag_3), OTP-29.1.1: `arg` is
// `ErtsProcessFlag3Args`.
fn exec_process_flag_3(
    c_p: *mut Process,
    arg: Option<crate::process::RpcArg>,
    redsp: Option<&mut i32>,
    _bpp: Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Term {
    let Some(crate::process::RpcArg::ProcessFlag3(args)) = arg else {
        unreachable!("process_flag/3 rpc carries ErtsProcessFlag3Args");
    };
    if proc_is_exiting(c_p) {
        return Term::atom(arinsal_term::atoms::BADARG);
    }
    let res = process_flag_aux(c_p, redsp, args.flag, args.value);
    // `erts_cleanup_offheap(&pf3a->oh)`, `erts_free(ERTS_ALC_T_PF3_ARGS, arg)`.
    drop(args.heap);
    res
}

// Port of erts/emulator/beam/erl_gc.c:3824 (`erts_max_heap_size`) and
// erl_gc.c:3807 (`erts_max_heap_size_map`), OTP-29.1.1.
pub(crate) fn max_heap_flag(p: &mut crate::CP<'_>, value: Term) -> Term {
    let defaults = crate::erl_gc::max_heap_size();
    let Ok(limit) = parse_max_heap_from(value, defaults) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    // The floor is the process's own min_heap_size (erts p->min_heap_size).
    let floor = p.heap().min_heap_size_words() as u64;
    if limit.size != 0 && limit.size < floor {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    }
    let previous = p.process().max_heap();
    let mut factory = HeapFactory::proc_init(p.heap_mut());
    let previous = crate::erl_gc::erts_max_heap_size_map(&mut factory, p.heap_mut(), previous);
    factory.erts_factory_close();
    p.heap_mut().abi.max_heap_size = limit.word();
    previous
}

/// Parse a `max_heap_size` value; keys absent from a map keep `base`'s settings.
// Port of erts/emulator/beam/erl_gc.c (`erts_max_heap_size`), OTP-29.1.1.
pub(crate) fn parse_max_heap_from(
    value: Term,
    base: crate::process::MaxHeap,
) -> Result<crate::process::MaxHeap, ()> {
    let mut limit = base;
    if let Some(size) = value.as_small() {
        if size < 0 {
            return Err(());
        }
        limit.size = size as u64;
        return Ok(limit);
    }
    if value.classify() != TermKind::Map {
        return Err(());
    }
    let size = arinsal_maps::get(value, Term::atom(arinsal_term::atoms::SIZE))
        .map_err(|_| ())?
        .ok_or(())?;
    let size = size.as_small().filter(|size| *size >= 0).ok_or(())?;
    limit.size = size as u64;
    let boolean = |key: &str| -> Result<Option<bool>, ()> {
        match arinsal_maps::get(value, crate::atom_cache::put(key)).map_err(|_| ())? {
            None => Ok(None),
            Some(term) if term == Term::atom(arinsal_term::atoms::TRUE) => Ok(Some(true)),
            Some(term) if term == Term::atom(arinsal_term::atoms::FALSE) => Ok(Some(false)),
            Some(_) => Err(()),
        }
    };
    if let Some(kill) = boolean("kill")? {
        limit.kill = kill;
    }
    if let Some(log) = boolean("error_logger")? {
        limit.log = log;
    }
    if let Some(include) = boolean("include_shared_binaries")? {
        limit.include_shared_binaries = include;
    }
    Ok(limit)
}
