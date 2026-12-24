//! Sending signals to a remote node from the BIFs and processes: messages, links, unlinks,
//! exit signals and monitors, and the result of such a send while a process exits.
//!
//! Port of erts/emulator/beam/dist.c (erts_dsig_send_msg, erts_dsig_send_exit2,
//! erts_dsig_send_link/unlink/monitor), bif.c (do_send, link_opt, unlink_1,
//! send_exit_signal_bif, monitor) and erl_process.c (erts_proc_exit_handle_dist_monitor),
//! OTP-29.1.1.

use super::dsig;
use super::dsig::{
    DsigPrep, DsigSendRes, DspLock, ErtsDSigSendContext, erts_dsend_export_trap_context,
    erts_dsig_prepare, erts_dsig_send,
};
use super::elink;
use super::emon;
use super::net_message::ctl_is_ref;
use crate::natives::bif::erts_bif_prep_error;
use crate::{Pid, node_tables};
use arinsal_term::{Atom, Term, TermKind, global_atoms};

/// The key of a reference with numbers `ids` (in ETF order).
/// The `switch (code)` after `erts_dsig_send_exit_tt` / `erts_dsig_send_m_exit` in the dist
/// exit handlers, whose context `erts_dsig_prepare` made with the exiting process and
/// `ctx.reds = reds * TERM_TO_BINARY_LOOP_FACTOR`: a yield or a continuation forces the exit
/// to yield (`reds_consumed = reds`), a continuation keeps its context in `dist_state`, a too
/// large signal kills the connection; otherwise `reds_consumed = reds - ctx.reds /
/// TERM_TO_BINARY_LOOP_FACTOR`.
// Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_dist_monitor,
// erts_proc_exit_handle_dist_link), OTP-29.1.1.
pub(super) fn proc_exit_dist_send_result(
    p: &mut crate::CP<'_>,
    ctx: &mut ErtsDSigSendContext,
    code: DsigSendRes,
    reds: isize,
    pectxt: &mut crate::proc_create::ErtsProcExitContext,
) -> i32 {
    let consumed = || {
        (reds as i64 - ctx.reds / dsig::TERM_TO_BINARY_LOOP_FACTOR).clamp(0, i64::from(i32::MAX))
            as i32
    };
    match code {
        DsigSendRes::Yield => {
            pectxt.yield_ = true;
            reds as i32
        }
        DsigSendRes::Continue => {
            pectxt.dist_state = erts_dsend_export_trap_context(p, ctx);
            pectxt.yield_ = true;
            reds as i32
        }
        DsigSendRes::TooLarge => {
            ctx.kill_connection();
            consumed()
        }
        DsigSendRes::Ok => consumed(),
    }
}

/// The `is_external_pid` arm of `link_opt` for a pid of another node: `erts_dsig_prepare` with
/// the scheduler's distribution state, then `erts_dsig_send_link`.
// Port of erts/emulator/beam/bif.c (link_opt: is_external_pid) and dist.c
// (erts_dsig_send_link), OTP-29.1.1.
pub(crate) fn link_remote(
    p: &mut crate::CP<'_>,
    dep: &node_tables::DistEntry,
    target: Term,
    priority: bool,
) -> Term {
    elink::link_external(p, dep, target, priority)
}

/// The `is_external_pid` arm of `unlink_1` for a pid of another node.
// Port of erts/emulator/beam/bif.c (unlink_1: is_external_pid) and dist.c
// (erts_dsig_send_unlink), OTP-29.1.1.
pub(crate) fn unlink_remote(
    p: &mut crate::CP<'_>,
    dep: &node_tables::DistEntry,
    target: Term,
) -> Term {
    elink::unlink_external(p, dep, target)
}

