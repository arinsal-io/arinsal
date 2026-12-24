//! `!`, `send/2,3` and the continuation of a distributed send.
//!
//! Port of erts/emulator/beam/bif.c (ebif_bang_2, send_2, send_3, erl_send, do_send, remote_send,
//! dsend_continue_trap_1), OTP-29.1.1.

use super::bif_h::bif_badarg;
use super::bif_h::bif_badarg_with_cause;
use super::bif_h::bif_error;
use super::bif_h::bif_system_limit;
use super::bif_h::bif_trap_export;
use super::bif_h::bif_yield;
use super::bif_h::bump_all_reds;
use super::bif_h::erts_bif_prep_trap_ret;
use super::bif_h::erts_bif_prep_yield_return;
use super::trap;
use crate::ERTS_PROC_LOCK_MAIN;
use crate::Pid;
use crate::Process;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::TermKind;
use arinsal_term::atoms;

/// `erlang:'!'/2` (`ebif_bang_2`): `erl_send`.
// Port of erts/emulator/beam/bif.c (ebif_bang_2), OTP-29.1.1.
pub(crate) extern "C" fn ebif_bang_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    erl_send(c_p, reg)
}

/// `send/2`: `erl_send`. The `send` instruction calls it through the `send/2` export
/// (`emit_send`).
// Port of erts/emulator/beam/bif.c (send_2) and jit/arm/instr_bif.cpp (emit_send), OTP-29.1.1.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn send_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    erl_send(c_p, reg)
}

const _: arinsal_beamasm::common::beam_jit_common_hpp::Send2Fn = send_2;

/// `erl_send(c_p, reg, BIF_ARG_1, BIF_ARG_2)`: `do_send`, then `ERTS_VBUMP_REDS(p, 4)` and the
/// message as the value, or `ERTS_BIF_PREP_YIELD_RETURN` when that used up the slice.
// Port of erts/emulator/beam/bif.c (erl_send), OTP-29.1.1.
#[inline(always)]
fn erl_send(c_p: *mut ProcessHeader, reg: *mut Term) -> Term {
    let [to, msg] = crate::bif_table::bif_args::<2>(reg);
    let mut refp = Term::NIL;
    let mut ctxp = Term::NIL;
    let result = do_send(
        c_p,
        to,
        msg,
        msg,
        SendOptions::default(),
        &mut refp,
        &mut ctxp,
    );
    let p = &mut crate::CP::bif_p(c_p);
    if result >= 0 {
        return send_return(p, msg);
    }
    match result {
        SEND_NOCONNECT => msg,
        // The sender is suspended on the busy port; the send is redone through the send/2
        // export once it is resumed.
        SEND_YIELD => bif_yield(p, crate::bif_table::BIF_ERLANG_SEND_2, &[to, msg]),
        SEND_YIELD_RETURN => erts_bif_prep_yield_return(p, msg),
        SEND_AWAIT_RESULT => send_await_result(p, refp, msg, msg),
        SEND_BADARG => bif_badarg(c_p),
        SEND_SYSTEM_LIMIT => bif_system_limit(c_p),
        SEND_USER_ERROR => bif_error(c_p, arinsal_term::exc::EXC_ERROR),
        SEND_INTERNAL_ERROR => bif_error(c_p, arinsal_term::exc::EXC_INTERNAL_ERROR),
        SEND_YIELD_CONTINUE => send_yield_continue(p, ctxp),
        _ => unreachable!("invalid send result code {result}"),
    }
}

/// `SEND_YIELD_CONTINUE`: `BUMP_ALL_REDS`, then `BIF_TRAP1` to `dsend_continue_trap_export`
/// with the send context.
// Port of erts/emulator/beam/bif.c (erl_send, send_3: SEND_YIELD_CONTINUE), OTP-29.1.1.
#[cold]
#[inline(never)]
fn send_yield_continue(p: &mut crate::CP<'_>, ctx: Term) -> Term {
    // Port of erts/emulator/beam/bif.c:2789,2898 (BUMP_ALL_REDS), OTP-29.1.1.
    bump_all_reds(p);
    erts_bif_prep_trap_ret(p, crate::natives::bif::dsend_continue_export(), &[ctx])
}

