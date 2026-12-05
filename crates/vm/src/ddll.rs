//! Driver list and `erl_ddll` BIFs.
//! Port of erts/emulator/beam/erl_bif_ddll.c, OTP-29.1.1.
//!
//! The list holds the linked-in drivers (no `DE_Handle`) and dynamically loaded
//! ones. Driver library loading and callbacks live in `arinsal_drv`; this module
//! keeps the per-handle process entries, monitors, reference counts and port
//! counts, and the deferred `ddll_no_more_references` operation.

mod raw;

use std::sync::{Arc, Mutex, OnceLock};

use crate::drv::Driver;
use crate::drv::io::{
    Awaiting, DeHandle, DriverListWrite, HandleState, ProcEntry, Status, driver_list_read,
    driver_list_write, driver_name_atom,
};
use crate::{Pid, Scheduler};
use arinsal_etf::OwnedTerm as O;
use arinsal_term::{
    HeapReservation, Term, TermBuilder, from_owned, global_atoms, pflags, to_owned,
};

use crate::Process;
use crate::natives::bif::erts_bif_prep_error;
use crate::process::Message;

const FL_KILL_PORTS: u32 = 1;
/// `ERL_FL_CONSISTENT_MASK`.
const FL_CONSISTENT_MASK: u32 = FL_KILL_PORTS;

fn prep_badarg(process: &mut Process) -> Term {
    erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG)
}

fn build(process: &mut Process, value: &O) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    match from_owned(value, &mut heap) {
        Ok(term) => term,
        Err(_) => prep_badarg(process),
    }
}

fn ok_or_error(tag: &str, value: O) -> O {
    O::Tuple(vec![O::Atom(tag.into()), value])
}

fn charlist(text: &str) -> O {
    O::list(text.bytes().map(|b| O::Int(b as i64)).collect())
}

fn flatten_bytes(value: &O, out: &mut Vec<u8>) -> Option<()> {
    match value {
        O::Int(n) if (0..=255).contains(n) => out.push(*n as u8),
        O::Binary(bytes) => out.extend_from_slice(bytes),
        O::Nil => {}
        O::List { elems, tail } => {
            for elem in elems {
                flatten_bytes(elem, out)?;
            }
            match tail.as_ref() {
                O::Nil => {}
                O::Binary(bytes) => out.extend_from_slice(bytes),
                _ => return None,
            }
        }
        _ => return None,
    }
    Some(())
}

/// Port of erl_bif_ddll.c:1795 (pick_list_or_atom).
fn pick_list_or_atom(term: Term) -> Option<Vec<u8>> {
    let owned = to_owned(term).ok()?;
    let mut name = match &owned {
        O::Atom(name) if !name.is_empty() => name.as_bytes().to_vec(),
        O::Atom(_) => return None,
        O::List { .. } | O::Nil | O::Binary(_) => {
            let mut bytes = Vec::new();
            flatten_bytes(&owned, &mut bytes)?;
            bytes
        }
        _ => return None,
    };
    if let Some(end) = name.iter().position(|byte| *byte == 0) {
        name.truncate(end);
    }
    Some(name)
}

fn flatten_chars(value: &O, out: &mut String) -> Option<()> {
    match value {
        O::Int(n) => out.push(char::from_u32(u32::try_from(*n).ok()?)?),
        O::Binary(bytes) => out.push_str(std::str::from_utf8(bytes).ok()?),
        O::Atom(text) => out.push_str(text),
        O::Nil => {}
        O::List { elems, tail } => {
            for elem in elems {
                flatten_chars(elem, out)?;
            }
            flatten_chars(tail, out)?;
        }
        _ => return None,
    }
    Some(())
}

/// `erts_convert_filename_to_encoding` for a UTF-8 native encoding.
fn filename(term: Term) -> Option<String> {
    let owned = to_owned(term).ok()?;
    let mut out = String::new();
    flatten_chars(&owned, &mut out)?;
    Some(out)
}

// Port of erts/emulator/beam/erl_bif_ddll.c (erts_ddll_dereference_driver), OTP-29.1.1.
fn dereference_driver(scheduler: &Scheduler, handle: &Arc<DeHandle>) {
    if handle.dereference() {
        raw::schedule_no_more_references(scheduler, handle);
    }
}

// Port of erl_bif_ddll.c (dereference_all_processes), OTP-29.1.1.
fn dereference_all_processes(
    scheduler: &Scheduler,
    handle: &Arc<DeHandle>,
    state: &mut HandleState,
) {
    let mut cursor = state.procs.as_deref_mut();
    while let Some(entry) = cursor {
        if entry.awaiting == Awaiting::Loaded {
            debug_assert!(!entry.dereferenced);
            dereference_driver(scheduler, handle);
            entry.dereferenced = true;
        }
        cursor = entry.next.as_deref_mut();
    }
}

// Port of erl_bif_ddll.c (restore_process_references), OTP-29.1.1.
fn restore_process_references(handle: &DeHandle, state: &mut HandleState) {
    let mut cursor = state.procs.as_deref_mut();
    while let Some(entry) = cursor {
        if entry.awaiting == Awaiting::Loaded {
            debug_assert!(entry.dereferenced);
            handle.restore_reference();
            entry.dereferenced = false;
        }
        cursor = entry.next.as_deref_mut();
    }
}

