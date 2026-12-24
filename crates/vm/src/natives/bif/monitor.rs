//! `monitor/2,3`, `demonitor/1,2`, `alias/1` and `unalias/1`.
//!
//! Port of erts/emulator/beam/bif.c (monitor_2, monitor_3, monitor, demonitor_1, demonitor_2,
//! demonitor, alias_1, unalias_1), OTP-29.1.1.

use super::bif_h::badarg_ext;
use super::bif_h::bif_badarg;
use super::bif_h::erts_bif_prep_error;
use super::bif_h::erts_bif_prep_yield_return;
use crate::Pid;
use crate::Process;
use crate::monitor_link::node_type;
use crate::proc_create::ProcessMonitor;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::atoms;

/// `monitor/2`.
// Port of erts/emulator/beam/bif.c:1030 (monitor_2), OTP-29.1.1.
pub(crate) extern "C" fn monitor_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    monitor(p, args[0], args[1], 0, None)
}

/// `monitor/3`.
// Port of erts/emulator/beam/bif.c:1036 (monitor_3), OTP-29.1.1.
pub(crate) extern "C" fn monitor_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<3>(reg);
    let Some((add_oflags, tag)) = erts_monitor_opts(args[2]) else {
        std::hint::cold_path();
        return badarg_ext(p, Term::atom(atoms::BADOPT));
    };
    monitor(p, args[0], args[1], add_oflags, tag)
}

/// `demonitor/1`.
// Port of erts/emulator/beam/bif.c:598 (demonitor_1), OTP-29.1.1.
pub(crate) extern "C" fn demonitor_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<1>(reg);
    match erts_demonitor(p, args[0]) {
        Ok((Demonitor::False | Demonitor::True, _)) => Term::atom(atoms::TRUE),
        Ok((Demonitor::Yield, _)) => erts_bif_prep_yield_return(p, Term::atom(atoms::TRUE)),
        Err(()) => erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG),
    }
}

/// `demonitor/2`.
// Port of erts/emulator/beam/bif.c:613 (demonitor_2), OTP-29.1.1.
pub(crate) extern "C" fn demonitor_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    let Some((flush, info)) = crate::signals::demonitor_flags(args[1]) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    let (res, multi) = match erts_demonitor(p, args[0]) {
        Ok(state) => state,
        Err(()) => {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
    };
    let result = Term::atom(if info && res == Demonitor::False {
        atoms::FALSE
    } else {
        atoms::TRUE
    });
    match res {
        Demonitor::False | Demonitor::True => {
            if flush && (res == Demonitor::False || multi) {
                return crate::signals::flush_monitor_trap(p, args[0], multi, result);
            }
            result
        }
        // Return true after yield.
        Demonitor::Yield if flush => {
            crate::bif_traps::vbump_all_reds(p);
            crate::signals::flush_monitor_trap(p, args[0], multi, result)
        }
        Demonitor::Yield => erts_bif_prep_yield_return(p, result),
    }
}

/// `monitor(Type, Item [, Opts])`: `erts_monitor_opts` for `monitor/3`, then the type arms.
// Port of erts/emulator/beam/bif.c:758 (monitor), OTP-29.1.1.
fn monitor(
    p: &mut crate::CP<'_>,
    kind: Term,
    target: Term,
    add_oflags: u32,
    tag: Option<Term>,
) -> Term {
    if kind == Term::atom(atoms::PROCESS) {
        // `is_internal_pid`, then `is_atom` (a local name).
        if let Some(pid) = Pid::from_term(target) {
            return monitor_process(p, Some(pid), Term::NIL, target, add_oflags, tag);
        }
        return monitor_process_other(p, target, add_oflags, tag);
    }
    monitor_non_process(p, kind, target, add_oflags, tag)
}

