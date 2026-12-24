//! `link/1,2` and `unlink/1`.
//!
//! Port of erts/emulator/beam/bif.c (link_1, link_2, erts_link_opts, link_opt, unlink_1,
//! unlink), OTP-29.1.1.

use super::bif_h::badarg_ext;
use super::bif_h::bif_badarg;
use super::bif_h::erts_bif_prep_error;
use super::send::send_await_result;
use crate::Pid;
use crate::Process;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::atoms;

/// `link/1`.
// Port of erts/emulator/beam/bif.c (link_1), OTP-29.1.1.
pub(crate) extern "C" fn link_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [other] = crate::bif_table::bif_args::<1>(reg);
    link_opt(p, other, Term::NIL)
}

/// `link/2`.
// Port of erts/emulator/beam/bif.c (link_2), OTP-29.1.1.
pub(crate) extern "C" fn link_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [other, opts] = crate::bif_table::bif_args::<2>(reg);
    link_opt(p, other, opts)
}

/// `erts_link_opts`: whether `priority` is in the proper option list, `None` for a bad list.
// Port of erts/emulator/beam/bif.c (erts_link_opts), OTP-29.1.1.
pub(crate) fn erts_link_opts(opts: Term) -> Option<bool> {
    let mut priority = false;
    let mut bad = false;
    crate::signals::each_list_item(opts, |opt| {
        if opt == Term::atom(atoms::PRIORITY) {
            priority = true;
        } else {
            bad = true;
        }
    })?;
    (!bad).then_some(priority)
}

/// The id kinds `link_opt`, `unlink_1` and `send_exit_signal_bif` tell apart after the internal
/// pid and port arms.
pub(super) enum External {
    /// `is_external_pid` (or ref) of another node: the distribution.
    Remote(crate::node_tables::DistEntryPtr),
    /// An id of an old incarnation of this node (`dep == erts_this_dist_entry`).
    ThisNode,
    /// Not an id of this kind.
    No,
}

/// `is_external_pid(id)` (`ref` too when `refs`), or `is_external_port(id)` when `port`, with
/// its dist entry.
pub(super) fn external(id: Term, refs: bool, port: bool) -> External {
    use arinsal_term::TermKind;
    match id.classify() {
        TermKind::Pid => {}
        TermKind::Ref if refs => {}
        TermKind::Port if port => {}
        _ => return External::No,
    }
    let Some(dep) = crate::node_tables::external_dist_entry(id) else {
        return External::No;
    };
    if dep.is_this() {
        External::ThisNode
    } else {
        External::Remote(dep)
    }
}