fn proc_entries(state: &HandleState) -> impl Iterator<Item = &ProcEntry> {
    std::iter::successors(state.procs.as_deref(), |entry| entry.next.as_deref())
}

// Port of erl_bif_ddll.c (is_last_user), OTP-29.1.1.
fn is_last_user(state: &HandleState, pid: Term) -> bool {
    let mut found = false;
    for entry in proc_entries(state) {
        if entry.awaiting == Awaiting::Loaded {
            if entry.pid != pid || found {
                return false;
            }
            found = true;
        }
    }
    found
}

// Port of erl_bif_ddll.c (find_proc_entry, remove_proc_entry), OTP-29.1.1.
fn remove_proc_entry(
    state: &mut HandleState,
    mut matches: impl FnMut(&ProcEntry) -> bool,
) -> Option<Box<ProcEntry>> {
    let mut cursor = &mut state.procs;
    while let Some(entry) = cursor {
        if matches(entry) {
            let mut removed = cursor.take().expect("matched process entry");
            *cursor = removed.next.take();
            return Some(removed);
        }
        cursor = &mut cursor.as_mut().expect("current process entry").next;
    }
    None
}

// Port of erl_bif_ddll.c (num_procs), OTP-29.1.1.
fn num_procs(state: &HandleState, awaiting: Awaiting) -> usize {
    proc_entries(state)
        .filter(|entry| entry.awaiting == awaiting)
        .count()
}

// Port of erl_bif_ddll.c (add_proc_loaded, add_proc_loaded_deref, add_proc_waiting), OTP-29.1.1.
fn add_proc(state: &mut HandleState, pid: Term, awaiting: Awaiting, dereferenced: bool) -> u64 {
    let reference = if awaiting == Awaiting::Loaded {
        0
    } else {
        crate::unique::next_ref_id()
    };
    state.procs = Some(Box::new(ProcEntry {
        pid,
        awaiting,
        dereferenced,
        reference,
        next: state.procs.take(),
    }));
    reference
}

// Port of erl_bif_ddll.c (notify_all, erts_ddll_proc_dead), OTP-29.1.1.
fn retain_procs(state: &mut HandleState, mut retain: impl FnMut(&ProcEntry) -> bool) {
    let mut cursor = &mut state.procs;
    while let Some(entry) = cursor {
        if retain(entry) {
            cursor = &mut cursor.as_mut().expect("current process entry").next;
        } else {
            let mut removed = cursor.take().expect("removed process entry");
            *cursor = removed.next.take();
        }
    }
}

/// Port of erl_bif_ddll.c (notify_all), OTP-29.1.1.
fn notify_all(
    scheduler: &Scheduler,
    state: &mut HandleState,
    name: &[u8],
    awaiting: Awaiting,
    kind: &'static str,
    tag: &'static str,
) {
    let name = Term::atom(driver_name_atom(name));
    retain_procs(state, |entry| {
        if entry.awaiting != awaiting {
            return true;
        }
        notify_proc(
            scheduler,
            Pid::from_internal(entry.pid),
            entry.reference,
            name,
            kind,
            tag,
            None,
        );
        false
    });
}

// Port of erl_bif_ddll.c (do_load_driver_entry) and io.c (erts_add_driver_entry), OTP-29.1.1.
fn do_load_driver_entry(
    list: &mut DriverListWrite,
    handle: &Arc<DeHandle>,
    path: &[u8],
    name: &[u8],
) -> Result<(), i32> {
    let result = list.load_driver_entry(handle, path, name);
    if matches!(result, Ok(()) | Err((_, true))) {
        let name = global_atoms()
            .text(driver_name_atom(name))
            .expect("interned driver name");
        add_taint(name);
    }
    result.map_err(|(code, _)| code)
}

/// Port of erl_bif_ddll.c (ddll_no_more_references), OTP-29.1.1.
fn ddll_no_more_references(handle: &Arc<DeHandle>) {
    let runtime = crate::erl_init::erts_runtime().expect("runtime outlives its misc operations");
    let scheduler = runtime
        .scheduler()
        .expect("scheduler outlives its misc operations");
    let mut list = driver_list_write();
    if !handle.no_more_references() {
        return;
    }
    let name = Term::atom(list.unload_driver_entry(handle));
    let state = list.state_mut(handle);
    retain_procs(state, |entry| {
        if matches!(
            entry.awaiting,
            Awaiting::AwaitUnload | Awaiting::AwaitUnloadOnly
        ) {
            notify_proc(
                scheduler,
                Pid::from_internal(entry.pid),
                entry.reference,
                name,
                "DOWN",
                "unloaded",
                None,
            );
            false
        } else {
            true
        }
    });
    if matches!(state.status, Status::Unload | Status::ForceUnload) {
        return;
    }
    // Port of erl_bif_ddll.c (reload_driver_entry), OTP-29.1.1.
    let (path, reload_name, flags) = state.reload.take().expect("reload target");
    state.full_path = None;
    let result = do_load_driver_entry(&mut list, handle, &path, &reload_name);
    let state = list.state_mut(handle);
    if result.is_ok() {
        state.status = Status::Ok;
        state.flags = flags;
    }
    restore_process_references(handle, state);
    retain_procs(state, |entry| {
        if entry.awaiting == Awaiting::AwaitLoad {
            let (kind, tag) = if result.is_ok() {
                ("UP", "loaded")
            } else {
                ("DOWN", "load_failure")
            };
            notify_proc(
                scheduler,
                Pid::from_internal(entry.pid),
                entry.reference,
                name,
                kind,
                tag,
                result.err(),
            );
            false
        } else {
            result.is_ok()
        }
    });
}