#[cold]
#[inline(never)]
fn monitor_process_other(
    p: &mut crate::CP<'_>,
    target: Term,
    add_oflags: u32,
    tag: Option<Term>,
) -> Term {
    if let Some(name) = target.as_atom() {
        let pid = crate::register::whereis_proc(Some(p.process()), name);
        return monitor_process(p, pid, target, target, add_oflags, tag);
    }
    // `is_external_pid` of another node: the distribution.
    if let Some(dep) = crate::dist::monitor_dist_entry(target) {
        return crate::dist::monitor_remote(p, target, add_oflags, tag, &dep);
    }
    // `is_tuple(target)`: `{Name, Node}`. A node other than `nonode@nohost` is badarg while this
    // node is not alive, before `erts_find_or_insert_dist_entry` can create its entry.
    if let Some((name, node)) = crate::dist::name_node_tuple(target) {
        if node != atoms::NONAME && !crate::dist::erts_is_this_node_alive() {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        let dep = crate::node_tables::find_or_insert_dist_entry(node);
        if !dep.is_this() {
            return crate::dist::monitor_remote(p, target, add_oflags, tag, &dep);
        }
        // This node: a local name.
        let pid = crate::register::whereis_proc(Some(p.process()), name);
        return monitor_process(p, pid, Term::atom(name), target, add_oflags, tag);
    }
    // A pid of another incarnation of this node never matches a live process.
    if target.classify() == arinsal_term::TermKind::Pid {
        return monitor_process(p, None, Term::NIL, target, add_oflags, tag);
    }
    erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG)
}