/// `erts_internal:dsend_continue_trap/1`, the hidden trap export a fragmented distributed send
/// traps to: resume `erts_dsig_send` on the context in the magic binary, and trap again while
/// fragments remain. Collection stays disabled while the send is parked.
// Port of erts/emulator/beam/bif.c:2806-2843 (dsend_continue_trap_1), OTP-29.1.1.
pub(super) extern "C" fn dsend_continue_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [context] = bif_args::<1>(reg);
    let outcome = context
        .with_magic_payload_mut::<crate::bif_traps::TrapContext<crate::dist::ErtsDSigSendContext>, _>(
            |ctx| {
                let ctx = &mut ctx.0;
                let result = crate::dist::dsend_continue(p, ctx);
                (result, ctx.return_term, ctx.no_suspend)
            },
        );
    let Some((result, return_term, no_suspend)) = outcome else {
        p.set_gc_enabled(true);
        return bif_badarg(c_p);
    };
    match result {
        crate::dist::DsigSendRes::Ok => {
            p.set_gc_enabled(true);
            return_term
        }
        crate::dist::DsigSendRes::Yield if no_suspend => {
            p.set_gc_enabled(true);
            Term::atom(atoms::NOSUSPEND)
        }
        crate::dist::DsigSendRes::Yield => {
            // ERTS_BIF_YIELD_RETURN(BIF_P, ctx->return_term).
            p.set_gc_enabled(true);
            erts_bif_prep_yield_return(p, return_term)
        }
        crate::dist::DsigSendRes::TooLarge => {
            // ERTS_DSIG_SEND_TOO_LRG: erts_set_gc_state(BIF_P, 1); BIF_ERROR(SYSTEM_LIMIT).
            p.set_gc_enabled(true);
            bif_system_limit(c_p)
        }
        crate::dist::DsigSendRes::Continue => {
            // Port of erts/emulator/beam/bif.c:2830 (BUMP_ALL_REDS), OTP-29.1.1.
            bump_all_reds(p);
            bif_trap_export(p, crate::natives::bif::dsend_continue_export(), &[context])
        }
    }
}

/// `result >= 0`: `ERTS_VBUMP_REDS(p, 4)`, then the value, or `ERTS_BIF_PREP_YIELD_RETURN`
/// (`bif_return_trap/2`) when the send used up the slice (`ERTS_IS_PROC_OUT_OF_REDS`).
// Port of erts/emulator/beam/bif.c (erl_send, send_3: yield_return) and bif.h
// (ERTS_VBUMP_REDS, ERTS_IS_PROC_OUT_OF_REDS), OTP-29.1.1.
#[inline(always)]
fn send_return(p: &mut crate::CP<'_>, value: Term) -> Term {
    crate::native_helpers::vbump_reds(p, 4);
    if p.heap().abi.fcalls > 0 {
        return value;
    }
    std::hint::cold_path();
    erts_bif_prep_yield_return(p, value)
}

/// Trap to the preloaded `erts_internal:await_port_send_result/3` export with the reference
/// and the BIF-specific busy and success values.
// Port of erts/emulator/beam/bif.c (`erl_send`, `send_3`: SEND_AWAIT_RESULT) and
// erts/preloaded/src/erts_internal.erl (`await_port_send_result/3`), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(super) fn send_await_result(
    p: &mut crate::CP<'_>,
    reference: Term,
    busy: Term,
    ok: Term,
) -> Term {
    erts_bif_prep_trap_ret(
        p,
        trap::await_port_send_result_trap(),
        &[reference, busy, ok],
    )
}

const SEND_NOCONNECT: isize = -1;

const SEND_YIELD: isize = -2;

const SEND_YIELD_RETURN: isize = -3;

const SEND_BADARG: isize = -4;

const SEND_USER_ERROR: isize = -5;

const SEND_INTERNAL_ERROR: isize = -6;

const SEND_AWAIT_RESULT: isize = -7;

const SEND_YIELD_CONTINUE: isize = -8;

const SEND_SYSTEM_LIMIT: isize = -9;