// Port of erl_bif_ddll.c:1757-1793 (errcode_tab, build_load_error_hp).
const ERRCODE_TAB: [(&str, i32); 9] = [
    ("no_error", crate::drv::ERL_DE_NO_ERROR),
    ("no_driver_init", crate::drv::ERL_DE_LOAD_ERROR_NO_INIT),
    (
        "driver_init_failed",
        crate::drv::ERL_DE_LOAD_ERROR_FAILED_INIT,
    ),
    ("bad_driver_name", crate::drv::ERL_DE_LOAD_ERROR_BAD_NAME),
    (
        "driver_name_to_long",
        crate::drv::ERL_DE_LOAD_ERROR_NAME_TO_LONG,
    ),
    (
        "driver_incorrect_version",
        crate::drv::ERL_DE_LOAD_ERROR_INCORRECT_VERSION,
    ),
    (
        "no_ddll_available",
        crate::drv::ERL_DE_ERROR_NO_DDLL_FUNCTIONALITY,
    ),
    ("unspecified_error", crate::drv::ERL_DE_ERROR_UNSPECIFIED),
    (
        "symbol_not_found",
        crate::drv::ERL_DE_LOOKUP_ERROR_NOT_FOUND,
    ),
];

fn load_error(code: i32) -> O {
    load_error_atom(code)
        .map(|name| O::Atom(name.into()))
        .unwrap_or_else(|| O::Tuple(vec![O::Atom("open_error".into()), O::Int(i64::from(code))]))
}

fn load_error_atom(code: i32) -> Option<&'static str> {
    ERRCODE_TAB
        .iter()
        .find(|(_, c)| *c == code)
        .map(|(name, _)| *name)
}

/// Port of erl_bif_ddll.c (notify_proc), OTP-29.1.1.
fn notify_proc(
    scheduler: &Scheduler,
    to: Pid,
    reference: u64,
    name: Term,
    kind: &str,
    tag: &str,
    error: Option<i32>,
) {
    let from = Term::atom(arinsal_term::atoms::SYSTEM);
    let kind = crate::atom_cache::put(kind);
    let tag = crate::atom_cache::put(tag);
    let error = error.map(|code| (code, load_error_atom(code).map(crate::atom_cache::put)));
    let name_words = arinsal_term::size_object(name);
    let words =
        6 + 3 + name_words + error.map_or(0, |(_, atom)| if atom.is_some() { 3 } else { 6 });
    scheduler.with_proc_lookup_raw(to, |receiver| {
        Message::alloc_message_heap(
            receiver,
            None,
            from,
            words,
            |heap| {
                let name = arinsal_term::copy_struct(name, heap, name_words)
                    .expect("driver name heap size");
                let mut builder = TermBuilder::new(heap);
                let reference = builder.local_ref(crate::unique::ordinary_ref_words(reference));
                let tag = if let Some((code, atom)) = error {
                    let error = atom.unwrap_or_else(|| {
                        builder.tuple2(
                            crate::atom_cache::put("open_error"),
                            Term::small(i64::from(code)).expect("driver error code fits a small"),
                        )
                    });
                    builder.tuple2(tag, error)
                } else {
                    tag
                };
                builder.tuple5(
                    kind,
                    reference,
                    Term::atom(arinsal_term::atoms::DRIVER),
                    name,
                    tag,
                )
            },
            |node, locks| {
                let _ = scheduler.erts_queue_message(receiver, locks, node);
            },
        );
    });
}

/// Port of erl_bif_ddll.c:123 (kill_ports_driver_unloaded).
fn kill_ports(handle: &Arc<DeHandle>) {
    crate::port::erts_port().for_each(|port| {
        if port
            .driver()
            .handle()
            .is_some_and(|dh| Arc::ptr_eq(dh, handle))
        {
            port.fail_atom("driver_unloaded");
        }
    });
}

