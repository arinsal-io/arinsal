//! Port of erts/emulator/beam/register.c, OTP-29.1.1.

use crate::Pid;
use arinsal_term::{Atom, HeapReservation, Term, TermBuilder, atoms, global_atoms};
use std::ptr;
use std::sync::atomic::Ordering;

use crate::drv::Port;

pub(crate) mod raw;
pub(crate) use raw::{RegProc, erts_whereis_process, init_register_table};

type ErtsProcess = crate::erl_process::Process;

/// A registered process or port identifier returned under the register lock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RegId {
    Proc(Pid),
    Port(Term),
}

/// Fetch an identifier under the registry read lock. A process caller has MAIN.
// Port of erts/emulator/beam/register.c (erts_whereis_name_to_id, reg_safe_read_lock).
pub(crate) fn erts_whereis_name_to_id(caller: Option<&ErtsProcess>, name: Atom) -> Option<RegId> {
    let mut held_main = caller.is_some();
    let table = raw::reg_safe_read_lock(caller, &mut held_main);
    if let Some(caller) = caller.filter(|_| !held_main) {
        caller.erts_proc_lock_main();
    }
    table.get(name).map(RegProc::id)
}

/// Read a process identifier for a table lookup issued without a caller holding MAIN.
pub(crate) fn whereis_proc(caller: Option<&ErtsProcess>, name: Atom) -> Option<Pid> {
    match erts_whereis_name_to_id(caller, name)? {
        RegId::Proc(pid) => Some(pid),
        RegId::Port(_) => None,
    }
}

/// Read a port identifier for a table lookup issued without a caller holding MAIN.
pub(crate) fn whereis_port(caller: Option<&ErtsProcess>, name: Atom) -> Option<Term> {
    match erts_whereis_name_to_id(caller, name)? {
        RegId::Port(id) => Some(id),
        RegId::Proc(_) => None,
    }
}

/// Look up a registered process by a name that already has an atom.
pub(crate) fn whereis_proc_str(name: &str) -> Option<Pid> {
    whereis_proc(None, global_atoms().get(name)?)
}

/// Register one live local process or port, returning the BIF error cause on failure.
// Port of erts/emulator/beam/register.c (erts_register_name), OTP-29.1.1.
pub(crate) fn erts_register_name(c_p: &ErtsProcess, name: Term, id: Term) -> Result<(), Atom> {
    let name = name
        .as_atom()
        .filter(|&name| name != atoms::UNDEFINED)
        .ok_or(atoms::NONE)?;
    if Pid::from_term(id) == Some(c_p.pid()) {
        let mut held_main = true;
        let table = raw::reg_safe_write_lock(Some(c_p), &mut held_main);
        if !held_main {
            c_p.erts_proc_lock_main();
        }
        return register_process(table, c_p, name);
    }

    let pid = Pid::from_term(id);
    if pid.is_none() && !id.is_port() {
        return Err(atoms::NONE);
    }
    c_p.erts_proc_unlock_main();
    let result = if let Some(pid) = pid {
        let table = raw::reg_safe_write_lock(None, &mut false);
        let notalive = global_atoms().get("notalive").expect("predefined atom");
        use crate::erl_process::process_lock::{ERTS_PROC_LOCK_MAIN, erts_pid2proc_opt};
        crate::erts_get_scheduler_data(|esdp| {
            erts_pid2proc_opt(esdp, c_p, 0, pid, ERTS_PROC_LOCK_MAIN, 0, |_, target, _| {
                register_process(table, target, name)
            })
            .unwrap_or(Err(notalive))
        })
        .expect("register/2 runs on a scheduler")
    } else {
        crate::port::erts_port()
            .id2port_sflgs(id, crate::drv::SFLGS_INVALID_LOOKUP, |port| {
                register_port(raw::reg_safe_write_lock(None, &mut false), port, name)
            })
            .unwrap_or(Err(atoms::NONE))
    };
    c_p.erts_proc_lock_main();
    result
}

