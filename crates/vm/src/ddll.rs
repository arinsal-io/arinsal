//! Driver list and `erl_ddll` BIFs.
//! Port of erts/emulator/beam/erl_bif_ddll.c, OTP-29.1.1.
//!
//! The list holds the linked-in drivers (no `DE_Handle`) and dynamically loaded
//! ones. Driver library loading and callbacks live in `arinsal_drv`; this module
//! keeps the per-handle process entries, monitors, reference counts and port
//! counts, and the deferred `ddll_no_more_references` operation.

mod raw;

pub(crate) use raw::DdllString;
use raw::{ProcEntryInfoBuf, TmpName};

use crate::ProcPtr;
use crate::drv::Driver;
use crate::drv::io::{
    Awaiting, DeHandle, DriverListWrite, HandlePtr, HandleState, ProcEntry, ProcEntryPtr, Status,
    driver_list_write, driver_name_atom,
};
use arinsal_term::erl_term::{for_each_list_term, tuple_pair};
use arinsal_term::{HeapReservation, Term, TermBuilder, atoms, global_atoms, pflags};

use crate::Process;
use crate::natives::bif::erts_bif_prep_error;
use crate::natives::erl_unicode::erts_convert_filename_to_encoding;
use arinsal_alloc::typed::ErtsAlcType;

const FL_KILL_PORTS: usize = 1;
/// `ERL_FL_CONSISTENT_MASK`.
const FL_CONSISTENT_MASK: usize = FL_KILL_PORTS;

fn prep_badarg(p: &mut crate::CP<'_>) -> Term {
    erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG)
}

fn error_tuple(p: &mut crate::CP<'_>, reason: Term) -> Term {
    let mut heap = HeapReservation::new(p.heap_mut(), 3);
    TermBuilder::new(&mut heap).tuple2(Term::atom(atoms::ERROR), reason)
}

/// Port of erts/emulator/beam/erl_bif_ddll.c:1792 (pick_list_or_atom), OTP-29.1.1.
fn pick_list_or_atom(term: Term) -> Option<TmpName> {
    if let Some(atom) = term.as_atom() {
        let name = global_atoms().text(atom);
        return (!name.is_empty()).then(|| TmpName::alloc(name.as_bytes()));
    }
    TmpName::from_iolist(term)
}

/// Drop one reference to `dh`; the last one schedules `ddll_no_more_references`. A later
/// reference adds one for the scheduled operation (`erts_ddll_reference_driver`).
// Port of erts/emulator/beam/erl_bif_ddll.c:1080 (erts_ddll_dereference_driver), OTP-29.1.1.
pub(crate) fn erts_ddll_dereference_driver(dh: HandlePtr) {
    if dh.dereference() {
        raw::schedule_no_more_references(dh);
    }
}

