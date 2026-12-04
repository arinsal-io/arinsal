//! The name registry BIFs of register.c and bif.c.
//!
//! Port of erts/emulator/beam/register.c (erts_register_name, erts_whereis_name_to_id,
//! erts_unregister_name, registered_0) and erts/emulator/beam/bif.c (register_2, unregister_1,
//! whereis_1), OTP-29.1.1. Each BIF is `bif_table[].f` with `(c_p, reg, I)`; the table is the
//! runtime's `process_reg` (crate::register), reached through the process. Only a traced
//! register/unregister reaches the scheduler's data, which Arinsal's trace evaluation needs.

use crate::Process;
use crate::natives::bif::{bif_badarg, bif_badarg_with_cause};
use crate::register::{Kind, ProcessReg, RegId, RegReadGuard, RegWriteGuard, RegisterTable};
use arinsal_beamasm::ProcessHeader;
use arinsal_sched::process_lock::{ERTS_PROC_LOCK_MAIN, ErtsProcLocks, erts_proc_safelock_main};
use arinsal_sched::{Pid, erts_get_scheduler_data, erts_pid2proc};
use arinsal_term::{Atom, HeapReservation, Term, TermBuilder, atoms};

/// `register/2`: `erts_register_name`; a failure is `BADARG | EXF_HAS_EXT_INFO` with the
/// cause it left in `c_p->fvalue`.
// Port of erts/emulator/beam/bif.c (register_2), OTP-29.1.1.
pub(crate) extern "C" fn register_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [name, id] = crate::bif_table::bif_args::<2>(reg);
    match erts_register_name(process, name, id) {
        Ok(()) => Term::atom(atoms::TRUE).word(),
        Err(cause) => bif_badarg_with_cause(c_p, Term::atom(cause)),
    }
}

/// `erts_register_name(c_p, name, id)`: `Err(fvalue)` is `am_none`, `am_registered_name` or
/// `am_notalive`.
// Port of erts/emulator/beam/register.c (erts_register_name), OTP-29.1.1.
fn erts_register_name(process: &mut Process, name: Term, id: Term) -> Result<(), Atom> {
    let none = atoms::NONE;
    let name = name
        .as_atom()
        .filter(|&name| name != atoms::UNDEFINED)
        .ok_or(none)?;
    let rt = process.runtime;
    let c_p = crate::proc_create::raw::bif_process_fields(std::ptr::from_mut(process).cast());
    if let Some(pid) = Pid::from_term(id) {
        let own = pid == c_p.pid();
        let mut caller_locks = if own {
            ERTS_PROC_LOCK_MAIN
        } else {
            c_p.erts_proc_unlock_main();
            0
        };
        let mut table = reg_safe_write_lock(&rt.reg, c_p, &mut caller_locks);
        let register = |table: &mut ProcessReg, target: &crate::erl_process::Process<Process>| {
            if target.registered_name().is_some() {
                return Err(registered_name());
            }
            let entry = table.insert_proc(name, target).ok_or(none)?;
            crate::trace::trace_proc(target, "register", &[Term::atom(name)]);
            target.set_registered_name(Some(entry));
            Ok(())
        };
        let result = if own {
            if caller_locks == 0 {
                c_p.erts_proc_lock_main();
            }
            register(&mut table, c_p)
        } else {
            let result = erts_get_scheduler_data::<Process, _>(|esdp| {
                erts_pid2proc(esdp, c_p, 0, pid, ERTS_PROC_LOCK_MAIN, 0, |target| {
                    let result = register(&mut table, target);
                    drop(table);
                    result
                })
            })
            .expect("register/2 runs on a scheduler")
            .unwrap_or_else(|_| Err(crate::atom_cache::put("notalive").as_atom().unwrap()));
            c_p.erts_proc_lock_main();
            return result;
        };
        drop(table);
        return result;
    }
    if !id.is_port() {
        return Err(none);
    }
    // erts_id2port: a port that is gone is `am_none`.
    c_p.erts_proc_unlock_main();
    let result = rt
        .ports
        .id2port_sflgs(id, crate::drv::SFLGS_INVALID_LOOKUP, |handle| {
            let mut table = rt.reg.write();
            if handle.registered_atom().is_some() {
                return Err(registered_name());
            }
            if handle.reg_closing() || table.contains(name) {
                return Err(none);
            }
            table.insert_port(name, id, handle.reg_word());
            handle.set_registered_atom(name);
            drop(table);
            crate::trace::emit_port_event(
                rt,
                id,
                crate::trace::PORTS,
                "register",
                &[Term::atom(name)],
            );
            Ok(())
        })
        .unwrap_or(Err(none));
    c_p.erts_proc_lock_main();
    result
}

fn registered_name() -> Atom {
    crate::atom_cache::put("registered_name")
        .as_atom()
        .expect("atom")
}

// Port of erts/emulator/beam/register.c (reg_safe_write_lock), OTP-29.1.1.
fn reg_safe_write_lock<'a>(
    registry: &'a RegisterTable,
    c_p: &crate::erl_process::Process<Process>,
    caller_locks: &mut ErtsProcLocks,
) -> RegWriteGuard<'a> {
    if *caller_locks != 0 {
        if let Some(table) = registry.try_write() {
            return table;
        }
        c_p.erts_proc_unlock_main();
        *caller_locks = 0;
    }
    registry.write()
}

// Port of erts/emulator/beam/register.c (reg_safe_read_lock, erts_whereis_name_to_id), OTP-29.1.1.
fn reg_read_lock<'a>(
    registry: &'a RegisterTable,
    c_p: &crate::erl_process::Process<Process>,
) -> RegReadGuard<'a> {
    if let Some(table) = registry.try_read() {
        return table;
    }
    c_p.erts_proc_unlock_main();
    let table = registry.read();
    c_p.erts_proc_lock_main();
    table
}