// Port of erts/emulator/beam/bif.c (`do_send`), OTP-29.1.1.
#[inline(always)]
fn do_send(
    header: *mut ProcessHeader,
    to: Term,
    msg: Term,
    return_term: Term,
    opts: SendOptions,
    refp: &mut Term,
    ctxp: &mut Term,
) -> isize {
    use crate::{node_tables, register::RegId, trace};

    let p = &mut crate::CP::bif_p(header);
    let sender = p.process().pid();
    if let Some(pid) = Pid::from_term(to) {
        if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
            std::hint::cold_path();
            trace::trace_send(p.as_ptr(), to, msg);
        }
        if trace::saves_calls(p.process().psd()) {
            trace::save_call(p, trace::SavedCall::Send);
        }
        if opts.priority {
            p.erts_proc_sig_send_altact_msg(to, msg, true);
        } else {
            crate::erts_proc_lookup_raw(pid, |receiver| {
                let receiver_locks = if std::ptr::eq(p.process(), &**receiver.proc_ref()) {
                    ERTS_PROC_LOCK_MAIN
                } else {
                    0
                };
                p.erts_send_message(receiver, receiver_locks, msg);
            });
        }
        return 0;
    }

    let kind = to.classify();
    if kind == TermKind::Ref && (to.local_ref_numbers().is_some() || to.is_magic_ref()) {
        if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
            trace::trace_send(p.as_ptr(), to, msg);
        }
        if trace::saves_calls(p.process().psd()) {
            trace::save_call(p, trace::SavedCall::Send);
        }
        p.erts_proc_sig_send_altact_msg(to, msg, opts.priority);
        return 0;
    }
    if matches!(kind, TermKind::Pid | TermKind::Ref) {
        let dep = node_tables::external_dist_entry(to).expect("external pid or ref has a node");
        if dep.is_this() {
            discard_old_incarnation(p.process(), sender, to, msg);
            return 0;
        }
        return remote_send(p, &dep, to, to, msg, return_term, opts, ctxp);
    }

    // Both registered-name forms use erts_whereis_name_to_id. A local tuple records its
    // send before whereis and succeeds when the name is absent.
    let (port_id, registered) = 'port_common: {
        let (name, local_tuple) = if let Some(name) = to.as_atom() {
            (name, false)
        } else if kind == TermKind::Port {
            if to.is_port() {
                break 'port_common (to, None);
            }
            if node_tables::external_dist_entry(to).is_some_and(|dep| dep.is_this()) {
                discard_old_incarnation(p.process(), sender, to, msg);
                return 0;
            }
            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                trace::trace_send(p.as_ptr(), to, msg);
            }
            if trace::saves_calls(p.process().psd()) {
                trace::save_call(p, trace::SavedCall::Send);
            }
            return SEND_BADARG;
        } else if kind == TermKind::Tuple {
            let Some((name, node)) = crate::dist::name_node_tuple(to) else {
                return SEND_BADARG;
            };
            let dep = node_tables::find_dist_entry(node);
            if !dep.is_some_and(node_tables::DistEntryPtr::is_this) {
                let inserted;
                let dep = if let Some(dep) = dep.as_deref() {
                    dep
                } else {
                    inserted = node_tables::find_or_insert_dist_entry(node);
                    &inserted
                };
                return remote_send(p, dep, Term::atom(name), to, msg, return_term, opts, ctxp);
            }
            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                trace::trace_send(p.as_ptr(), to, msg);
            }
            if trace::saves_calls(p.process().psd()) {
                trace::save_call(p, trace::SavedCall::Send);
            }
            (name, true)
        } else {
            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                trace::trace_send(p.as_ptr(), to, msg);
            }
            if trace::saves_calls(p.process().psd()) {
                trace::save_call(p, trace::SavedCall::Send);
            }
            return SEND_BADARG;
        };

        match crate::register::erts_whereis_name_to_id(Some(p.process()), name) {
            Some(RegId::Proc(pid)) => {
                let found = crate::erts_proc_lookup_raw(pid, |receiver| {
                    if !local_tuple {
                        if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                            trace::trace_send(p.as_ptr(), to, msg);
                        }
                        if trace::saves_calls(p.process().psd()) {
                            trace::save_call(p, trace::SavedCall::Send);
                        }
                    }
                    if opts.priority {
                        p.erts_proc_sig_send_altact_msg(
                            pid.to_term().expect("registered internal pid"),
                            msg,
                            true,
                        );
                    } else {
                        let receiver_locks = if std::ptr::eq(p.process(), &**receiver.proc_ref()) {
                            ERTS_PROC_LOCK_MAIN
                        } else {
                            0
                        };
                        p.erts_send_message(receiver, receiver_locks, msg);
                    }
                });
                if found.is_some() {
                    return 0;
                }
            }
            Some(RegId::Port(id)) => {
                break 'port_common (id, Some(local_tuple));
            }
            None => {}
        }
        if local_tuple {
            return 0;
        }
        if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
            trace::trace_send(p.as_ptr(), to, msg);
        }
        if trace::saves_calls(p.process().psd()) {
            trace::save_call(p, trace::SavedCall::Send);
        }
        return SEND_BADARG;
    };

    let _delay = crate::erts_thr_progress_unmanaged_delay();
    let sent = crate::port::port_tab_erts_port_lookup(port_id, crate::port::send_invalid_state())
        .map(|port| {
            let mut result = 0;
            // bif.c (do_send, port_common) initializes the reply reference only for a port.
            let mut reply_ref = Term::NIL;
            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                trace::trace_send(p.as_ptr(), port_id, msg);
            }
            if crate::seq_trace::has_token(p.process()) {
                crate::seq_trace::on_send(p.as_ptr(), port_id, msg);
            }
            use crate::port::PortOp;
            let command = crate::port::erts_port_command(p, port, msg, opts.nosuspend);
            match command {
                PortOp::Busy => {
                    if !opts.nosuspend {
                        crate::port::erts_suspend_on_port(p, port);
                    }
                    return Err(SEND_YIELD);
                }
                PortOp::BusyScheduled(_) if !opts.nosuspend => {
                    crate::port::erts_suspend_on_port(p, port);
                    result = SEND_YIELD_RETURN;
                }
                PortOp::BusyScheduled(reference) | PortOp::Scheduled(reference) => {
                    if let Some(reference) = reference {
                        reply_ref = Term::local_ref(
                            &mut arinsal_term::ProcessHeapHandle(p.heap_mut()),
                            reference,
                        );
                        result = SEND_AWAIT_RESULT;
                    }
                }
                PortOp::Done | PortOp::Dropped | PortOp::Badarg => {}
            }
            Ok((result, reply_ref))
        });
    let result = match (sent, registered) {
        (Some(Ok((result, reply_ref))), _) => {
            *refp = reply_ref;
            result
        }
        (Some(Err(result)), _) => return result,
        (None, Some(true)) => return 0,
        (None, Some(false)) => {
            if trace::is_c_p_traced_fl(p.process(), trace::SEND) {
                trace::trace_send(p.as_ptr(), to, msg);
            }
            if trace::saves_calls(p.process().psd()) {
                trace::save_call(p, trace::SavedCall::Send);
            }
            return SEND_BADARG;
        }
        (None, None) => 0,
    };
    if trace::saves_calls(p.process().psd()) {
        trace::save_call(p, trace::SavedCall::Send);
    }
    if p.process()
        .proc_state()
        .read_nob()
        .intersects(crate::psflg::EXITING)
    {
        p.heap_mut().abi.catches = 0;
        return SEND_USER_ERROR;
    }
    result
}