// Port of erl_bif_ddll.c (dereference_all_processes), OTP-29.1.1.
fn dereference_all_processes(handle: HandlePtr, state: &mut HandleState) {
    let mut cursor = state.procs.as_deref_mut();
    while let Some(entry) = cursor {
        if entry.awaiting == Awaiting::Loaded {
            debug_assert!(!entry.dereferenced);
            erts_ddll_dereference_driver(handle);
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
fn is_last_user(state: &HandleState, proc: ProcPtr) -> bool {
    let mut found = false;
    for entry in proc_entries(state) {
        if entry.awaiting == Awaiting::Loaded {
            if entry.proc != proc || found {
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
) -> Option<ProcEntryPtr> {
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

// Port of erl_bif_ddll.c (add_proc_loaded, add_proc_loaded_deref), OTP-29.1.1.
fn add_proc(state: &mut HandleState, proc: ProcPtr, awaiting: Awaiting, dereferenced: bool) {
    debug_assert_eq!(awaiting, Awaiting::Loaded);
    state.procs = Some(ProcEntryPtr::alloc(ProcEntry {
        proc,
        awaiting,
        dereferenced,
        reference: 0,
        next: state.procs.take(),
    }));
}

// Port of erl_bif_ddll.c:1436 (add_monitor, add_proc_waiting), OTP-29.1.1.
fn add_monitor(p: &mut crate::CP<'_>, state: &mut HandleState, awaiting: Awaiting) -> Term {
    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
    let id = crate::signals::ref_id(reference)
        .expect("erts_make_ref returns an ordinary local reference");
    state.procs = Some(ProcEntryPtr::alloc(ProcEntry {
        proc: p.proc_ptr(),
        awaiting,
        dereferenced: false,
        reference: id,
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
fn notify_all(state: &mut HandleState, name: &[u8], awaiting: Awaiting, kind: Term, tag: Term) {
    let name = Term::atom(driver_name_atom(name));
    retain_procs(state, |entry| {
        if entry.awaiting != awaiting {
            return true;
        }
        notify_proc(entry.proc, entry.reference, name, kind, tag, None);
        false
    });
}

/// Unload the driver once its handle has no references, notify the processes awaiting
/// the unload, then free the handle or reload the driver on it.
// Port of erl_bif_ddll.c:1124 (ddll_no_more_references), OTP-29.1.1.
fn ddll_no_more_references(handle: HandlePtr) {
    let mut list = driver_list_write();
    if !handle.no_more_references() {
        return;
    }
    debug_assert_ne!(list.state(handle).status, Status::Ok);
    let name = Term::atom(list.do_unload_driver_entry(handle));
    let state = list.state_mut(handle);
    retain_procs(state, |entry| {
        if matches!(
            entry.awaiting,
            Awaiting::AwaitUnload | Awaiting::AwaitUnloadOnly
        ) {
            notify_proc(
                entry.proc,
                entry.reference,
                name,
                Term::atom(atoms::DOWN),
                Term::atom(atoms::UNLOADED),
                None,
            );
            false
        } else {
            true
        }
    });
    if matches!(state.status, Status::Unload | Status::ForceUnload) {
        debug_assert!(state.full_path.is_some());
        state.full_path = None;
        raw::free_handle(handle);
        return;
    }
    let result = reload_driver_entry(&mut list, handle);
    let state = list.state_mut(handle);
    retain_procs(state, |entry| {
        if entry.awaiting == Awaiting::AwaitLoad {
            let (kind, tag) = if result.is_ok() {
                (Term::atom(atoms::UP), Term::atom(atoms::LOADED))
            } else {
                (Term::atom(atoms::DOWN), Term::atom(atoms::LOAD_FAILURE))
            };
            notify_proc(entry.proc, entry.reference, name, kind, tag, result.err());
            false
        } else {
            result.is_ok()
        }
    });
    if result.is_err() {
        debug_assert!(state.full_path.is_none());
        raw::free_handle(handle);
    }
}

// Port of erl_bif_ddll.c (set_driver_reloading), OTP-29.1.1.
fn set_driver_reloading(
    state: &mut HandleState,
    proc: ProcPtr,
    path: &[u8],
    name: &[u8],
    flags: usize,
) {
    add_proc(state, proc, Awaiting::Loaded, true);
    state.status = Status::Reload;
    state.reload_full_path = Some(DdllString::alloc(path));
    state.reload_driver_name = Some(DdllString::alloc(name));
    state.reload_flags = flags;
}

/// Load the pending reload target on the same handle and restore the references of
/// its loading processes.
// Port of erl_bif_ddll.c:1609 (reload_driver_entry), OTP-29.1.1.
fn reload_driver_entry(list: &mut DriverListWrite, handle: HandlePtr) -> Result<(), i32> {
    let state = list.state_mut(handle);
    let path = state.reload_full_path.take().expect("reload path");
    let name = state.reload_driver_name.take().expect("reload name");
    let flags = state.reload_flags;
    state.full_path = None;
    let result = list.do_load_driver_entry(handle, &path, &name);
    drop(path);
    drop(name);
    let state = list.state_mut(handle);
    if result.is_ok() {
        state.status = Status::Ok;
        state.flags = flags;
    }
    restore_process_references(&handle, state);
    result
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

enum TryLoadError {
    /// Immediate soft-error atom (`soft_error_term` in `erl_ddll_try_load_3`).
    Soft(Term),
    /// Driver loader error code (`do_build_load_error` / `build_load_error`).
    LoadCode(i32),
}

// Port of erts/emulator/beam/erl_bif_ddll.c:1747 (build_load_error), OTP-29.1.1.
fn build_try_load_error(p: &mut crate::CP<'_>, error: TryLoadError) -> Term {
    match error {
        TryLoadError::Soft(atom) => error_tuple(p, atom),
        TryLoadError::LoadCode(code) => match load_error_atom(code) {
            Some(name) => error_tuple(p, crate::atom_cache::put(name)),
            None => {
                let mut heap = HeapReservation::new(p.heap_mut(), 6);
                let mut builder = TermBuilder::new(&mut heap);
                let reason = builder.tuple2(
                    Term::atom(atoms::OPEN_ERROR),
                    Term::small(i64::from(code)).expect("driver error code fits a small"),
                );
                builder.tuple2(Term::atom(atoms::ERROR), reason)
            }
        },
    }
}

fn load_error_atom(code: i32) -> Option<&'static str> {
    ERRCODE_TAB
        .iter()
        .find(|(_, c)| *c == code)
        .map(|(name, _)| *name)
}

/// Port of erl_bif_ddll.c (notify_proc), OTP-29.1.1.
fn notify_proc(
    proc: ProcPtr,
    reference: u64,
    name: Term,
    kind: Term,
    tag: Term,
    error: Option<i32>,
) {
    let from = Term::atom(atoms::SYSTEM);
    let error = error.map(|code| (code, load_error_atom(code).map(crate::atom_cache::put)));
    let name_words = arinsal_term::size_object(name);
    let words =
        6 + 3 + name_words + error.map_or(0, |(_, atom)| if atom.is_some() { 3 } else { 6 });
    // `ERTS_CHK_NO_PROC_LOCKS`; `assert_drv_list_rwlocked()`: the entry of `proc` is listed
    // or `proc` is the caller, so the process struct is not freed meanwhile.
    let receiver: &crate::ProcRef = &proc;
    let mut rp_locks = 0;
    let (mut mp, mut hp) = crate::erts_alloc_message_heap(receiver, &mut rp_locks, words);
    let msg = hp.build(&mut mp, words, |heap| {
        let name = arinsal_term::copy_struct(name, heap, name_words);
        let mut builder = TermBuilder::new(heap);
        let reference = builder.local_ref(crate::unique::ordinary_ref_words(reference));
        let tag = if let Some((code, atom)) = error {
            let error = atom.unwrap_or_else(|| {
                builder.tuple2(
                    Term::atom(atoms::OPEN_ERROR),
                    Term::small(i64::from(code)).expect("driver error code fits a small"),
                )
            });
            builder.tuple2(tag, error)
        } else {
            tag
        };
        builder.tuple5(kind, reference, Term::atom(atoms::DRIVER), name, tag)
    });
    crate::erts_queue_message(receiver, rp_locks, mp, msg, from, None);
    drop(hp);
}

/// `FREE_PORT_FLAGS`: a port still initializing is locked and rechecked, a freed one is not.
// Port of erts/emulator/beam/erl_bif_ddll.c:120, OTP-29.1.1.
const FREE_PORT_FLAGS: u32 = crate::drv::SFLGS_DEAD & !crate::drv::SFLG_INITIALIZING;

/// Port of erl_bif_ddll.c:123 (kill_ports_driver_unloaded).
fn kill_ports(handle: HandlePtr) {
    crate::port::port_tab_for_each(|port| {
        if port.port_state() & FREE_PORT_FLAGS != 0 {
            return;
        }
        port.fail_driver_unloaded(handle);
    });
}

/// Port of erl_bif_ddll.c:178 (erl_ddll_try_load_3).
pub(crate) fn try_load(p: &mut crate::CP<'_>, [path, name, options]: [Term; 3]) -> Term {
    const DRIVER_OPTIONS: Term = Term::atom(atoms::DRIVER_OPTIONS);
    const KILL_PORTS: Term = Term::atom(atoms::KILL_PORTS);
    const MONITOR: Term = Term::atom(atoms::MONITOR);
    const RELOAD: Term = Term::atom(atoms::RELOAD);
    const PENDING_DRIVER: Term = Term::atom(atoms::PENDING_DRIVER);
    const PENDING: Term = Term::atom(atoms::PENDING);

    let mut flags = 0;
    let mut monitor = 0u8;
    let mut reload = 0u8;
    if for_each_list_term(options, |option| {
        let (key, value) = tuple_pair(option).ok_or(())?;
        if key == DRIVER_OPTIONS {
            for_each_list_term(value, |item| {
                if item != KILL_PORTS {
                    return Err(());
                }
                flags |= FL_KILL_PORTS;
                Ok(())
            })
            .map_err(|_| ())
        } else if key == MONITOR {
            if value == PENDING_DRIVER {
                monitor = 1;
            } else if value == PENDING {
                monitor = 2;
            } else {
                return Err(());
            }
            Ok(())
        } else if key == RELOAD {
            if value == PENDING_DRIVER {
                reload = 1;
            } else if value == PENDING {
                reload = 2;
            } else {
                return Err(());
            }
            Ok(())
        } else {
            Err(())
        }
    })
    .is_err()
    {
        return prep_badarg(p);
    }
    let Some(name) = pick_list_or_atom(name) else {
        return prep_badarg(p);
    };
    let Some(mut path) =
        erts_convert_filename_to_encoding(path, ErtsAlcType::DDLL_TMP_BUF, name.len() + 2)
    else {
        return prep_badarg(p);
    };
    let mut path_len = path.bytes().len();
    while path_len > 0 && matches!(path.bytes()[path_len - 1], b'/' | b'\\') {
        path_len -= 1;
    }
    path.replace_suffix(path_len, &[b"/", &name]);
    let c_p = p.proc_ptr();
    c_p.erts_proc_unlock_main();
    let mut list = driver_list_write();
    let (handle, ok_term, kill) = match try_load_locked(
        &mut list,
        c_p,
        path.as_c_str().to_bytes(),
        &name,
        flags,
        reload,
        &mut monitor,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            drop(list);
            p.process().erts_proc_lock_main();
            return build_try_load_error(p, error);
        }
    };
    if kill {
        handle.reference();
        list.state_mut(handle).status = Status::ForceReload;
        drop(list);
        kill_ports(handle);
        list = driver_list_write();
        erts_ddll_dereference_driver(handle);
    }

    handle.reference();
    drop(list);
    p.process().erts_proc_lock_main();
    let mut list = driver_list_write();
    erts_ddll_dereference_driver(handle);
    p.heap_mut().set_flag(pflags::F_USING_DDLL, true);
    let reference =
        (monitor > 0).then(|| add_monitor(p, list.state_mut(handle), Awaiting::AwaitLoad));
    load_result(p, ok_term, reference)
}

// Port of erl_bif_ddll.c (erl_ddll_try_load_3), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn try_load_locked(
    list: &mut DriverListWrite,
    proc: ProcPtr,
    path: &[u8],
    name: &[u8],
    flags: usize,
    reload: u8,
    monitor: &mut u8,
) -> Result<(HandlePtr, Term, bool), TryLoadError> {
    let Some(driver) = list.find(|driver| driver.name_bytes() == name) else {
        if reload != 0 {
            return Err(TryLoadError::Soft(Term::atom(atoms::NOT_LOADED)));
        }
        // Port of erl_bif_ddll.c:1573 (load_driver_entry).
        let handle = DeHandle::alloc();
        if let Err(code) = list.do_load_driver_entry(handle, path, name) {
            raw::free_handle(handle);
            return Err(TryLoadError::LoadCode(code));
        }
        let state = list.state_mut(handle);
        state.flags = flags;
        add_proc(state, proc, Awaiting::Loaded, false);
        handle.first_reference();
        *monitor = 0;
        return Ok((handle, Term::atom(atoms::LOADED), false));
    };
    let Some(handle) = driver.handle() else {
        return Err(TryLoadError::Soft(Term::atom(atoms::LINKED_IN_DRIVER)));
    };
    let state = list.state_mut(handle);
    match state.status {
        Status::Ok => {
            let is_last = is_last_user(state, proc);
            if reload == 1 && !is_last {
                return Err(TryLoadError::Soft(Term::atom(atoms::PENDING_PROCESS)));
            }
            if reload != 0 {
                if state.flags & FL_CONSISTENT_MASK != flags & FL_CONSISTENT_MASK {
                    return Err(TryLoadError::Soft(Term::atom(atoms::INCONSISTENT)));
                }
                let Some(old) = remove_proc_entry(state, |entry| {
                    entry.proc == proc && entry.awaiting == Awaiting::Loaded
                }) else {
                    return Err(TryLoadError::Soft(Term::atom(
                        atoms::NOT_LOADED_BY_THIS_PROCESS,
                    )));
                };
                erts_ddll_dereference_driver(handle);
                drop(old);
                dereference_all_processes(handle, state);
                set_driver_reloading(state, proc, path, name, flags);
                Ok((
                    handle,
                    Term::atom(if reload == 1 {
                        atoms::PENDING_DRIVER
                    } else {
                        atoms::PENDING_PROCESS
                    }),
                    state.flags & FL_KILL_PORTS != 0,
                ))
            } else {
                if state.full_path.as_deref() != Some(path)
                    || state.flags & FL_CONSISTENT_MASK != flags & FL_CONSISTENT_MASK
                {
                    return Err(TryLoadError::Soft(Term::atom(atoms::INCONSISTENT)));
                }
                add_proc(state, proc, Awaiting::Loaded, false);
                handle.reference();
                *monitor = 0;
                Ok((handle, Term::atom(atoms::ALREADY_LOADED), false))
            }
        }
        Status::Unload | Status::ForceUnload => {
            if reload != 0 {
                return Err(TryLoadError::Soft(Term::atom(
                    atoms::NOT_LOADED_BY_THIS_PROCESS,
                )));
            }
            if state.full_path.as_deref() != Some(path)
                || state.flags & FL_CONSISTENT_MASK != flags & FL_CONSISTENT_MASK
            {
                return Err(TryLoadError::Soft(Term::atom(atoms::INCONSISTENT)));
            }
            state.status = Status::Ok;
            notify_all(
                state,
                name,
                Awaiting::AwaitUnload,
                Term::atom(atoms::UP),
                Term::atom(atoms::UNLOAD_CANCELLED),
            );
            add_proc(state, proc, Awaiting::Loaded, false);
            handle.reference();
            *monitor = 0;
            Ok((handle, Term::atom(atoms::ALREADY_LOADED), false))
        }
        Status::Reload | Status::ForceReload => {
            if reload != 0 {
                return Err(TryLoadError::Soft(Term::atom(atoms::PENDING_RELOAD)));
            }
            let reload_path = state.reload_full_path.as_deref().expect("reload path");
            if reload_path != path
                || state.reload_flags & FL_CONSISTENT_MASK != flags & FL_CONSISTENT_MASK
            {
                return Err(TryLoadError::Soft(Term::atom(atoms::INCONSISTENT)));
            }
            add_proc(state, proc, Awaiting::Loaded, true);
            *monitor += 1;
            Ok((handle, Term::atom(atoms::PENDING_DRIVER), false))
        }
        Status::Permanent => Err(TryLoadError::Soft(Term::atom(atoms::PERMANENT))),
    }
}

/// Port of erl_bif_ddll.c:489 (erl_ddll_try_unload_2).
pub(crate) fn try_unload(p: &mut crate::CP<'_>, args: [Term; 2]) -> Term {
    let c_p = p.proc_ptr();
    c_p.erts_proc_unlock_main();
    let (name, mut kill, mut monitor) = match unload_options(args) {
        Some(options) => options,
        None => {
            c_p.erts_proc_lock_main();
            return prep_badarg(p);
        }
    };
    let mut list = driver_list_write();
    let result = (|| {
        let driver = list
            .find(|driver| driver.name_bytes() == &*name)
            .ok_or(Term::atom(atoms::NOT_LOADED))?;
        let handle = driver.handle().ok_or(Term::atom(atoms::LINKED_IN_DRIVER))?;
        let state = list.state_mut(handle);
        if state.status == Status::Permanent {
            return Err(Term::atom(atoms::PERMANENT));
        }
        if state.flags & FL_KILL_PORTS != 0 {
            kill = 1;
        }
        match remove_proc_entry(state, |entry| {
            entry.proc == c_p && entry.awaiting == Awaiting::Loaded
        }) {
            None if num_procs(state, Awaiting::Loaded) > 0 => {
                return Err(Term::atom(atoms::NOT_LOADED_BY_THIS_PROCESS));
            }
            Some(entry) if !entry.dereferenced => erts_ddll_dereference_driver(handle),
            _ => {}
        }
        let ok_term = if num_procs(state, Awaiting::Loaded) > 0 {
            monitor -= 1;
            Term::atom(atoms::PENDING_PROCESS)
        } else {
            if matches!(state.status, Status::Reload | Status::ForceReload) {
                notify_all(
                    state,
                    driver.name_bytes(),
                    Awaiting::AwaitLoad,
                    Term::atom(atoms::DOWN),
                    Term::atom(atoms::LOAD_CANCELLED),
                );
                state.reload_full_path = None;
                state.reload_driver_name = None;
                state.reload_flags = 0;
            }
            if handle.port_count() > 0 {
                kill += 1;
            }
            state.status = Status::Unload;
            Term::atom(atoms::PENDING_DRIVER)
        };
        Ok((handle, ok_term))
    })();
    let (handle, ok_term) = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            drop(list);
            drop(name);
            p.process().erts_proc_lock_main();
            return error_tuple(p, error);
        }
    };
    if kill > 1 {
        handle.reference();
        list.state_mut(handle).status = Status::ForceUnload;
        drop(list);
        kill_ports(handle);
        list = driver_list_write();
        erts_ddll_dereference_driver(handle);
    }

    handle.reference();
    drop(list);
    p.process().erts_proc_lock_main();
    let mut list = driver_list_write();
    erts_ddll_dereference_driver(handle);
    drop(name);
    p.heap_mut().set_flag(pflags::F_USING_DDLL, true);
    let reference =
        (monitor > 0).then(|| add_monitor(p, list.state_mut(handle), Awaiting::AwaitUnload));
    let result = load_result(p, ok_term, reference);
    if kill > 1 && Process::erts_proc_is_exiting(p.process()) {
        p.heap_mut().abi.catches = 0;
        return erts_bif_prep_error(
            p,
            arinsal_term::exc::EXTAG_EXIT | arinsal_term::exc::EXF_PANIC,
        );
    }
    result
}

// Port of erl_bif_ddll.c (erl_ddll_try_unload_2), OTP-29.1.1.
fn unload_options([name, options]: [Term; 2]) -> Option<(TmpName, i32, i32)> {
    const KILL_PORTS: Term = Term::atom(atoms::KILL_PORTS);
    const MONITOR: Term = Term::atom(atoms::MONITOR);
    const PENDING_DRIVER: Term = Term::atom(atoms::PENDING_DRIVER);
    const PENDING: Term = Term::atom(atoms::PENDING);

    let mut kill = 0;
    let mut monitor: i32 = 0;
    for_each_list_term(options, |option| {
        if option == KILL_PORTS {
            kill = 1;
            return Ok(());
        }
        let (key, value) = tuple_pair(option).ok_or(())?;
        if key != MONITOR {
            return Err(());
        }
        if value == PENDING_DRIVER {
            monitor = 1;
        } else if value == PENDING {
            monitor = 2;
        } else {
            return Err(());
        }
        Ok(())
    })
    .ok()?;
    let name = pick_list_or_atom(name)?;
    Some((name, kill, monitor))
}

// Port of erl_bif_ddll.c (erl_ddll_try_load_3, erl_ddll_try_unload_2), OTP-29.1.1.
fn load_result(p: &mut crate::CP<'_>, ok_term: Term, reference: Option<Term>) -> Term {
    match reference {
        None => {
            let mut heap = HeapReservation::new(p.heap_mut(), 3);
            TermBuilder::new(&mut heap).tuple2(Term::atom(atoms::OK), ok_term)
        }
        Some(reference) => {
            let mut heap = HeapReservation::new(p.heap_mut(), 4);
            TermBuilder::new(&mut heap).tuple3(Term::atom(atoms::OK), ok_term, reference)
        }
    }
}

/// Port of erl_bif_ddll.c:666 (erl_ddll_loaded_drivers_0).
pub(crate) fn loaded_drivers(p: &mut crate::CP<'_>) -> Term {
    let list = driver_list_write();
    let mut words = 3;
    let mut cursor = list.first();
    while let Some(driver) = cursor {
        words += 2 * driver.name_bytes().len() + 2;
        cursor = list.next(driver);
    }
    let mut heap = HeapReservation::new(p.heap_mut(), words);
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
        cursor = list.next(driver);
    }
    builder.tuple2(Term::atom(arinsal_term::atoms::OK), names)
}

/// Port of erl_bif_ddll.c:694 (erl_ddll_info_2).
pub(crate) fn info(p: &mut crate::CP<'_>, [name, item]: [Term; 2]) -> Term {
    const PROCESSES: Term = Term::atom(atoms::PROCESSES);
    const AWAITING_LOAD: Term = Term::atom(atoms::AWAITING_LOAD);
    const AWAITING_UNLOAD: Term = Term::atom(atoms::AWAITING_UNLOAD);
    const DRIVER_OPTIONS: Term = Term::atom(atoms::DRIVER_OPTIONS);
    const PORT_COUNT: Term = Term::atom(atoms::PORT_COUNT);
    const LINKED_IN_DRIVER: Term = Term::atom(atoms::LINKED_IN_DRIVER);
    const PERMANENT: Term = Term::atom(atoms::PERMANENT);

    let Some(name) = pick_list_or_atom(name) else {
        return prep_badarg(p);
    };
    if !item.is_atom() {
        return prep_badarg(p);
    }
    let list = driver_list_write();
    let Some(driver) = list.find(|driver| driver.name_bytes() == &*name) else {
        return prep_badarg(p);
    };
    let handle = driver.handle();
    let state = handle.map(|handle| list.state(handle));
    let permanent = state.is_some_and(|state| state.status == Status::Permanent);
    let filter = match item {
        PROCESSES => Awaiting::Loaded,
        AWAITING_LOAD => Awaiting::AwaitLoad,
        AWAITING_UNLOAD => Awaiting::AwaitUnload,
        DRIVER_OPTIONS => {
            return match state {
                None => LINKED_IN_DRIVER,
                Some(h) if h.flags & FL_CONSISTENT_MASK & FL_KILL_PORTS != 0 => {
                    let mut heap = HeapReservation::new(p.heap_mut(), 2);
                    TermBuilder::new(&mut heap).cons(Term::atom(atoms::KILL_PORTS), Term::NIL)
                }
                Some(_) => Term::NIL,
            };
        }
        PORT_COUNT => {
            return match handle {
                None => LINKED_IN_DRIVER,
                Some(_) if permanent => PERMANENT,
                Some(h) => Term::make_small(i64::from(h.port_count())),
            };
        }
        LINKED_IN_DRIVER => {
            return Term::atom(if handle.is_none() {
                atoms::TRUE
            } else {
                atoms::FALSE
            });
        }
        PERMANENT => {
            return Term::atom(if permanent { atoms::TRUE } else { atoms::FALSE });
        }
        _ => return prep_badarg(p),
    };
    match state {
        None => LINKED_IN_DRIVER,
        Some(_) if permanent => PERMANENT,
        Some(h) => {
            let info = build_proc_info(h, filter);
            let mut heap = HeapReservation::new(p.heap_mut(), 5 * info.counts().len());
            let mut builder = TermBuilder::new(&mut heap);
            let mut result = Term::NIL;
            for (pid, count) in info.counts() {
                let pair = builder.tuple2(pid, Term::make_small(count as i64));
                result = builder.cons(pair, result);
            }
            drop(list);
            result
        }
    }
}

// Port of erl_bif_ddll.c (build_proc_info), OTP-29.1.1.
fn build_proc_info(state: &HandleState, filter: Awaiting) -> ProcEntryInfoBuf {
    let mut info = ProcEntryInfoBuf::new();
    for entry in proc_entries(state) {
        let status = if entry.awaiting == Awaiting::AwaitUnloadOnly {
            Awaiting::AwaitUnload
        } else {
            entry.awaiting
        };
        if status == filter {
            info.add(entry.proc.id(), entry.proc, status);
        }
    }
    info
}

/// Port of erl_bif_ddll.c:884 (erts_ddll_monitor_driver), with notify_when_loaded
/// and notify_when_unloaded (erl_bif_ddll.c:1219-1300).
pub(crate) fn monitor(p: &mut crate::CP<'_>, [kind, description]: [Term; 2]) -> Term {
    const LOADED: Term = Term::atom(atoms::LOADED);
    const UNLOADED: Term = Term::atom(atoms::UNLOADED);
    const UNLOADED_ONLY: Term = Term::atom(atoms::UNLOADED_ONLY);

    if kind != Term::atom(atoms::DRIVER) {
        return prep_badarg(p);
    }
    let Some((name_term, what)) = tuple_pair(description) else {
        return prep_badarg(p);
    };
    let Some(name) = pick_list_or_atom(name_term) else {
        return prep_badarg(p);
    };
    let flag = match what {
        LOADED => Awaiting::AwaitLoad,
        UNLOADED => Awaiting::AwaitUnload,
        UNLOADED_ONLY => Awaiting::AwaitUnloadOnly,
        _ => return prep_badarg(p),
    };
    let c_p = p.proc_ptr();
    let mut list = driver_list_write();
    let driver = list.find(|driver| driver.name_bytes() == &*name);
    let (kind, tag) = match driver.as_ref().map(|driver| driver.handle()) {
        None => (Term::atom(atoms::DOWN), Term::atom(atoms::UNLOADED)),
        Some(None) => (Term::atom(atoms::UP), Term::atom(atoms::PERMANENT)),
        Some(Some(handle)) => {
            let state = list.state_mut(handle);
            match (flag, state.status) {
                (_, Status::Permanent) => (Term::atom(atoms::UP), Term::atom(atoms::PERMANENT)),
                (Awaiting::AwaitLoad, Status::Ok) => {
                    (Term::atom(atoms::UP), Term::atom(atoms::LOADED))
                }
                (Awaiting::AwaitLoad, Status::Unload | Status::ForceUnload) => {
                    (Term::atom(atoms::DOWN), Term::atom(atoms::LOAD_CANCELLED))
                }
                _ => {
                    p.heap_mut().set_flag(pflags::F_USING_DDLL, true);
                    return add_monitor(p, state, flag);
                }
            }
        }
    };
    // Port of erts/emulator/beam/erl_bif_ddll.c:1270,1303 (notify_when_loaded,
    // notify_when_unloaded), OTP-29.1.1.
    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
    let id = crate::signals::ref_id(reference)
        .expect("erts_make_ref returns an ordinary local reference");
    p.process().erts_proc_unlock_main();
    notify_proc(c_p, id, name_term, kind, tag, None);
    drop(list);
    c_p.erts_proc_lock_main();
    reference
}

/// Port of erl_bif_ddll.c:641 (erl_ddll_demonitor_1) and :924 (erts_ddll_remove_monitor).
pub(crate) fn demonitor(p: &mut crate::CP<'_>, reference: Term) -> Term {
    let Some(numbers) = reference.local_ref_numbers() else {
        return if reference.is_magic_ref() {
            Term::atom(atoms::TRUE)
        } else {
            prep_badarg(p)
        };
    };
    let id = crate::unique::ordinary_ref_key(numbers);
    if p.heap().has_flag(pflags::F_USING_DDLL) {
        let c_p = p.proc_ptr();
        c_p.erts_proc_unlock_main();
        let mut list = driver_list_write();
        let mut cursor = list.first();
        while let Some(driver) = cursor {
            if let Some(handle) = driver.handle() {
                let state = list.state_mut(handle);
                if state.status != Status::Permanent
                    && remove_proc_entry(state, |entry| {
                        entry.proc == c_p
                            && entry.awaiting != Awaiting::Loaded
                            && entry.reference == id
                    })
                    .is_some()
                {
                    break;
                }
            }
            cursor = list.next(driver);
        }
        drop(list);
        p.process().erts_proc_lock_main();
    }
    Term::atom(atoms::TRUE)
}

/// Port of erl_bif_ddll.c:813 (erl_ddll_format_error_int_1).
pub(crate) fn format_error(p: &mut crate::CP<'_>, code: Term) -> Term {
    const INCONSISTENT: Term = Term::atom(atoms::INCONSISTENT);
    const LINKED_IN_DRIVER: Term = Term::atom(atoms::LINKED_IN_DRIVER);
    const PERMANENT: Term = Term::atom(atoms::PERMANENT);
    const NOT_LOADED: Term = Term::atom(atoms::NOT_LOADED);
    const NOT_LOADED_BY_THIS_PROCESS: Term = Term::atom(atoms::NOT_LOADED_BY_THIS_PROCESS);
    const NOT_PENDING: Term = Term::atom(atoms::NOT_PENDING);
    const ALREADY_LOADED: Term = Term::atom(atoms::ALREADY_LOADED);
    const PENDING_RELOAD: Term = Term::atom(atoms::PENDING_RELOAD);
    const PENDING_PROCESS: Term = Term::atom(atoms::PENDING_PROCESS);

    let message: &[u8] = match code {
        INCONSISTENT => {
            b"Driver name and/or driver options are inconsistent with currently loaded driver"
        }
        LINKED_IN_DRIVER => b"Driver is statically linked and cannot be loaded/unloaded",
        PERMANENT => b"DDLL driver is permanent an cannot be unloaded/loaded",
        NOT_LOADED => b"DDLL driver is not loaded",
        NOT_LOADED_BY_THIS_PROCESS => b"DDLL driver was not loaded by this process",
        NOT_PENDING => b"DDLL load not pending for this driver name",
        ALREADY_LOADED => b"DDLL driver is already loaded successfully",
        PENDING_RELOAD => b"Driver reloading is already pending",
        PENDING_PROCESS => {
            b"Driver is loaded by others when attempting option {reload, pending_driver}"
        }
        _ => {
            // Port of erl_bif_ddll.c:1722 (errdesc_to_code), OTP-29.1.1.
            let errint = if let Some(atom) = code.as_atom() {
                let text = global_atoms().text(atom);
                let Some(code) = ERRCODE_TAB
                    .iter()
                    .find(|(name, _)| *name == text)
                    .map(|(_, code)| *code)
                else {
                    return prep_badarg(p);
                };
                code
            } else if let Some((tag, code_term)) = tuple_pair(code)
                && tag == Term::atom(atoms::OPEN_ERROR)
            {
                let Some(code) = code_term.as_small().and_then(|n| i32::try_from(n).ok()) else {
                    return prep_badarg(p);
                };
                code
            } else {
                return prep_badarg(p);
            };
            // erts takes `lock_drv_list` around `erts_ddll_error`.
            let list = driver_list_write();
            crate::drv::ddll_error(&list, errint).to_bytes()
        }
    };
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut())).bytes_to_list(message)
}

/// Remove the entries of the exiting process `p`, which holds `plocks`, from every driver
/// handle, dereferencing the drivers it loaded.
// Port of erts/emulator/beam/erl_bif_ddll.c:958 (erts_ddll_proc_dead), OTP-29.1.1.
pub(crate) fn erts_ddll_proc_dead(p: ProcPtr, plocks: crate::ErtsProcLocks) {
    p.erts_proc_unlock(plocks);
    let mut list = driver_list_write();
    let mut cursor = list.first();
    while let Some(driver) = cursor {
        if let Some(handle) = driver.handle()
            && list.state(handle).status != Status::Permanent
        {
            let state = list.state_mut(handle);
            let mut left = 0;
            retain_procs(state, |entry| {
                if entry.proc == p {
                    if !entry.dereferenced && entry.awaiting == Awaiting::Loaded {
                        erts_ddll_dereference_driver(handle);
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
                        state,
                        driver.name_bytes(),
                        Awaiting::AwaitLoad,
                        Term::atom(atoms::DOWN),
                        Term::atom(atoms::LOAD_CANCELLED),
                    );
                    state.reload_full_path = None;
                    state.reload_driver_name = None;
                    state.reload_flags = 0;
                }
                state.status = Status::Unload;
                if handle.port_count() > 0 && state.flags & FL_KILL_PORTS != 0 {
                    handle.reference();
                    state.status = Status::ForceUnload;
                    drop(list);
                    kill_ports(handle);
                    list = driver_list_write();
                    cursor = list.next(driver);
                    erts_ddll_dereference_driver(handle);
                    continue;
                }
            }
        }
        cursor = list.next(driver);
    }
    drop(list);
    p.erts_proc_lock(plocks);
}

/// Port of erl_bif_ddll.c:1096 (erts_ddll_reference_referenced_driver), OTP-29.1.1.
pub(crate) fn erts_ddll_reference_referenced_driver(handle: HandlePtr) {
    handle.reference_referenced();
}

/// Port of erts/emulator/beam/io.c:7318 (driver_lock_driver) and
/// erl_bif_ddll.c:1022 (erts_ddll_lock_driver): the driver becomes permanent.
/// `false` for a driver that is not dynamically loaded.
pub(crate) fn lock_driver(driver: &Driver) -> bool {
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
            state,
            driver.name_bytes(),
            awaiting,
            Term::atom(atoms::UP),
            Term::atom(atoms::PERMANENT),
        );
    }
    retain_procs(state, |_| false);
    handle.reference();
    state.status = Status::Permanent;
    true
}

/// A string as an Erlang list of bytes (`erts_bld_string_n`).
// Port of erts/emulator/beam/utils.c (erts_bld_string_n), OTP-29.1.1.
pub(crate) fn text_term(p: &mut crate::CP<'_>, text: &str) -> Term {
    let bytes = text.as_bytes();
    let mut heap = HeapReservation::new(p.heap_mut(), 2 * bytes.len());
    let mut builder = TermBuilder::new(&mut heap);
    let mut list = Term::NIL;
    for &byte in bytes.iter().rev() {
        list = builder.cons(Term::make_small(i64::from(byte)), list);
    }
    list
}