/// Port of erl_bif_ddll.c:178 (erl_ddll_try_load_3).
pub(crate) fn try_load(process: &mut Process, [path, name, options]: [Term; 3]) -> Term {
    let Ok(options) = to_owned(options) else {
        return prep_badarg(process);
    };
    let mut flags = 0;
    let mut monitor = 0u8;
    let mut reload = 0u8;
    let (elems, tail) = match &options {
        O::Nil => (&[][..], &O::Nil),
        O::List { elems, tail } => (elems.as_slice(), tail.as_ref()),
        _ => return prep_badarg(process),
    };
    if *tail != O::Nil {
        return prep_badarg(process);
    }
    for option in elems {
        let O::Tuple(pair) = option else {
            return prep_badarg(process);
        };
        let [O::Atom(key), value] = pair.as_slice() else {
            return prep_badarg(process);
        };
        match (key.as_str(), value) {
            ("driver_options", value) => {
                let (items, tail) = match value {
                    O::Nil => (&[][..], &O::Nil),
                    O::List { elems, tail } => (elems.as_slice(), tail.as_ref()),
                    _ => return prep_badarg(process),
                };
                if *tail != O::Nil {
                    return prep_badarg(process);
                }
                for item in items {
                    if *item != O::Atom("kill_ports".into()) {
                        return prep_badarg(process);
                    }
                    flags |= FL_KILL_PORTS;
                }
            }
            ("monitor", O::Atom(v)) if v == "pending_driver" => monitor = 1,
            ("monitor", O::Atom(v)) if v == "pending" => monitor = 2,
            ("reload", O::Atom(v)) if v == "pending_driver" => reload = 1,
            ("reload", O::Atom(v)) if v == "pending" => reload = 2,
            _ => return prep_badarg(process),
        }
    }
    let Some(name) = pick_list_or_atom(name) else {
        return prep_badarg(process);
    };
    let Some(dir) = filename(path) else {
        return prep_badarg(process);
    };
    let mut path = dir.trim_end_matches(['/', '\\']).as_bytes().to_vec();
    path.push(b'/');
    path.extend_from_slice(&name);
    let runtime = process.runtime;
    let scheduler = runtime.scheduler().expect("ddll runs on a scheduler");
    let c_p = crate::proc_create::raw::bif_process_fields(std::ptr::from_mut(process).cast());
    let pid = c_p.pid().into();
    c_p.erts_proc_unlock_main();
    let mut list = driver_list_write();
    let (handle, ok_term, kill) = match try_load_locked(
        scheduler,
        &mut list,
        pid,
        &path,
        &name,
        flags,
        reload,
        &mut monitor,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            drop(list);
            c_p.erts_proc_lock_main();
            return build(process, &ok_or_error("error", error));
        }
    };
    if kill {
        handle.reference();
        list.state_mut(&handle).status = Status::ForceReload;
        drop(list);
        kill_ports(&handle);
        list = driver_list_write();
        dereference_driver(scheduler, &handle);
    }

    handle.reference();
    drop(list);
    c_p.erts_proc_lock_main();
    let mut list = driver_list_write();
    dereference_driver(scheduler, &handle);
    process.heap.set_flag(pflags::F_USING_DDLL, true);
    let reference =
        (monitor > 0).then(|| add_proc(list.state_mut(&handle), pid, Awaiting::AwaitLoad, false));
    load_result(process, ok_term, reference)
}

// Port of erl_bif_ddll.c (erl_ddll_try_load_3), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn try_load_locked(
    scheduler: &Scheduler,
    list: &mut DriverListWrite,
    pid: Term,
    path: &[u8],
    name: &[u8],
    flags: u32,
    reload: u8,
    monitor: &mut u8,
) -> Result<(Arc<DeHandle>, O, bool), O> {
    let soft = |tag: &str| O::Atom(tag.into());
    let Some(driver) = list.find(|driver| driver.name_bytes() == name) else {
        if reload != 0 {
            return Err(soft("not_loaded"));
        }
        let handle = DeHandle::new();
        do_load_driver_entry(list, &handle, path, name).map_err(load_error)?;
        let state = list.state_mut(&handle);
        state.flags = flags;
        add_proc(state, pid, Awaiting::Loaded, false);
        handle.first_reference();
        *monitor = 0;
        return Ok((handle, soft("loaded"), false));
    };
    let Some(handle) = driver.handle() else {
        return Err(soft("linked_in_driver"));
    };
    let state = list.state_mut(handle);
    match state.status {
        Status::Ok => {
            let is_last = is_last_user(state, pid);
            if reload == 1 && !is_last {
                return Err(soft("pending_process"));
            }
            if reload != 0 {
                if state.flags & FL_CONSISTENT_MASK != flags & FL_CONSISTENT_MASK {
                    return Err(soft("inconsistent"));
                }
                let Some(old) = remove_proc_entry(state, |entry| {
                    entry.pid == pid && entry.awaiting == Awaiting::Loaded
                }) else {
                    return Err(soft("not_loaded_by_this_process"));
                };
                dereference_driver(scheduler, handle);
                drop(old);
                dereference_all_processes(scheduler, handle, state);
                // Port of erl_bif_ddll.c (set_driver_reloading), OTP-29.1.1.
                add_proc(state, pid, Awaiting::Loaded, true);
                state.status = Status::Reload;
                state.reload = Some((path.to_owned(), name.to_owned(), flags));
                Ok((
                    Arc::clone(handle),
                    soft(if reload == 1 {
                        "pending_driver"
                    } else {
                        "pending_process"
                    }),
                    state.flags & FL_KILL_PORTS != 0,
                ))
            } else {
                if state.full_path.as_deref() != Some(path)
                    || state.flags & FL_CONSISTENT_MASK != flags & FL_CONSISTENT_MASK
                {
                    return Err(soft("inconsistent"));
                }
                add_proc(state, pid, Awaiting::Loaded, false);
                handle.reference();
                *monitor = 0;
                Ok((Arc::clone(handle), soft("already_loaded"), false))
            }
        }
        Status::Unload | Status::ForceUnload => {
            if reload != 0 {
                return Err(soft("not_loaded_by_this_process"));
            }
            if state.full_path.as_deref() != Some(path)
                || state.flags & FL_CONSISTENT_MASK != flags & FL_CONSISTENT_MASK
            {
                return Err(soft("inconsistent"));
            }
            state.status = Status::Ok;
            notify_all(
                scheduler,
                state,
                name,
                Awaiting::AwaitUnload,
                "UP",
                "unload_cancelled",
            );
            add_proc(state, pid, Awaiting::Loaded, false);
            handle.reference();
            *monitor = 0;
            Ok((Arc::clone(handle), soft("already_loaded"), false))
        }
        Status::Reload | Status::ForceReload => {
            if reload != 0 {
                return Err(soft("pending_reload"));
            }
            let (reload_path, _, reload_flags) = state.reload.as_ref().expect("reload target");
            if reload_path != path
                || reload_flags & FL_CONSISTENT_MASK != flags & FL_CONSISTENT_MASK
            {
                return Err(soft("inconsistent"));
            }
            add_proc(state, pid, Awaiting::Loaded, true);
            *monitor += 1;
            Ok((Arc::clone(handle), soft("pending_driver"), false))
        }
        Status::Permanent => Err(soft("permanent")),
    }
}