/// `link_opt(c_p, other, opts)`.
// Port of erts/emulator/beam/bif.c (link_opt), OTP-29.1.1.
fn link_opt(p: &mut crate::CP<'_>, other: Term, opts: Term) -> Term {
    let Some(me) = p.process().self_pid() else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    if crate::trace::is_c_p_traced_fl(p.process(), crate::trace::PROCS) {
        trace_procs(p.process(), arinsal_term::atoms::LINK, other);
    }
    let Some(priority) = erts_link_opts(opts) else {
        return badarg_ext(p, Term::atom(atoms::BADOPT));
    };
    let ok = Term::atom(atoms::TRUE);
    if let Some(pid) = Pid::from_term(other) {
        if pid == me {
            return ok;
        }
        if crate::erts_proc_lookup(pid, |_| ()).is_none() && !p.process().trap_exit() {
            return link_no_proc(p);
        }
        let (send, before) = link_node_create(
            p.links_mut(),
            pid.into(),
            || crate::proc_create::process_link(pid, priority),
            priority,
        );
        if send {
            let c_p = p.proc_ptr();
            let rlnk = crate::proc_create::process_link(me, false);
            let node = crate::proc_create::ProcessMonitorData::link_signal(rlnk);
            if let Err(node) =
                crate::erts_proc_sig_send_link(Some(c_p.process()), me.into(), pid, node)
            {
                // erts_proc_sig_send_link_exit(NULL, other, rlnk, am_noproc, NIL).
                let link = crate::monitor_link::Link::from_signal_header(node.into_raw().cast());
                crate::process::erts_proc_sig_send_link_exit(
                    None,
                    pid.into(),
                    link,
                    Term::atom(atoms::NOPROC),
                    Term::NIL,
                );
            }
        }
        link_prio_item_change(p, before, priority);
        return ok;
    }
    if other.is_port() {
        // `!prt && !(c_p->flags & F_TRAP_EXIT)`: res_no_proc.
        let live = crate::port::is_live(other);
        if !live && !p.process().trap_exit() {
            return link_no_proc(p);
        }
        // erts_link_internal_tree_lookup_create + link_modify_flags: the link (with its
        // priority flag) is in the caller's tree whatever the port answers. A link that exists
        // and is not unlinking sends nothing; an unlink in progress is cancelled
        // (`ilnk->unlinking = 0`), so its late acknowledgement leaves the link.
        let (send, before) = link_node_create(
            p.links_mut(),
            other,
            || crate::proc_create::port_link(other),
            priority,
        );
        link_prio_item_change(p, before, priority);
        if !send {
            return ok;
        }
        let linked = live && crate::port::link(p, other, me);
        if !linked {
            // ERTS_PORT_OP_BADARG: erts_proc_sig_send_link_exit(NULL, other, rlnk, am_noproc,
            // NIL). `sender` is NULL (no MAYBE_SELF_SIGS); `from` is the port, which hashes
            // the outer-queue buffer slot. Handling the GEN_EXIT removes the link and, when
            // trapping exits, converts it with insert_prepared_prio_msg if the link is
            // ERTS_ML_FLG_PRIO_ML.
            crate::process::erts_proc_sig_send_link_exit_to(
                None,
                other,
                me.into(),
                Term::atom(atoms::NOPROC),
                Term::NIL,
            );
        }
        return ok;
    }
    // `is_external_port(other) && external_port_dist_entry(other) == erts_this_dist_entry`.
    if other.classify() == arinsal_term::TermKind::Port
        && let Some(dep) = crate::node_tables::external_dist_entry(other)
        && dep.is_this()
    {
        return link_old_local_port(p, dep.sysname, me, other, priority);
    }
    let Some(dep) = (other.classify() == arinsal_term::TermKind::Pid)
        .then(|| crate::node_tables::external_dist_entry(other))
        .flatten()
    else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    if dep.is_this() {
        return link_old_local_pid(p, dep.sysname, me, other, priority);
    }
    crate::dist::link_remote(p, &dep, other, priority)
}

// Port of erts/emulator/beam/bif.c (link_opt: is_external_port(other) &&
// external_port_dist_entry(other) == erts_this_dist_entry), OTP-29.1.1.
#[cold]
#[inline(never)]
fn link_old_local_port(
    p: &mut crate::CP<'_>,
    nodename: arinsal_term::Atom,
    me: Pid,
    other: Term,
    priority: bool,
) -> Term {
    if !p.process().trap_exit() {
        return link_no_proc(p);
    }
    let (mut link, dist_half) = p.links_mut().lookup_create_external(
        crate::monitor_link::node_type::LINK_DIST_PORT,
        me.into(),
        other,
    );
    let created = dist_half.is_some();
    let before = !created && link.view().is_priority();
    link.set_priority(priority);
    if let Some(dist_half) = dist_half {
        // `elnk->dist` stays NULL: the link is released whole (erts_link_release_both) by
        // the noproc exit signal, unlink/1 or process exit.
        std::mem::forget(dist_half);
    }
    // An existing link that is not unlinking sends nothing (`goto done`).
    let send = created || link.view().unlinking() != 0;
    if !created && send {
        link.set_unlinking(0);
    }
    if send {
        // erts_proc_sig_send_dist_link_exit(erts_this_dist_entry, other, c_p->common.id,
        // NULL, NULL, am_noproc, NIL).
        crate::process::erts_proc_sig_send_dist_link_exit(
            nodename,
            other,
            me.into(),
            None,
            Term::atom(atoms::NOPROC),
            Term::NIL,
        );
    }
    link_prio_item_change(p, before, priority);
    Term::atom(atoms::TRUE)
}