/// The `is_external_pid || is_external_ref` arm of `send_exit_signal_bif` for an id of another
/// node: dropped when the node is not alive or not connected, else `erts_dsig_send_exit2`.
// Port of erts/emulator/beam/bif.c (send_exit_signal_bif: is_external_pid) and dist.c
// (erts_dsig_send_exit2), OTP-29.1.1.
pub(crate) fn exit2_remote(
    p: &mut crate::CP<'_>,
    dep: &node_tables::DistEntry,
    target: Term,
    reason: Term,
    prio: bool,
) -> Term {
    let value = Term::atom(arinsal_term::atoms::TRUE);
    let mut ctx = ErtsDSigSendContext::default();
    let (code, _) = erts_dsig_prepare(
        &mut ctx,
        dep,
        Some(&mut *p),
        DspLock::NoLock,
        false,
        false,
        true,
    );
    match code {
        DsigPrep::NotAlive | DsigPrep::NotConnected => value,
        DsigPrep::Pending | DsigPrep::Connected => {
            let local = local_pid_term(
                p.process()
                    .self_pid()
                    .expect("a distribution sender has a pid"),
            );
            match erts_dsig_send_exit2(&mut ctx, p, local, target, reason, prio) {
                DsigSendRes::Yield => crate::natives::bif::erts_bif_prep_yield_return(p, value),
                DsigSendRes::Continue => {
                    crate::natives::bif::bump_all_reds(p);
                    p.set_gc_enabled(false);
                    let state = erts_dsend_export_trap_context(p, &mut ctx);
                    crate::natives::bif::erts_bif_prep_trap_ret(
                        p,
                        crate::natives::bif::dsend_continue_export(),
                        &[state],
                    )
                }
                DsigSendRes::Ok => value,
                DsigSendRes::TooLarge => {
                    p.set_gc_enabled(true);
                    erts_bif_prep_error(p, arinsal_term::exc::EXC_SYSTEM_LIMIT)
                }
            }
        }
        DsigPrep::WouldSuspend => erts_bif_prep_error(p, arinsal_term::exc::EXC_INTERNAL_ERROR),
    }
}

/// `erts_dsig_send_exit2`: `DOP_ALTACT_SIG_SEND` with `ERTS_DOP_ALTACT_SIG_FLG_EXIT` for a
/// priority or alias exit when the peer takes it, else `DOP_PAYLOAD_EXIT2` / `DOP_EXIT2`; an
/// alias exit the peer cannot take is dropped.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_exit2), OTP-29.1.1.
fn erts_dsig_send_exit2(
    ctx: &mut ErtsDSigSendContext,
    p: &mut crate::CP<'_>,
    local: Term,
    remote: Term,
    reason: Term,
    prio: bool,
) -> DsigSendRes {
    const ERTS_DOP_ALTACT_SIG_FLG_PRIO: i64 = 1 << 0;
    const ERTS_DOP_ALTACT_SIG_FLG_ALIAS: i64 = 1 << 2;
    const ERTS_DOP_ALTACT_SIG_FLG_EXIT: i64 = 1 << 4;
    let alias = ctl_is_ref(remote);
    if (prio || alias) && ctx.dflags & node_tables::DFLAG_ALTACT_SIG != 0 {
        let mut fs = ERTS_DOP_ALTACT_SIG_FLG_EXIT;
        if alias {
            fs |= ERTS_DOP_ALTACT_SIG_FLG_ALIAS;
        }
        if prio {
            fs |= ERTS_DOP_ALTACT_SIG_FLG_PRIO;
        }
        let flags = Term::small(fs).expect("altact flags are a small");
        ctx.set_ctl(37, &[flags, local, remote]);
        ctx.set_msg(Some(reason));
    } else if alias {
        // Not supported by the receiver node; drop it.
        return DsigSendRes::Ok;
    } else if ctx.dflags & node_tables::DFLAG_EXIT_PAYLOAD != 0 {
        ctx.set_ctl(26, &[local, remote]);
        ctx.set_msg(Some(reason));
    } else {
        ctx.set_ctl(8, &[local, remote, reason]);
        ctx.set_msg(None);
    }
    // dsig_send_exit.
    erts_dsig_send(ctx, Some(p))
}