/// Port of erl_bif_ddll.c:489 (erl_ddll_try_unload_2).
pub(crate) fn try_unload(process: &mut Process, args: [Term; 2]) -> Term {
    let runtime = process.runtime;
    let scheduler = runtime.scheduler().expect("ddll runs on a scheduler");
    let c_p = crate::proc_create::raw::bif_process_fields(std::ptr::from_mut(process).cast());
    c_p.erts_proc_unlock_main();
    let (name, mut kill, mut monitor) = match unload_options(args) {
        Some(options) => options,
        None => {
            c_p.erts_proc_lock_main();
            return prep_badarg(process);
        }
    };
    let pid = c_p.pid().into();
    let mut list = driver_list_write();
    let result = (|| {
        let soft = |tag: &str| O::Atom(tag.into());
        let driver = list
            .find(|driver| driver.name_bytes() == name)
            .ok_or_else(|| soft("not_loaded"))?;
        let handle = driver.handle().ok_or_else(|| soft("linked_in_driver"))?;
        let state = list.state_mut(handle);
        if state.status == Status::Permanent {
            return Err(soft("permanent"));
        }
        if state.flags & FL_KILL_PORTS != 0 {
            kill = 1;
        }
        match remove_proc_entry(state, |entry| {
            entry.pid == pid && entry.awaiting == Awaiting::Loaded
        }) {
            None if num_procs(state, Awaiting::Loaded) > 0 => {
                return Err(soft("not_loaded_by_this_process"));
            }
            Some(entry) if !entry.dereferenced => dereference_driver(scheduler, handle),
            _ => {}
        }
        let ok_term = if num_procs(state, Awaiting::Loaded) > 0 {
            monitor -= 1;
            "pending_process"
        } else {
            if matches!(state.status, Status::Reload | Status::ForceReload) {
                notify_all(
                    scheduler,
                    state,
                    driver.name_bytes(),
                    Awaiting::AwaitLoad,
                    "DOWN",
                    "load_cancelled",
                );
                state.reload = None;
            }
            if handle.port_count() > 0 {
                kill += 1;
            }
            state.status = Status::Unload;
            "pending_driver"
        };
        Ok((Arc::clone(handle), soft(ok_term)))
    })();
    let (handle, ok_term) = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            drop(list);
            c_p.erts_proc_lock_main();
            return build(process, &ok_or_error("error", error));
        }
    };
    if kill > 1 {
        handle.reference();
        list.state_mut(&handle).status = Status::ForceUnload;
        drop(list);
        kill_ports(&handle);
        list = driver_list_write();
        dereference_driver(scheduler, &handle);
    }

    handle.reference();
    drop(list);
    c_p.erts_proc_lock_main();
    let mut list = driver_list_write();
    dereference_driver(scheduler, &handle);
    process.heap.set_flag(pflags::F_USING_DDLL, true);
    let reference =
        (monitor > 0).then(|| add_proc(list.state_mut(&handle), pid, Awaiting::AwaitUnload, false));
    let result = load_result(process, ok_term, reference);
    if kill > 1 && Process::erts_proc_is_exiting(c_p) {
        process.heap.abi.catches = 0;
        return erts_bif_prep_error(
            process,
            arinsal_term::exc::EXTAG_EXIT | arinsal_term::exc::EXF_PANIC,
        );
    }
    result
}

// Port of erl_bif_ddll.c (erl_ddll_try_unload_2), OTP-29.1.1.
fn unload_options([name, options]: [Term; 2]) -> Option<(Vec<u8>, i32, i32)> {
    let options = to_owned(options).ok()?;
    let mut kill = 0;
    let mut monitor: i32 = 0;
    let (elems, tail) = match &options {
        O::Nil => (&[][..], &O::Nil),
        O::List { elems, tail } => (elems.as_slice(), tail.as_ref()),
        _ => return None,
    };
    if *tail != O::Nil {
        return None;
    }
    for option in elems {
        match option {
            O::Atom(a) if a == "kill_ports" => kill = 1,
            O::Tuple(pair) => match pair.as_slice() {
                [O::Atom(k), O::Atom(v)] if k == "monitor" && v == "pending_driver" => monitor = 1,
                [O::Atom(k), O::Atom(v)] if k == "monitor" && v == "pending" => monitor = 2,
                _ => return None,
            },
            _ => return None,
        }
    }
    let name = pick_list_or_atom(name)?;
    Some((name, kill, monitor))
}