// Port of erts/emulator/beam/bif.c (link_opt: dep == erts_this_dist_entry), OTP-29.1.1.
#[cold]
#[inline(never)]
fn link_old_local_pid(
    p: &mut crate::CP<'_>,
    nodename: arinsal_term::Atom,
    me: Pid,
    other: Term,
    priority: bool,
) -> Term {
    if !p.process().trap_exit() {
        return link_no_proc(p);
    }
    let (mut link, dist_half) = p.links_mut().lookup_create_external(
        crate::monitor_link::node_type::LINK_DIST_PROC,
        me.into(),
        other,
    );
    let before = link.view().is_priority();
    link.set_priority(priority);
    link.set_unlinking(0);
    if let Some(dist_half) = dist_half {
        // `elnk->dist` stays NULL. `handle_exit_signal` (or process exit) releases both
        // halves when `erts_link_dist_delete` finds no distribution connection.
        std::mem::forget(dist_half);
    }
    // erts_proc_sig_send_dist_link_exit(erts_this_dist_entry, other, me, ..., am_noproc).
    crate::process::erts_proc_sig_send_dist_link_exit(
        nodename,
        other,
        me.into(),
        None,
        Term::atom(atoms::NOPROC),
        Term::NIL,
    );
    link_prio_item_change(p, before, priority);
    Term::atom(atoms::TRUE)
}

/// `res_no_proc`: `ERTS_BIF_PREP_ERROR(ret_val, c_p, EXC_NOPROC)`.
// Port of erts/emulator/beam/bif.c (link_opt: res_no_proc), OTP-29.1.1.
fn link_no_proc(p: &mut crate::CP<'_>) -> Term {
    erts_bif_prep_error(p, arinsal_term::exc::EXC_NOPROC)
}

/// `erts_link_internal_tree_lookup_create` with `link_modify_flags` and the `unlinking` reset
/// of `link_opt`: whether to send the link and whether it already had priority.
// Port of erts/emulator/beam/bif.c (link_opt: is_internal_pid, is_internal_port, done;
// link_modify_flags), OTP-29.1.1.
fn link_node_create(
    links: &mut crate::proc_create::LinkTree,
    key: Term,
    create: impl FnOnce() -> crate::monitor_link::Link,
    priority: bool,
) -> (bool, bool) {
    let (mut node, created) = links.lookup_create(key, create);
    let before = !created && node.view().is_priority();
    let send = created || node.view().unlinking() != 0;
    if !created && send {
        node.set_unlinking(0);
    }
    node.set_priority(priority);
    (send, before)
}

// Port of erts/emulator/beam/bif.c (link_opt: done), OTP-29.1.1.
#[inline]
fn link_prio_item_change(p: &mut crate::CP<'_>, before: bool, priority: bool) {
    match (before, priority) {
        (false, true) => p.prio_item_added(crate::receive::PrioItemType::Link),
        (true, false) => {
            let (heap, _, psd) = p.rootset_mut();
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Link,
            );
        }
        _ => {}
    }
}

/// `trace_proc(c_p, ..., am_link | am_unlink, other)` when the caller traces `procs`.
// Port of erts/emulator/beam/bif.c (link_opt, unlink_1: ERTS_IS_P_TRACED_FL(F_TRACE_PROCS)),
// OTP-29.1.1.
#[cold]
#[inline(never)]
fn trace_procs(process: &Process, event: arinsal_term::Atom, other: Term) {
    crate::trace::trace_proc(process, event, &[other]);
}