#[cold]
#[inline(never)]
fn monitor_non_process(
    p: &mut crate::CP<'_>,
    kind: Term,
    target: Term,
    add_oflags: u32,
    tag: Option<Term>,
) -> Term {
    let me = p.process().pid();
    if kind == Term::atom(atoms::PORT) {
        return crate::signals::monitor_port(p, me, target, add_oflags, tag);
    }
    if kind == Term::atom(atoms::TIME_OFFSET) {
        // Port of erts/emulator/beam/bif.c:952-964 (monitor, am_time_offset) and
        // erl_time_sup.c:1964-1970 (erts_monitor_time_offset), OTP-29.1.1.
        if target != Term::atom(atoms::CLOCK_SERVICE) {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        let ref_term = if add_oflags & crate::monitor_link::node_flag::STATE_ALIAS_MASK != 0 {
            crate::natives::erl_bif_unique::erts_make_pid_ref(p)
        } else {
            crate::natives::erl_bif_unique::erts_make_ref(p)
        };
        let (origin, target_half) = ProcessMonitor::create_with_oflags(
            node_type::MONITOR_TIME_OFFSET,
            ref_term,
            add_oflags,
            me.into(),
            target,
            Term::NIL,
            tag,
        );
        p.monitors_mut().insert(origin);
        crate::natives::erl_time_sup::erts_monitor_time_offset(target_half);
        if add_oflags & crate::monitor_link::node_flag::PRIO_ML != 0 {
            p.prio_item_added(crate::receive::PrioItemType::Monitor);
        }
        return ref_term;
    }
    badarg_ext(p, Term::atom(atoms::BADTYPE))
}

/// The `local_process` arm of `monitor`: one `erts_monitor_create` for both halves, the origin
/// into `ERTS_P_MONITORS(c_p)`, the target half sent by `erts_proc_sig_send_monitor`; a target
/// that does not exist gets the `noproc` DOWN.
// Port of erts/emulator/beam/bif.c:779 (monitor: local_process) and erl_proc_sig_queue.c:2954
// (erts_proc_sig_send_monitor), OTP-29.1.1.
#[inline]
fn monitor_process(
    p: &mut crate::CP<'_>,
    pid: Option<Pid>,
    name: Term,
    target: Term,
    add_oflags: u32,
    tag: Option<Term>,
) -> Term {
    let me = p.process().pid();
    let ref_term = if add_oflags & crate::monitor_link::node_flag::STATE_ALIAS_MASK != 0 {
        crate::natives::erl_bif_unique::erts_make_pid_ref(p)
    } else {
        crate::natives::erl_bif_unique::erts_make_ref(p)
    };
    // No monitoring of self.
    if pid == Some(me) {
        return ref_term;
    }
    // `erts_proc_sig_send_monitor(c_p, ...)` keeps both `c_p` and its scheduler data at the
    // proc_queue_signal call, where a normal scheduler holds the monitor as pending_signal.
    if let Some(pid) = pid {
        let (origin, target_half) = ProcessMonitor::create_with_oflags(
            node_type::MONITOR_PROC,
            ref_term,
            add_oflags,
            me.into(),
            pid.into(),
            name,
            crate::signals::monitor_tag(tag),
        );
        p.monitors_mut().insert(origin);
        match crate::erts_proc_sig_send_monitor(Some(p.process()), me.into(), pid, target_half) {
            Ok(()) => {
                if add_oflags & crate::monitor_link::node_flag::PRIO_ML != 0 {
                    std::hint::cold_path();
                    // bif.c monitor `done:` (add_oflags & ERTS_ML_FLG_PRIO_ML).
                    p.prio_item_added(crate::receive::PrioItemType::Monitor);
                }
            }
            Err(half) => {
                crate::erl_proc_sig_queue::send_noproc_down_half(p, pid, half);
            }
        }
    } else {
        crate::signals::send_noproc_down(p, me, ref_term, name, pid, target, add_oflags, tag);
    }
    ref_term
}

/// `erts_monitor_opts(opts, &tag)`: the `add_oflags` (`ERTS_ML_FLG_PRIO_ML` and the
/// `ERTS_ML_STATE_ALIAS_*` state) and the tag (`None` for `THE_NON_VALUE`); `None` is the
/// `(Uint32) ~0` of a bad option list.
// Port of erts/emulator/beam/bif.c:702 (erts_monitor_opts), OTP-29.1.1.
pub(crate) fn erts_monitor_opts(opts: Term) -> Option<(u32, Option<Term>)> {
    use crate::monitor_link::node_flag;
    let mut add_oflags = 0;
    let mut tag = None;
    let mut bad = false;
    crate::signals::each_list_item(opts, |opt| {
        if bad {
            return;
        }
        if opt == Term::atom(atoms::PRIORITY) {
            add_oflags |= node_flag::PRIO_ML;
            return;
        }
        match arinsal_term::erl_term::tuple_pair(opt) {
            Some((key, value)) if key == Term::atom(atoms::ALIAS) => {
                add_oflags &= !node_flag::STATE_ALIAS_MASK;
                if value == Term::atom(atoms::EXPLICIT_UNALIAS) {
                    add_oflags |= node_flag::STATE_ALIAS_UNALIAS;
                } else if value == Term::atom(atoms::DEMONITOR) {
                    add_oflags |= node_flag::STATE_ALIAS_DEMONITOR;
                } else if value == Term::atom(atoms::REPLY_DEMONITOR) {
                    add_oflags |= node_flag::STATE_ALIAS_ONCE;
                } else {
                    bad = true;
                }
            }
            Some((key, value)) if key == Term::atom(atoms::TAG) => tag = Some(value),
            _ => bad = true,
        }
    })?;
    (!bad).then_some((add_oflags, tag))
}

#[cold]
#[inline(never)]
fn demonitor_non_internal_ref(reference: Term) -> Result<(Demonitor, bool), ()> {
    if reference.classify() == arinsal_term::TermKind::Ref
        && crate::dist::ctl_is_this_node(reference)
    {
        Ok((Demonitor::False, false))
    } else {
        Err(())
    }
}

use crate::dist::DemonitorRes as Demonitor;

/// bif.c `demonitor(c_p, ref, multip)`: `Ok((res, multi))` for `am_false`, `am_true` and
/// `am_yield`, `Err` for `am_badarg`.
// Port of erts/emulator/beam/bif.c:437 (demonitor), OTP-29.1.1.
fn erts_demonitor(p: &mut crate::CP<'_>, reference: Term) -> Result<(Demonitor, bool), ()> {
    if !reference.is_internal_ref() {
        return demonitor_non_internal_ref(reference);
    }
    if reference.is_magic_ref() {
        return Ok((Demonitor::False, false));
    }
    let me = p.process().pid();
    let mon = match p.monitors_mut().demonitor_delete(reference, me.into()) {
        Ok(mon) => mon,
        Err(code) if code == Term::atom(atoms::BADARG) => return Err(()),
        Err(_) => return Ok((Demonitor::False, false)),
    };
    let flags = mon.view().flags();
    if flags & crate::monitor_link::node_flag::STATE_ALIAS_MASK
        != crate::monitor_link::node_flag::STATE_ALIAS_UNALIAS
        && flags & crate::monitor_link::node_flag::PRIO_ALIAS != 0
    {
        std::hint::cold_path();
        {
            let (heap, _, psd) = p.rootset_mut();
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Alias,
            );
        };
    }
    if flags & crate::monitor_link::node_flag::PRIO_ML != 0 {
        std::hint::cold_path();
        {
            let (heap, _, psd) = p.rootset_mut();
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Monitor,
            );
        };
    }
    match flags & crate::monitor_link::node_flag::TYPE_MASK {
        node_type::MONITOR_TIME_OFFSET => {
            crate::natives::erl_time_sup::erts_demonitor_time_offset(mon);
            return Ok((Demonitor::True, true));
        }
        node_type::MONITOR_PORT => {
            let port = mon.view().other();
            if port.is_port() {
                crate::port::demonitor_port(p, port, mon);
            }
        }
        node_type::MONITOR_DIST_PORT => drop(mon),
        // The origin half itself is the demonitor signal (erts_proc_sig_send_demonitor).
        node_type::MONITOR_PROC => {
            crate::erl_proc_sig_queue::erts_proc_sig_send_demonitor(
                Some(p.process()),
                p.pid().into(),
                false,
                mon,
            );
        }
        node_type::MONITOR_DIST_PROC => {
            return Ok((crate::dist::demonitor_dist_proc(p, mon), false));
        }
        kind => unreachable!("demonitor of an origin of monitor type {kind}"),
    }
    Ok((Demonitor::True, false))
}