// Port of erl_bif_ddll.c (erl_ddll_try_load_3, erl_ddll_try_unload_2), OTP-29.1.1.
fn load_result(process: &mut Process, ok_term: O, reference: Option<u64>) -> Term {
    match reference {
        None => build(process, &ok_or_error("ok", ok_term)),
        Some(reference) => {
            let reference = crate::signals::reference(process, reference);
            let ok_term = build(process, &ok_term);
            if ok_term == Term::NON_VALUE {
                return Term::NON_VALUE;
            }
            let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
            match TermBuilder::new(&mut heap).tuple(&[
                Term::atom(arinsal_term::atoms::OK),
                ok_term,
                reference,
            ]) {
                Ok(tuple) => tuple,
                Err(_) => prep_badarg(process),
            }
        }
    }
}

/// Port of erl_bif_ddll.c:666 (erl_ddll_loaded_drivers_0).
pub(crate) fn loaded_drivers(process: &mut Process) -> Term {
    let list = driver_list_write();
    let mut words = 3;
    let mut cursor = list.first();
    while let Some(driver) = cursor {
        words += 2 * driver.name_bytes().len() + 2;
        cursor = list.next(&driver);
    }
    let mut heap = HeapReservation::new(&mut process.heap, words);
    let mut builder = TermBuilder::new(&mut heap);
    let mut names = Term::NIL;
    let mut cursor = list.first();
    while let Some(driver) = cursor {
        let mut name = Term::NIL;
        for &byte in driver.name_bytes().iter().rev() {
            name = builder.cons(
                Term::small(i64::from(byte)).expect("byte fits a small"),
                name,
            );
        }
        names = builder.cons(name, names);
        cursor = list.next(&driver);
    }
    builder.tuple2(Term::atom(arinsal_term::atoms::OK), names)
}

/// Port of erl_bif_ddll.c:694 (erl_ddll_info_2).
pub(crate) fn info(process: &mut Process, [name, item]: [Term; 2]) -> Term {
    let Some(name) = pick_list_or_atom(name) else {
        return prep_badarg(process);
    };
    let Some(item) = item
        .as_atom()
        .and_then(|a| global_atoms().text(a).map(|s| s.to_string()))
    else {
        return prep_badarg(process);
    };
    let value = {
        let list = driver_list_write();
        let Some(driver) = list.find(|driver| driver.name_bytes() == name) else {
            return prep_badarg(process);
        };
        let handle = driver.handle();
        let state = handle.map(|handle| list.state(handle));
        let permanent = state.is_some_and(|state| state.status == Status::Permanent);
        let filter = match item.as_str() {
            "processes" => Awaiting::Loaded,
            "awaiting_load" => Awaiting::AwaitLoad,
            "awaiting_unload" => Awaiting::AwaitUnload,
            "driver_options" => {
                let value = match state {
                    None => O::Atom("linked_in_driver".into()),
                    Some(h) if h.flags & FL_CONSISTENT_MASK & FL_KILL_PORTS != 0 => {
                        O::list(vec![O::Atom("kill_ports".into())])
                    }
                    Some(_) => O::Nil,
                };
                return build(process, &value);
            }
            "port_count" => {
                let value = match handle {
                    None => O::Atom("linked_in_driver".into()),
                    Some(_) if permanent => O::Atom("permanent".into()),
                    Some(h) => O::Int(i64::from(h.port_count())),
                };
                return build(process, &value);
            }
            "linked_in_driver" => {
                return Term::atom(if handle.is_none() {
                    arinsal_term::atoms::TRUE
                } else {
                    arinsal_term::atoms::FALSE
                });
            }
            "permanent" => {
                return Term::atom(if permanent {
                    arinsal_term::atoms::TRUE
                } else {
                    arinsal_term::atoms::FALSE
                });
            }
            _ => return prep_badarg(process),
        };
        match state {
            None => O::Atom("linked_in_driver".into()),
            Some(_) if permanent => O::Atom("permanent".into()),
            Some(h) => {
                // Port of erl_bif_ddll.c:1830 (build_proc_info).
                let mut info: Vec<(Term, i64)> = Vec::new();
                for entry in proc_entries(h) {
                    let status = if entry.awaiting == Awaiting::AwaitUnloadOnly {
                        Awaiting::AwaitUnload
                    } else {
                        entry.awaiting
                    };
                    if status != filter {
                        continue;
                    }
                    match info.iter_mut().find(|(pid, _)| *pid == entry.pid) {
                        Some((_, count)) => *count += 1,
                        None => info.push((entry.pid, 1)),
                    }
                }
                return pid_counts(process, &info);
            }
        }
    };
    build(process, &value)
}

fn pid_counts(process: &mut Process, items: &[(Term, i64)]) -> Term {
    let mut heap = HeapReservation::new(&mut process.heap, 5 * items.len());
    let mut list = Term::NIL;
    for (pid, count) in items {
        let Some(count) = Term::small(*count) else {
            drop(heap);
            return prep_badarg(process);
        };
        let mut builder = TermBuilder::new(&mut heap);
        let pair = builder.tuple2(*pid, count);
        list = builder.cons(pair, list);
    }
    list
}