pub(crate) fn whereis(process: &Process, name: Atom) -> Option<RegId> {
    let c_p =
        crate::proc_create::raw::bif_process_fields(std::ptr::from_ref(process).cast_mut().cast());
    whereis_from_process(process.runtime, c_p, name)
}

pub(crate) fn whereis_from_process(
    runtime: &crate::process::Runtime,
    c_p: &crate::erl_process::Process<Process>,
    name: Atom,
) -> Option<RegId> {
    reg_read_lock(&runtime.reg, c_p).fetch(name)
}

/// Retain a live `rp->p` before releasing the registry lock.
// Port of erts/emulator/beam/register.c (erts_whereis_process, ERTS_P2P_FLG_INC_REFC), OTP-29.1.1.
pub(crate) fn whereis_process(process: &Process, name: Atom) -> Option<crate::ProcRef<Process>> {
    let c_p =
        crate::proc_create::raw::bif_process_fields(std::ptr::from_ref(process).cast_mut().cast());
    let table = reg_read_lock(&process.runtime.reg, c_p);
    let Kind::Proc(target) = table.find(name)?.kind else {
        return None;
    };
    (target
        .proc_state()
        .load(std::sync::atomic::Ordering::Acquire)
        & arinsal_sched::psflg::EXITING
        == 0)
        .then(|| target.inc_refc())
}

/// `unregister/1`.
// Port of erts/emulator/beam/bif.c (unregister_1), OTP-29.1.1.
pub(crate) extern "C" fn unregister_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [name] = crate::bif_table::bif_args::<1>(reg);
    let runtime = process.runtime;
    let caller = crate::proc_create::raw::bif_process_fields(c_p);
    match name.as_atom() {
        Some(name) if erts_unregister_name(runtime, caller, Some(name)) => {
            Term::atom(atoms::TRUE).word()
        }
        _ => bif_badarg(c_p),
    }
}

/// `erts_unregister_name(c_p, ..., name)`. `None` unregisters the caller's current name.
// Port of erts/emulator/beam/register.c (erts_unregister_name), OTP-29.1.1.
pub(crate) fn erts_unregister_name(
    rt: &crate::process::Runtime,
    c_p: &crate::erl_process::Process<Process>,
    name: Option<Atom>,
) -> bool {
    let mut caller_locks = ERTS_PROC_LOCK_MAIN;
    let mut table = reg_safe_write_lock(&rt.reg, c_p, &mut caller_locks);
    let name = name.or_else(|| {
        if caller_locks == 0 {
            c_p.erts_proc_lock_main();
            caller_locks = ERTS_PROC_LOCK_MAIN;
        }
        c_p.registered_name()
    });
    let mut port = None;
    let removed = name.is_some_and(|name| {
        let Some(entry) = table.find(name) else {
            return false;
        };
        match entry.kind {
            Kind::Proc(target) => {
                erts_proc_safelock_main(c_p, caller_locks, &target, || {
                    target.set_registered_name(None);
                    crate::trace::trace_proc(&target, "unregister", &[Term::atom(name)]);
                });
                caller_locks = ERTS_PROC_LOCK_MAIN;
            }
            Kind::Port { id, .. } => port = Some((id, name)),
        }
        table.erase(name)
    });
    drop(table);
    if caller_locks == 0 {
        c_p.erts_proc_lock_main();
    }
    if let Some((port_id, name)) = port {
        crate::trace::emit_port_event(
            rt,
            port_id,
            crate::trace::PORTS,
            "unregister",
            &[Term::atom(name)],
        );
    }
    removed
}

/// `whereis/1`: `erts_whereis_name_to_id`.
// Port of erts/emulator/beam/bif.c (whereis_1), OTP-29.1.1.
pub(crate) extern "C" fn whereis_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let Some(name) = crate::bif_table::bif_args::<1>(reg)[0].as_atom() else {
        return bif_badarg(c_p);
    };
    crate::native_hooks::raw(erts_whereis_name_to_id(process, name))
}

/// `erts_whereis_name_to_id(c_p, name)`: one fetch under the read lock; the pid, the port or
/// `undefined`.
// Port of erts/emulator/beam/register.c (erts_whereis_name_to_id), OTP-29.1.1.
pub(crate) fn erts_whereis_name_to_id(process: &Process, name: Atom) -> Term {
    let undefined = Term::atom(atoms::UNDEFINED);
    match whereis(process, name) {
        Some(RegId::Proc(pid)) => pid.to_term().unwrap_or(undefined),
        Some(RegId::Port(id)) => id,
        None => undefined,
    }
}

/// `registered/0`.
// Port of erts/emulator/beam/register.c (registered_0), OTP-29.1.1.
pub(crate) extern "C" fn registered_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    registered(process).word()
}

/// The count under the read lock, `HAlloc(need)`, then `registered_foreach` conses every name
/// before the lock is released.
// Port of erts/emulator/beam/register.c (registered_0, registered_foreach), OTP-29.1.1.
fn registered(process: &mut Process) -> Term {
    let rt = process.runtime;
    let c_p = crate::proc_create::raw::bif_process_fields(std::ptr::from_mut(process).cast());
    let registry = reg_read_lock(&rt.reg, c_p);
    let need = registry.registered_count() * 2;
    if need == 0 {
        return Term::NIL;
    }
    let mut heap = crate::ProcessHeapHandle(&mut process.heap);
    let mut block = HeapReservation::new(&mut heap, need);
    let mut builder = TermBuilder::new(&mut block);
    let mut res = Term::NIL;
    registry.for_each_registered_atom(|name| {
        res = builder.cons(Term::atom(name), res);
    });
    res
}