/// `unlink/1`.
// Port of erts/emulator/beam/bif.c (unlink_1), OTP-29.1.1.
pub(crate) extern "C" fn unlink_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [other] = crate::bif_table::bif_args::<1>(reg);
    let Some(me) = p.process().self_pid() else {
        return bif_badarg(c_p);
    };
    // `unlink_1` traces before testing the identifier type.
    if crate::trace::is_c_p_traced_fl(p.process(), crate::trace::PROCS) {
        trace_procs(p.process(), arinsal_term::atoms::UNLINK, other);
    }
    if let Some(pid) = Pid::from_term(other) {
        return unlink_local_pid(p, pid);
    }
    unlink(p, other, me)
}

/// The arms of `unlink_1`.
// Port of erts/emulator/beam/bif.c (unlink_1), OTP-29.1.1.
fn unlink_local_pid(p: &mut crate::CP<'_>, pid: Pid) -> Term {
    // Beyond erts (docs/runtime/direct-signals.md).
    if crate::erl_proc_sig_queue::try_unlink(p, pid) {
        return Term::atom(atoms::TRUE);
    }
    let probe = p.proc_ptr();
    let sender = probe.process();
    // `erts_link_tree_lookup`; keep its node until the send determines whether to
    // mark it unlinking or pass it to `erts_link_tree_delete`.
    let (links, heap, psd) = p.links_rootset_mut();
    links.delete_if(pid.into(), |mut node| {
        if node.view().unlinking() != 0 {
            return false;
        }
        let id = crate::process::erts_proc_sig_send_unlink(
            Some((sender, &mut heap.abi.uniq)),
            sender.pid().into(),
            pid,
        );
        // `unlink_clear_prio` precedes either update to the link tree.
        if node.view().is_priority() {
            node.set_priority(false);
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Link,
            );
        }
        if id != 0 {
            node.set_unlinking(id);
        }
        id == 0
    });
    Term::atom(atoms::TRUE)
}

fn unlink(p: &mut crate::CP<'_>, other: Term, me: Pid) -> Term {
    let true_term = Term::atom(atoms::TRUE);
    if other.is_port() {
        if let Some(reference) = crate::port::unlink(p, other, me) {
            return send_await_result(p, reference, true_term, true_term);
        }
        return true_term;
    }
    match external(other, false, false) {
        External::Remote(node) => crate::dist::unlink_remote(p, &node, other),
        External::ThisNode => true_term,
        External::No => match external(other, false, true) {
            External::ThisNode => unlink_old_local_port(p, other),
            // Links to remote ports are not supported.
            _ => erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG),
        },
    }
}

/// `unlink/1` of an external port of this node: the link (whose noproc exit signal is
/// pending) is removed and released whole.
// Port of erts/emulator/beam/bif.c (unlink_1: is_external_port(BIF_ARG_1) &&
// external_port_dist_entry(BIF_ARG_1) == erts_this_dist_entry), OTP-29.1.1.
// erts releases both halves (erts_link_release_both) but leaves the freed link in
// ERTS_P_LINKS; a later link/1, unlink/1 or process_info(links) of the same port reads the
// freed node and erl 29.1.1 crashes (SIGSEGV). The link is taken out of the tree
// (erts_link_tree_delete) before the release, as every other release of a tree link in erts.
#[cold]
#[inline(never)]
fn unlink_old_local_port(p: &mut crate::CP<'_>, other: Term) -> Term {
    let (links, heap, psd) = p.links_rootset_mut();
    if let Some(link) = links.remove_external(other) {
        // unlink_clear_prio.
        if link.view().is_priority() {
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Link,
            );
        }
        // erts_link_to_other + erts_link_release_both: no dist record, both halves go.
        let deleted = link.dist_delete_other();
        link.release_external(deleted);
    }
    Term::atom(atoms::TRUE)
}