/// Port of erl_bif_ddll.c:884 (erts_ddll_monitor_driver), with notify_when_loaded
/// and notify_when_unloaded (erl_bif_ddll.c:1219-1300).
pub(crate) fn monitor(process: &mut Process, [kind, description]: [Term; 2]) -> Term {
    if kind != Term::atom(arinsal_term::atoms::DRIVER) {
        return prep_badarg(process);
    }
    let Ok(description) = to_owned(description) else {
        return prep_badarg(process);
    };
    let O::Tuple(pair) = &description else {
        return prep_badarg(process);
    };
    let [name_owned, what] = pair.as_slice() else {
        return prep_badarg(process);
    };
    let name_term = build(process, name_owned);
    if name_term == Term::NON_VALUE {
        return Term::NON_VALUE;
    }
    let Some(name) = pick_list_or_atom(name_term) else {
        return prep_badarg(process);
    };
    let flag = match what {
        O::Atom(a) if a == "loaded" => Awaiting::AwaitLoad,
        O::Atom(a) if a == "unloaded" => Awaiting::AwaitUnload,
        O::Atom(a) if a == "unloaded_only" => Awaiting::AwaitUnloadOnly,
        _ => return prep_badarg(process),
    };
    let c_p = crate::proc_create::raw::bif_process_fields(std::ptr::from_mut(process).cast());
    let pid = c_p.pid();
    let scheduler = process
        .runtime
        .scheduler()
        .expect("ddll runs on a scheduler");
    let mut list = driver_list_write();
    let driver = list.find(|driver| driver.name_bytes() == name);
    let (kind, tag) = match driver.as_ref().map(|driver| driver.handle()) {
        None => ("DOWN", "unloaded"),
        Some(None) => ("UP", "permanent"),
        Some(Some(handle)) => {
            let state = list.state_mut(handle);
            match (flag, state.status) {
                (_, Status::Permanent) => ("UP", "permanent"),
                (Awaiting::AwaitLoad, Status::Ok) => ("UP", "loaded"),
                (Awaiting::AwaitLoad, Status::Unload | Status::ForceUnload) => {
                    ("DOWN", "load_cancelled")
                }
                _ => {
                    process.heap.set_flag(pflags::F_USING_DDLL, true);
                    let reference = add_proc(state, pid.into(), flag, false);
                    return crate::signals::reference(process, reference);
                }
            }
        }
    };
    let id = crate::unique::next_ref_id();
    let reference = crate::signals::reference(process, id);
    c_p.erts_proc_unlock_main();
    notify_proc(scheduler, pid, id, name_term, kind, tag, None);
    drop(list);
    c_p.erts_proc_lock_main();
    reference
}

/// Port of erl_bif_ddll.c:641 (erl_ddll_demonitor_1) and :924 (erts_ddll_remove_monitor).
pub(crate) fn demonitor(process: &mut Process, reference: Term) -> Term {
    let Some(numbers) = reference.local_ref_numbers() else {
        return if reference.is_magic_ref() {
            Term::atom(arinsal_term::atoms::TRUE)
        } else {
            prep_badarg(process)
        };
    };
    let id = crate::unique::ordinary_ref_key(numbers);
    if process.heap.has_flag(pflags::F_USING_DDLL) {
        let c_p = crate::proc_create::raw::bif_process_fields(std::ptr::from_mut(process).cast());
        let pid = c_p.pid().into();
        c_p.erts_proc_unlock_main();
        let mut list = driver_list_write();
        let mut cursor = list.first();
        while let Some(driver) = cursor {
            if let Some(handle) = driver.handle() {
                let state = list.state_mut(handle);
                if state.status != Status::Permanent
                    && remove_proc_entry(state, |entry| {
                        entry.pid == pid
                            && entry.awaiting != Awaiting::Loaded
                            && entry.reference == id
                    })
                    .is_some()
                {
                    break;
                }
            }
            cursor = list.next(&driver);
        }
        drop(list);
        c_p.erts_proc_lock_main();
    }
    Term::atom(arinsal_term::atoms::TRUE)
}

/// Port of erl_bif_ddll.c:813 (erl_ddll_format_error_int_1).
pub(crate) fn format_error(process: &mut Process, code: Term) -> Term {
    let Ok(owned) = to_owned(code) else {
        return prep_badarg(process);
    };
    let message = match &owned {
        O::Atom(key) => match key.as_str() {
            "inconsistent" => {
                "Driver name and/or driver options are inconsistent with currently loaded driver"
                    .to_owned()
            }
            "linked_in_driver" => {
                "Driver is statically linked and cannot be loaded/unloaded".to_owned()
            }
            "permanent" => "DDLL driver is permanent an cannot be unloaded/loaded".to_owned(),
            "not_loaded" => "DDLL driver is not loaded".to_owned(),
            "not_loaded_by_this_process" => "DDLL driver was not loaded by this process".to_owned(),
            "not_pending" => "DDLL load not pending for this driver name".to_owned(),
            "already_loaded" => "DDLL driver is already loaded successfully".to_owned(),
            "pending_reload" => "Driver reloading is already pending".to_owned(),
            "pending_process" => {
                "Driver is loaded by others when attempting option {reload, pending_driver}"
                    .to_owned()
            }
            other => {
                let Some(code) = ERRCODE_TAB
                    .iter()
                    .find(|(name, _)| *name == other)
                    .map(|(_, code)| *code)
                else {
                    return prep_badarg(process);
                };
                crate::drv::ddll_error(code)
            }
        },
        O::Tuple(items) => match items.as_slice() {
            [O::Atom(tag), O::Int(code)] if tag == "open_error" => {
                let Ok(code) = i32::try_from(*code) else {
                    return prep_badarg(process);
                };
                crate::drv::ddll_error(code)
            }
            _ => return prep_badarg(process),
        },
        _ => return prep_badarg(process),
    };
    build(process, &charlist(&message))
}