fn register_process(
    mut table: raw::RegWriteLock,
    target: &ErtsProcess,
    name: Atom,
) -> Result<(), Atom> {
    if target.registered_atom().is_some() {
        return Err(global_atoms()
            .get("registered_name")
            .expect("predefined atom"));
    }
    let entry = table.put(&raw::RegTemplate {
        name,
        p: ptr::from_ref(target),
        pt: ptr::null(),
    });
    if !entry.process().is_some_and(|p| ptr::eq(p, target)) {
        return Err(atoms::NONE);
    }
    crate::trace::trace_proc(target, "register", &[Term::atom(name)]);
    target.set_registered(ptr::from_ref(entry));
    Ok(())
}

fn register_port(mut table: raw::RegWriteLock, port: &Port, name: Atom) -> Result<(), Atom> {
    if port.registered_atom().is_some() {
        return Err(global_atoms()
            .get("registered_name")
            .expect("predefined atom"));
    }
    let entry = table.put(&raw::RegTemplate {
        name,
        p: ptr::null(),
        pt: ptr::from_ref(port),
    });
    if !entry.port().is_some_and(|p| ptr::eq(p, port)) {
        return Err(atoms::NONE);
    }
    crate::trace::emit_port_event_scoped(
        port,
        port.scheduler(),
        crate::trace::PORTS,
        "register",
        &[Term::atom(name)],
    );
    port.reg
        .store(ptr::from_ref(entry).cast_mut(), Ordering::Relaxed);
    Ok(())
}

/// Unregister an atom, or the caller's current name when `name` is `None`.
// Port of erts/emulator/beam/register.c (erts_unregister_name), OTP-29.1.1.
pub(crate) fn erts_unregister_name(
    c_p: Option<&ErtsProcess>,
    c_prt: Option<&Port>,
    name: Option<Atom>,
) -> bool {
    use crate::drv::ports::raw::PortLockGuard;

    let mut held_main = c_p.is_some();
    let unregister = |held_main: &mut bool, pending: Option<(&Port, PortLockGuard<'_>)>| {
        let mut table = raw::reg_safe_write_lock(c_p, held_main);
        let name = if let Some(name) = name {
            name
        } else {
            let process = c_p.expect("unregistering the current process");
            if !*held_main {
                process.erts_proc_lock_main();
                *held_main = true;
            }
            let Some(name) = process.registered_atom() else {
                return Ok(false);
            };
            name
        };
        let Some(entry) = table.get(name) else {
            return Ok(false);
        };
        if entry.port().is_some() {
            table.unregister_port(name, c_p, held_main, c_prt, pending)?;
        } else if let Some(p) = entry.process() {
            crate::erl_process::process_lock::erts_proc_safelock_main(c_p, held_main, p, || {
                p.set_registered(ptr::null());
                crate::trace::trace_proc(p, "unregister", &[Term::atom(name)]);
            });
            table.erase(name);
        }
        Ok(true)
    };
    let mut result = unregister(&mut held_main, None);
    while let Err(port_id) = result {
        result = crate::port::erts_port()
            .lookup_with_unmanaged_refc(port_id, |port| {
                let lock = port.guard();
                if port.valid_state(crate::drv::SFLGS_INVALID_LOOKUP) {
                    unregister(&mut held_main, Some((port, lock)))
                } else {
                    drop(lock);
                    unregister(&mut held_main, None)
                }
            })
            .unwrap_or_else(|| unregister(&mut held_main, None));
    }
    if let Some(c_p) = c_p.filter(|_| !held_main) {
        c_p.erts_proc_lock_main();
    }
    result.expect("port lock acquired or entry removed")
}

/// Build the list of registered names while holding the registry read lock.
// Port of erts/emulator/beam/register.c (registered_0, registered_foreach), OTP-29.1.1.
pub(crate) fn registered(c_p: *mut arinsal_term::NativeAbi) -> Term {
    let caller = crate::proc_create::raw::bif_process_fields(c_p);
    let mut held_main = true;
    let registry = raw::reg_safe_read_lock(Some(caller), &mut held_main);
    if !held_main {
        caller.erts_proc_lock_main();
    }
    let need = registry.count() * 2;
    if need == 0 {
        return Term::NIL;
    }
    let process = crate::native_hooks::process_from_header(c_p).expect("registered/0 has a caller");
    let mut heap = crate::ProcessHeapHandle(&mut process.heap);
    let mut block = HeapReservation::new(&mut heap, need);
    let mut builder = TermBuilder::new(&mut block);
    let mut res = Term::NIL;
    registry.foreach(|entry| res = builder.cons(Term::atom(entry.name()), res));
    res
}