/// `remote_send`: the distribution entry is the scheduler's (`erts_dsig_prepare` with
/// `esdp`). `SEND_NOCONNECT` and a `nosuspend` busy entry come back as errors `send_3` maps.
// Port of erts/emulator/beam/bif.c (remote_send), OTP-29.1.1.
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn remote_send(
    p: &mut crate::CP<'_>,
    dep: &crate::node_tables::DistEntry,
    remote: Term,
    full_to: Term,
    msg: Term,
    return_term: Term,
    opts: SendOptions,
    ctxp: &mut Term,
) -> isize {
    use crate::dist::{DsigPrep, DsigSendRes, DspLock, ErtsDSigSendContext};
    let mut ctx = ErtsDSigSendContext::default();
    let (code, _) = crate::dist::erts_dsig_prepare(
        &mut ctx,
        dep,
        Some(&mut *p),
        DspLock::NoLock,
        opts.nosuspend,
        false,
        !opts.noconnect,
    );
    ctx.return_term = return_term;
    let res = match code {
        DsigPrep::NotAlive | DsigPrep::NotConnected => SEND_NOCONNECT,
        DsigPrep::WouldSuspend => SEND_YIELD,
        // The receiver does not support alias, so the alias is obviously not present at the
        // receiver: drop it.
        DsigPrep::Connected
            if ctx.dflags & crate::node_tables::DFLAG_ALIAS == 0
                && remote.classify() == TermKind::Ref =>
        {
            0
        }
        DsigPrep::Connected | DsigPrep::Pending => {
            // The reductions have been bumped on the process by erts_dsig_send_msg.
            match crate::dist::erts_dsig_send_msg(&mut ctx, p, remote, full_to, msg, opts.priority)
            {
                DsigSendRes::Yield => SEND_YIELD_RETURN,
                DsigSendRes::Continue => {
                    p.set_gc_enabled(false);
                    if remote.is_atom() {
                        ctx.ref_dist_entry();
                    }
                    *ctxp = crate::dist::erts_dsend_export_trap_context(p, &mut ctx);
                    SEND_YIELD_CONTINUE
                }
                DsigSendRes::TooLarge => SEND_SYSTEM_LIMIT,
                DsigSendRes::Ok => 0,
            }
        }
    };
    if res >= 0 {
        if crate::trace::is_c_p_traced_fl(p.process(), crate::trace::SEND) {
            crate::trace::trace_send(p.as_ptr(), full_to, msg);
        }
        if crate::trace::saves_calls(p.process().psd()) {
            crate::trace::save_call(p, crate::trace::SavedCall::Send);
        }
    }
    res
}