/// Port of erl_bif_ddll.c:958 (erts_ddll_proc_dead).
pub(crate) fn proc_dead(scheduler: &Scheduler, c_p: &crate::erl_process::Process) {
    let pid = c_p.pid().into();
    c_p.erts_proc_unlock_main();
    let mut list = driver_list_write();
    let mut cursor = list.first();
    while let Some(driver) = cursor {
        if let Some(handle) = driver.handle()
            && list.state(handle).status != Status::Permanent
        {
            let state = list.state_mut(handle);
            let mut left = 0;
            retain_procs(state, |entry| {
                if entry.pid == pid {
                    if !entry.dereferenced && entry.awaiting == Awaiting::Loaded {
                        dereference_driver(scheduler, handle);
                    }
                    false
                } else {
                    left += usize::from(entry.awaiting == Awaiting::Loaded);
                    true
                }
            });
            if left == 0 {
                if matches!(state.status, Status::Reload | Status::ForceReload) {
                    notify_all(
                        scheduler,
                        state,
                        driver.name_bytes(),
                        Awaiting::AwaitLoad,
                        "DOWN",
                        "load_cancelled",
                    );
                    state.reload = None;
                }
                state.status = Status::Unload;
                if handle.port_count() > 0 && state.flags & FL_KILL_PORTS != 0 {
                    handle.reference();
                    state.status = Status::ForceUnload;
                    drop(list);
                    kill_ports(handle);
                    list = driver_list_write();
                    cursor = list.next(&driver);
                    dereference_driver(scheduler, handle);
                    continue;
                }
            }
        }
        cursor = list.next(&driver);
    }
    drop(list);
    c_p.erts_proc_lock_main();
}

/// Port of erl_bif_ddll.c:1096 (erts_ddll_reference_referenced_driver): an async job
/// keeps the driver loaded.
pub(crate) fn reference_referenced(driver: &Driver) {
    if let Some(handle) = driver.handle() {
        handle.reference_referenced();
    }
}

/// Port of erl_bif_ddll.c:1103 (erts_ddll_dereference_driver): the reference of
/// [`reference_referenced`] ends, which may complete a pending unload.
pub(crate) fn dereference_referenced(scheduler: &Scheduler, driver: &Driver) {
    port_freed(scheduler, driver);
}

/// Port of io.c:3753 (erts_ddll_decrement_port_count) at `terminate_port`. The port's
/// reference to the handle is dropped later, when the port is freed ([`port_freed`]).
pub(crate) fn port_closed(driver: &Driver) {
    if let Some(handle) = driver.handle() {
        let _list = driver_list_read();
        handle.decrement_port_count();
    }
}

/// Port of io.c:489 (erts_port_free, erts_ddll_dereference_driver): the freed port's
/// reference to the driver handle ends.
pub(crate) fn port_freed(scheduler: &Scheduler, driver: &Driver) {
    if let Some(handle) = driver.handle() {
        dereference_driver(scheduler, handle);
    }
}

/// Port of erts/emulator/beam/io.c:7318 (driver_lock_driver) and
/// erl_bif_ddll.c:1022 (erts_ddll_lock_driver): the driver becomes permanent.
/// `false` for a driver that is not dynamically loaded.
pub(crate) fn lock_driver(scheduler: &Scheduler, driver: &Driver) -> bool {
    let mut list = driver_list_write();
    let Some(handle) = driver.handle() else {
        return false;
    };
    let state = list.state_mut(handle);
    for awaiting in [
        Awaiting::AwaitLoad,
        Awaiting::AwaitUnload,
        Awaiting::AwaitUnloadOnly,
    ] {
        notify_all(
            scheduler,
            state,
            driver.name_bytes(),
            awaiting,
            "UP",
            "permanent",
        );
    }
    retain_procs(state, |_| false);
    handle.reference();
    state.status = Status::Permanent;
    true
}

fn taint_list() -> &'static Mutex<Vec<String>> {
    static TAINTS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    TAINTS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Port of erts/emulator/beam/erl_nif.c:4471 (erts_add_taint): a loaded driver or NIF
/// library name, remembered once, in load order.
pub(crate) fn add_taint(name: &str) {
    let mut taints = taint_list().lock().unwrap();
    if !taints.iter().any(|known| known == name) {
        taints.push(name.to_owned());
    }
}

/// Port of erts/emulator/beam/erl_nif.c:4492 (erts_nif_taints) for `system_info(taints)`.
pub(crate) fn taints() -> Vec<String> {
    taint_list().lock().unwrap().clone()
}

/// `system_info(taints)` as an atom list.
pub(crate) fn taint_term(process: &mut Process) -> Term {
    let list = O::list(taints().into_iter().map(O::Atom).collect());
    build(process, &list)
}

/// A string as an Erlang list of bytes.
pub(crate) fn text_term(process: &mut Process, text: &str) -> Term {
    let list = O::list(text.bytes().map(|b| O::Int(i64::from(b))).collect());
    build(process, &list)
}