/// `alias/1`.
// Port of erts/emulator/beam/bif.c (alias_1), OTP-29.1.1.
pub(crate) extern "C" fn alias_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [opts] = crate::bif_table::bif_args::<1>(reg);
    alias(p, opts)
}

fn alias(p: &mut crate::CP<'_>, opts: Term) -> Term {
    use crate::monitor_link::node_flag;
    let mut flags = node_flag::STATE_ALIAS_UNALIAS;
    let mut bad = false;
    let proper = crate::signals::each_list_item(opts, |option| match option.as_atom() {
        Some(atom) if atom == atoms::EXPLICIT_UNALIAS => {
            flags = (flags & !node_flag::STATE_ALIAS_MASK) | node_flag::STATE_ALIAS_UNALIAS;
        }
        Some(atom) if atom == atoms::REPLY => {
            flags = (flags & !node_flag::STATE_ALIAS_MASK) | node_flag::STATE_ALIAS_ONCE;
        }
        Some(atom) if atom == atoms::PRIORITY => flags |= node_flag::PRIO_ALIAS,
        _ => bad = true,
    });
    if proper.is_none() || bad {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    }
    let Some(me) = p.process().self_pid() else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    let reference = crate::natives::erl_bif_unique::erts_make_pid_ref(p);
    p.monitors_mut()
        .insert(crate::proc_create::ProcessMonitor::create_alias(
            reference,
            flags,
            me.into(),
        ));
    if flags & node_flag::PRIO_ALIAS != 0 {
        p.prio_item_added(crate::receive::PrioItemType::Alias);
    }
    reference
}

/// `unalias/1`.
// Port of erts/emulator/beam/bif.c (unalias_1), OTP-29.1.1.
pub(crate) extern "C" fn unalias_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reference] = crate::bif_table::bif_args::<1>(reg);
    // erts_get_pid_of_ref: the pid of a pid reference, `undefined` for another reference.
    if reference.classify() != arinsal_term::TermKind::Ref {
        return bif_badarg(c_p);
    }
    let mine = reference
        .local_pid_ref_pid()
        .is_some_and(|pid| Some(pid) == p.process().self_pid().map(Term::from));
    Term::atom(if mine && crate::signals::unalias_origin(p, reference) {
        atoms::TRUE
    } else {
        atoms::FALSE
    })
}