// Port of erts/emulator/beam/bif.c (do_send, old-incarnation logging), OTP-29.1.1.
#[cold]
fn discard_old_incarnation(process: &Process, sender: Pid, to: Term, msg: Term) {
    let creation = match to.identity().expect("external term has a node") {
        arinsal_term::Identity::Pid { creation, .. }
        | arinsal_term::Identity::Ref { creation, .. }
        | arinsal_term::Identity::Port { creation, .. } => creation,
    };
    let mut text = b"Discarding message ".to_vec();
    arinsal_arith::printf_term::erts_printf_t(&mut text, msg, i32::MAX);
    text.extend_from_slice(b" from ");
    arinsal_arith::printf_term::erts_printf_t(&mut text, sender.to_term().unwrap(), i32::MAX);
    text.extend_from_slice(b" to ");
    arinsal_arith::printf_term::erts_printf_t(&mut text, to, i32::MAX);
    text.extend_from_slice(
        format!(
            " in an old incarnation ({creation}) of this node ({})\n",
            arinsal_term::this_node().1
        )
        .as_bytes(),
    );
    crate::utils::send_error_to_logger_str(
        process.heap.abi.group_leader,
        &String::from_utf8_lossy(&text),
    );
}

/// `send/3`: the option list, then `do_send` with its `connect`/`suspend`/`prio` flags.
// Port of erts/emulator/beam/bif.c (send_3), OTP-29.1.1.
pub(crate) extern "C" fn send_3(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [to, msg, list] = crate::bif_table::bif_args::<3>(reg);
    let Some(opts) = send_options(list) else {
        // `BIF_P->fvalue = am_badopt; BADARG | EXF_HAS_EXT_INFO`.
        return bif_badarg_with_cause(c_p, Term::atom(atoms::BADOPT));
    };
    let ok = Term::atom(atoms::OK);
    let mut refp = Term::NIL;
    let mut ctxp = Term::NIL;
    let code = do_send(c_p, to, msg, ok, opts, &mut refp, &mut ctxp);
    let p = &mut crate::CP::bif_p(c_p);
    if code >= 0 {
        return send_return(p, ok);
    }
    match code {
        SEND_NOCONNECT => Term::atom(if opts.noconnect {
            atoms::NOCONNECT
        } else {
            atoms::OK
        }),
        SEND_YIELD if opts.nosuspend => Term::atom(atoms::NOSUSPEND),
        SEND_YIELD => bif_yield(p, crate::bif_table::BIF_ERLANG_SEND_3, &[to, msg, list]),
        SEND_YIELD_RETURN if opts.nosuspend => Term::atom(atoms::NOSUSPEND),
        SEND_YIELD_RETURN => erts_bif_prep_yield_return(p, ok),
        SEND_AWAIT_RESULT => send_await_result(p, refp, Term::atom(atoms::NOSUSPEND), ok),
        SEND_BADARG => bif_badarg(c_p),
        SEND_SYSTEM_LIMIT => bif_system_limit(c_p),
        SEND_USER_ERROR => bif_error(c_p, arinsal_term::exc::EXC_ERROR),
        SEND_INTERNAL_ERROR => bif_error(c_p, arinsal_term::exc::EXC_INTERNAL_ERROR),
        SEND_YIELD_CONTINUE => send_yield_continue(p, ctxp),
        _ => unreachable!("invalid send result code {code}"),
    }
}

/// The options `send_3` reads.
#[derive(Clone, Copy, Default)]
struct SendOptions {
    noconnect: bool,
    nosuspend: bool,
    priority: bool,
}

/// `send_3`'s option loop: a proper list of `noconnect`, `nosuspend` and `priority`.
// Port of erts/emulator/beam/bif.c (send_3: the option loop), OTP-29.1.1.
fn send_options(list: Term) -> Option<SendOptions> {
    let mut options = SendOptions::default();
    let mut bad = false;
    crate::signals::each_list_item(list, |option| match option.as_atom() {
        Some(atom) if atom == atoms::NOCONNECT => options.noconnect = true,
        Some(atom) if atom == atoms::NOSUSPEND => options.nosuspend = true,
        Some(atom) if atom == atoms::PRIORITY => options.priority = true,
        _ => bad = true,
    })?;
    (!bad).then_some(options)
}