/// The `remote_process` arm of `monitor/2,3` (bif.c `monitor`): an external pid or
/// `{Name, Node}` of another node.
// Port of erts/emulator/beam/bif.c (monitor: remote_process) and dist.c:1528
// (erts_dsig_send_monitor), OTP-29.1.1.
pub(crate) fn monitor_remote(
    p: &mut crate::CP<'_>,
    target: Term,
    add_oflags: u32,
    tag: Option<Term>,
    dep: &node_tables::DistEntry,
) -> Term {
    let caller = p.process().pid();
    let named = name_node_tuple(target);
    let priority = add_oflags & crate::monitor_link::node_flag::PRIO_ML != 0;
    let reference = if add_oflags & crate::monitor_link::node_flag::STATE_ALIAS_MASK != 0 {
        crate::natives::erl_bif_unique::erts_make_pid_ref(p)
    } else {
        crate::natives::erl_bif_unique::erts_make_ref(p)
    };
    // DOP_MONITOR_P ToProc is a pid or registered name atom (not {Name,Node}).
    let wire_target = named.map_or(target, |(name, _)| Term::atom(name));
    let name = named.map_or(Term::NIL, |(name, _)| Term::atom(name));
    let remote = named.map_or(target, |(_, node)| Term::atom(node));
    let (origin, target_half) = crate::proc_create::ProcessMonitor::create_with_oflags(
        crate::monitor_link::node_type::MONITOR_DIST_PROC,
        reference,
        add_oflags,
        caller.into(),
        remote,
        name,
        crate::signals::monitor_tag(tag),
    );
    p.monitors_mut().insert(origin);
    // erts_dsig_prepare(&ctx, dep, c_p, ERTS_PROC_LOCK_MAIN, ERTS_DSP_RLOCK, 0, 1, 1).
    let mut ctx = ErtsDSigSendContext::default();
    let (code, entry) = erts_dsig_prepare(
        &mut ctx,
        dep,
        Some(&mut *p),
        DspLock::RLock,
        false,
        true,
        true,
    );
    match code {
        DsigPrep::NotAlive | DsigPrep::NotConnected => {
            target_half.set_dead_dist(dep.sysname.0);
            emon::send_monitor_down_noconnection(target_half);
        }
        DsigPrep::Pending | DsigPrep::Connected => {
            let entry = entry.expect("ERTS_DSP_RLOCK keeps the prepared entry locked");
            let mld = entry.mld.expect("prepared connection owns mld");
            let inserted = mld.monitor_insert(target_half);
            debug_assert!(inserted.is_ok());
        }
        DsigPrep::WouldSuspend => unreachable!("monitor prepares with no_suspend = 0"),
    }
    // bif.c monitor `done:` (add_oflags & ERTS_ML_FLG_PRIO_ML).
    if priority {
        p.prio_item_added(crate::receive::PrioItemType::Monitor);
    }
    if matches!(code, DsigPrep::Connected | DsigPrep::Pending) {
        let code = emon::erts_dsig_send_monitor(
            &mut ctx,
            Some(&mut *p),
            local_pid_term(caller),
            wire_target,
            reference,
        );
        if code == DsigSendRes::Yield {
            return crate::natives::bif::erts_bif_prep_yield_return(p, reference);
        }
    }
    reference
}

/// The distribution entry of an external pid of another node, as `monitor` in bif.c takes it.
// Port of erts/emulator/beam/bif.c (monitor, is_external_pid), OTP-29.1.1.
pub(crate) fn monitor_dist_entry(term: Term) -> Option<node_tables::DistEntryPtr> {
    if term.classify() != TermKind::Pid {
        return None;
    }
    let dep = node_tables::external_dist_entry(term)?;
    (!dep.is_this()).then_some(dep)
}

/// An internal pid as a term; the dist encoder names it by `erts_this_node` (enc_pid).
pub(crate) fn local_pid_term(pid: Pid) -> Term {
    Term::from(pid)
}

/// `copy_struct(term, size_object(term), ..)` onto c_p's heap through a heap factory
/// (`erts_factory_proc_init`, `erts_produce_heap`): a term the exit path keeps across a
/// yielded distribution send, while GC of the exiting process is disabled.
// Port of erts/emulator/beam/erl_process.c:13600-13606 and 14025-14029
// (erts_proc_exit_handle_dist_monitor, erts_proc_exit_handle_dist_link), OTP-29.1.1.
pub(super) fn copy_to_proc_heap(p: &mut crate::CP<'_>, term: Term) -> Term {
    let size = arinsal_term::size_object(term);
    arinsal_term::copy_struct(
        term,
        &mut arinsal_term::ProcessHeapHandle(p.heap_mut()),
        size,
    )
}

/// The connection's `ctx->dflags` and the seq_trace part of `erts_dsig_send_msg`: with a token,
/// the sender's serial is bumped and the send is traced to `full_remote`; the token goes in the
/// control message when the peer can take it (`can_send_seqtrace_token`). A connection not yet
/// set up encodes with the pending entry's flags (`dep->dflags`, erts_dsig_prepare).
// Port of erts/emulator/beam/dist.c (erts_dsig_send_msg, seq_trace_update_serial,
// seq_trace_output SEQ_TRACE_SEND, can_send_seqtrace_token), OTP-29.1.1.
fn dsig_send_msg_token(
    p: &mut crate::CP<'_>,
    dflags: u64,
    full_remote: Term,
    message: Term,
) -> Option<Term> {
    if !crate::seq_trace::has_token(p.process()) {
        return None;
    }
    let token = crate::seq_trace::on_send(p.as_ptr(), full_remote, message);
    crate::seq_trace::dist_token_for(token, dflags & node_tables::DFLAG_BIG_SEQTRACE_LABELS != 0)
}

/// `erts_dsig_send_msg`: send `message` to `remote` on the connection `erts_dsig_prepare`
/// set up in `ctx` with the sending process `p`.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_msg), OTP-29.1.1.
pub(crate) fn erts_dsig_send_msg(
    ctx: &mut ErtsDSigSendContext,
    p: &mut crate::CP<'_>,
    remote: Term,
    full_to: Term,
    message: Term,
    prio: bool,
) -> DsigSendRes {
    let token = dsig_send_msg_token(p, ctx.dflags, full_to, message);
    let sender = p
        .process()
        .self_pid()
        .expect("a distribution sender has a pid");
    let dflags = ctx.dflags;
    dsig_send_msg_ctl(ctx, dflags, local_pid_term(sender), remote, token, prio);
    ctx.set_msg(Some(message));
    erts_dsig_send(ctx, Some(p))
}

/// The control message of `erts_dsig_send_msg` in `ctx` for `remote` (an external pid or alias, or the
/// registered name of a `{Name, Node}` send): `DOP_ALTACT_SIG_SEND` for a priority or alias
/// message when the peer takes it, else `DOP_REG_SEND[_TT]`, `DOP_ALIAS_SEND[_TT]`,
/// `DOP_SEND_SENDER[_TT]` or `DOP_SEND[_TT]` with the empty cookie. `token` is set when it
/// goes in the control message (`can_send_seqtrace_token`).
// Port of erts/emulator/beam/dist.c (erts_dsig_send_msg), OTP-29.1.1.
fn dsig_send_msg_ctl(
    ctx: &mut ErtsDSigSendContext,
    dflags: u64,
    sender: Term,
    remote: Term,
    token: Option<Term>,
    prio: bool,
) {
    const ERTS_DOP_ALTACT_SIG_FLG_PRIO: i64 = 1 << 0;
    const ERTS_DOP_ALTACT_SIG_FLG_TOKEN: i64 = 1 << 1;
    const ERTS_DOP_ALTACT_SIG_FLG_ALIAS: i64 = 1 << 2;
    const ERTS_DOP_ALTACT_SIG_FLG_NAME: i64 = 1 << 3;
    let alias = ctl_is_ref(remote);
    let name = remote.as_atom().is_some();
    let send_sender = dflags & node_tables::DFLAG_SEND_SENDER != 0;
    // TUPLEn(&ctx->ctl_heap[0], op, fields..., token).
    let mut fields = [Term::NIL; 5];
    let (op, n) = if (prio || alias) && dflags & node_tables::DFLAG_ALTACT_SIG != 0 {
        let mut fs = 0;
        if alias {
            fs |= ERTS_DOP_ALTACT_SIG_FLG_ALIAS;
        } else if name {
            fs |= ERTS_DOP_ALTACT_SIG_FLG_NAME;
        }
        if prio {
            fs |= ERTS_DOP_ALTACT_SIG_FLG_PRIO;
        }
        if token.is_some() {
            fs |= ERTS_DOP_ALTACT_SIG_FLG_TOKEN;
        }
        fields[..3].copy_from_slice(&[
            Term::small(fs).expect("altact flags are a small"),
            sender,
            remote,
        ]);
        (37, 3)
    } else if name {
        fields[..3].copy_from_slice(&[sender, atom_term(""), remote]);
        (if token.is_some() { 16 } else { 6 }, 3)
    } else if alias {
        fields[..2].copy_from_slice(&[sender, remote]);
        (if token.is_some() { 34 } else { 33 }, 2)
    } else if send_sender {
        fields[..2].copy_from_slice(&[sender, remote]);
        (if token.is_some() { 23 } else { 22 }, 2)
    } else {
        fields[..2].copy_from_slice(&[atom_term(""), remote]);
        (if token.is_some() { 12 } else { 2 }, 2)
    };
    let n = match token {
        Some(token) => {
            fields[n] = token;
            n + 1
        }
        None => n,
    };
    ctx.set_ctl(op, &fields[..n]);
}

/// An atom term (`am_*`) for a control message.
pub(super) fn atom_term(name: &str) -> Term {
    Term::atom(
        global_atoms()
            .intern(name)
            .expect("a control message atom fits the atom table"),
    )
}

/// The two atoms of a named process destination.
// Port of erts/emulator/beam/bif.c (do_send, arity-two atom tuple), OTP-29.1.1.
pub(crate) fn name_node_tuple(target: Term) -> Option<(Atom, Atom)> {
    let (name, node) = arinsal_term::raw::Tuple2::try_from(target).ok()?.pair();
    Some((name.as_atom()?, node.as_atom()?))
}
