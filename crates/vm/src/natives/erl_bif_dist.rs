//! The distribution control data BIFs of dist.c.
//!
//! Port of erts/emulator/beam/dist.c, OTP-29.1.1. Each entry has the
//! `(c_p, reg, I)` ABI used by `bif_table[].f`.

use crate::Process;
use crate::dist::{DsigPrep, DsigSendRes, DspLock, ErtsDSigSendContext};
use crate::monitor_link::node_flag;
use crate::natives::bif::{erts_bif_prep_trap, erts_bif_prep_yield_return};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::erl_term::tuple_pair;
use arinsal_term::raw::{Cons, Tuple, cons_at, proper_list_len, term_from_bits};
use arinsal_term::{
    ErtsCodePtr, ExportEntry, HeapAlloc, ProcessHeapHandle, Term, TermBuilder, atoms,
};

static SPAWN_REQUEST_YIELD_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();

/// Installs the hidden distributed spawn continuation.
// Port of erts/emulator/beam/dist.c:1152 (erts_init_dist), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &SPAWN_REQUEST_YIELD_EXPORT,
        "erts_internal",
        "spawn_request_yield",
        3,
        crate::bif_table::bif!(spawn_request_yield_3),
    );
}

fn spawn_request_yield_export() -> &'static ExportEntry {
    SPAWN_REQUEST_YIELD_EXPORT.get()
}

/// `erlang:dist_ctrl_get_data/1` returns the next framed controller packet.
// Port of erts/emulator/beam/dist.c:4559-4653 (dist_ctrl_get_data_1), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_get_data_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(crate::dist::get_data(p, handle).word())
}

/// `erlang:dist_ctrl_put_data/2` decodes and delivers a packet from the controller.
// Port of erts/emulator/beam/dist.c:4333-4557 (dist_ctrl_put_data_2), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_put_data_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle, data] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(crate::dist::put_data(p, handle, data).word())
}

/// `erts_internal:dist_spawn_request/4` validates options and sends the remote spawn request.
// Port of erts/emulator/beam/dist.c:5827-6213 (erts_internal_dist_spawn_request_4), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_dist_spawn_request_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<4>(reg);
    crate::native_hooks::from_raw(dist_spawn_request(p, &args).word())
}

// Port of erts/emulator/beam/dist.c:5827-6213 (erts_internal_dist_spawn_request_4) and
// dist.c:1843-1878 (dsig_send_spawn_request), OTP-29.1.1.
fn dist_spawn_request(p: &mut crate::CP<'_>, args: &[Term; 4]) -> Term {
    let node = args[0];
    let mfa = args[1];
    let mut opts = args[2];
    let is_spawn_request = args[3] == Term::atom(atoms::SPAWN_REQUEST);

    let Some(node_atom) = node.as_atom() else {
        return Term::atom(atoms::BADARG);
    };
    let dep = crate::node_tables::find_or_insert_dist_entry(node_atom);
    if dep.is_this() {
        return Term::atom(atoms::BADARG);
    }

    let Ok(mfa_tuple) = Tuple::try_from(mfa) else {
        return Term::atom(atoms::BADARG);
    };
    if mfa_tuple.arity() != 3 {
        return Term::atom(atoms::BADARG);
    }
    let mod_term = mfa_tuple.get(0).expect("3-tuple has index 0");
    let func_term = mfa_tuple.get(1).expect("3-tuple has index 1");
    let alist = mfa_tuple.get(2).expect("3-tuple has index 2");
    if mod_term.as_atom().is_none() || func_term.as_atom().is_none() {
        return Term::atom(atoms::BADARG);
    }
    let nargs_isize = proper_list_len(alist);
    if nargs_isize < 0 {
        return Term::atom(atoms::BADARG);
    }
    let nargs = nargs_isize as u64;

    let mut tag = Term::atom(atoms::SPAWN_REPLY);
    let mut monitor_tag = None;
    let mut monitor_oflags: u32 = 0;
    let mut monitor_opts_oflags: u32 = 0;
    let mut add_monitor = false;
    let mut add_link = false;

    let mut list = opts;
    let mut new_opts = opts;
    let mut nopts: usize = 0;
    let mut rm_opts: usize = 0;
    let mut rebuild_opts: usize = 0;

    while let Some(cons) = Cons::list_val(list) {
        let car = cons.head();
        list = cons.tail();
        nopts += 1;
        if car == Term::atom(atoms::LINK) {
            monitor_oflags |= node_flag::SPAWN_LINK;
        } else if car == Term::atom(atoms::MONITOR) {
            monitor_oflags |= node_flag::SPAWN_MONITOR;
        } else if let Some((key, value)) = tuple_pair(car) {
            if key == Term::atom(atoms::REPLY_TAG) {
                if !is_spawn_request {
                    return Term::atom(atoms::BADARG);
                }
                tag = value;
                rm_opts += 1;
                new_opts = list;
                rebuild_opts = nopts - rm_opts + usize::from(add_monitor) + usize::from(add_link);
            } else if key == Term::atom(atoms::REPLY) {
                if value == Term::atom(atoms::ERROR_ONLY) {
                    monitor_oflags |= node_flag::SPAWN_NO_SMSG;
                    monitor_oflags &= !node_flag::SPAWN_NO_EMSG;
                } else if value == Term::atom(atoms::SUCCESS_ONLY) {
                    monitor_oflags &= !node_flag::SPAWN_NO_SMSG;
                    monitor_oflags |= node_flag::SPAWN_NO_EMSG;
                } else if value == Term::atom(atoms::NO) {
                    monitor_oflags |= node_flag::SPAWN_NO_SMSG | node_flag::SPAWN_NO_EMSG;
                } else if value == Term::atom(atoms::YES) {
                    monitor_oflags &= !(node_flag::SPAWN_NO_SMSG | node_flag::SPAWN_NO_EMSG);
                } else {
                    if !is_spawn_request {
                        return Term::atom(atoms::BADARG);
                    }
                    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
                    send_spawn_error(
                        p,
                        tag,
                        reference,
                        Term::atom(atoms::BADOPT),
                        monitor_oflags & node_flag::SPAWN_NO_EMSG != 0,
                    );
                    return reference;
                }
                if !is_spawn_request {
                    return Term::atom(atoms::BADARG);
                }
                rm_opts += 1;
                new_opts = list;
                rebuild_opts = nopts - rm_opts + usize::from(add_monitor) + usize::from(add_link);
            } else if key == Term::atom(atoms::MONITOR) {
                let Some((oflags, mtag)) = crate::natives::bif::erts_monitor_opts(value) else {
                    if !is_spawn_request {
                        return Term::atom(atoms::BADARG);
                    }
                    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
                    send_spawn_error(
                        p,
                        tag,
                        reference,
                        Term::atom(atoms::BADOPT),
                        monitor_oflags & node_flag::SPAWN_NO_EMSG != 0,
                    );
                    return reference;
                };
                monitor_tag = crate::signals::monitor_tag(mtag);
                monitor_opts_oflags = oflags | node_flag::SPAWN_MONITOR;
                add_monitor = true;
                rm_opts += 1;
                new_opts = list;
                rebuild_opts = nopts - rm_opts + usize::from(add_monitor) + usize::from(add_link);
            } else if key == Term::atom(atoms::LINK) {
                let Some(priority) = crate::natives::bif::erts_link_opts(value) else {
                    if !is_spawn_request {
                        return Term::atom(atoms::BADARG);
                    }
                    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
                    send_spawn_error(
                        p,
                        tag,
                        reference,
                        Term::atom(atoms::BADOPT),
                        monitor_oflags & node_flag::SPAWN_NO_EMSG != 0,
                    );
                    return reference;
                };
                monitor_oflags |= node_flag::SPAWN_LINK;
                if priority {
                    monitor_oflags |= node_flag::SPAWN_LINK_PRIO;
                }
                add_link = true;
                rm_opts += 1;
                new_opts = list;
                rebuild_opts = nopts - rm_opts + usize::from(add_monitor) + usize::from(add_link);
            }
        }
    }
    if list != Term::NIL {
        return Term::atom(atoms::BADARG);
    }

    monitor_oflags |= monitor_opts_oflags;

    if rm_opts != 0 {
        if rebuild_opts != 0 {
            // Port of erts/emulator/beam/dist.c:5998-6061 (erts_internal_dist_spawn_request_4),
            // OTP-29.1.1: rebuild only the prefix before the last removed option and reuse
            // `new_opts` as the tail.
            let mut heap = ProcessHeapHandle(p.heap_mut());
            let start = heap.alloc_halloc(2 * rebuild_opts);
            let mut hp = start.wrapping_add(2 * (rebuild_opts - 1));
            let make_list = |cell: *mut u64| term_from_bits(cell.addr() as u64 | 1);
            let push = |hp: &mut *mut u64, car| {
                let cell = *hp;
                *hp = cell.wrapping_sub(2);
                cons_at(cell, car, make_list(*hp))
            };
            let reusable_tail = new_opts;
            new_opts = make_list(hp);
            let mut previous = Term::NIL;
            if add_link {
                previous = push(&mut hp, Term::atom(atoms::LINK));
            }
            if add_monitor {
                previous = push(&mut hp, Term::atom(atoms::MONITOR));
            }
            let mut scan = opts;
            let mut rm_cnt = 0usize;
            while let Some(cons) = Cons::list_val(scan) {
                let car = cons.head();
                scan = cons.tail();
                if let Some((key, _)) = tuple_pair(car)
                    && (key == Term::atom(atoms::REPLY_TAG)
                        || key == Term::atom(atoms::REPLY)
                        || key == Term::atom(atoms::MONITOR)
                        || key == Term::atom(atoms::LINK))
                {
                    rm_cnt += 1;
                    if rm_cnt == rm_opts {
                        debug_assert_eq!(scan, reusable_tail);
                        Cons::try_from(previous)
                            .expect("rebuilt prefix precedes its reusable tail")
                            .set_tail(scan);
                        break;
                    }
                    continue;
                }
                previous = push(&mut hp, car);
            }
            debug_assert_eq!(hp, start.wrapping_sub(2));
        }
        opts = new_opts;
    }

    // Port of erts/emulator/beam/dist.c:6067-6079 (erts_internal_dist_spawn_request_4), OTP-29.1.1.
    let reference = if monitor_oflags & node_flag::STATE_ALIAS_MASK != 0 {
        crate::natives::erl_bif_unique::erts_make_pid_ref(p)
    } else {
        crate::natives::erl_bif_unique::erts_make_ref(p)
    };
    let result = if is_spawn_request {
        reference
    } else {
        let spawns_monitor = Term::atom(if monitor_oflags & node_flag::SPAWN_MONITOR != 0 {
            atoms::TRUE
        } else {
            atoms::FALSE
        });
        let mut heap = ProcessHeapHandle(p.heap_mut());
        TermBuilder::new(&mut heap).tuple2(reference, spawns_monitor)
    };
    let no_error_msg = monitor_oflags & node_flag::SPAWN_NO_EMSG != 0;

    // erts_dsig_prepare(&ctx, dep, BIF_P, ERTS_PROC_LOCK_MAIN, ERTS_DSP_RLOCK, 0, 0, 1).
    let mut ctx = ErtsDSigSendContext::default();
    let (code, entry) = crate::dist::erts_dsig_prepare(
        &mut ctx,
        &dep,
        Some(&mut *p),
        DspLock::RLock,
        false,
        false,
        true,
    );
    let entry = match code {
        DsigPrep::NotAlive | DsigPrep::NotConnected => {
            send_spawn_error(
                p,
                tag,
                reference,
                Term::atom(atoms::NOCONNECTION),
                no_error_msg,
            );
            return result;
        }
        DsigPrep::Connected | DsigPrep::Pending => {
            let entry = entry.expect("ERTS_DSP_RLOCK returns the locked entry");
            if code == DsigPrep::Connected && entry.dflags & crate::node_tables::DFLAG_SPAWN == 0 {
                drop(entry);
                send_spawn_error(p, tag, reference, Term::atom(atoms::NOTSUP), no_error_msg);
                return result;
            }
            entry
        }
        DsigPrep::WouldSuspend => unreachable!("spawn request allows suspension"),
    };

    // Port of erts/emulator/beam/dist.c:6100-6110 (erts_internal_dist_spawn_request_4), OTP-29.1.1.
    let mfna = {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        let mut builder = TermBuilder::new(&mut heap);
        let nargs_term = builder.int_from_u64(nargs);
        builder.tuple3(mod_term, func_term, nargs_term)
    };

    let me = p
        .process()
        .self_pid()
        .expect("a distributed spawn has a caller");
    let group_leader = p.heap().abi.group_leader;
    // Port of erts/emulator/beam/dist.c:6112-6125 (erts_internal_dist_spawn_request_4), OTP-29.1.1:
    // erts_monitor_create(ERTS_MON_TYPE_DIST_PROC, ref, self, am_pending, tag, mon_tag);
    // mdp->origin.flags |= monitor_oflags;
    let (origin, target) = crate::proc_create::ProcessMonitor::create_with_oflags(
        crate::monitor_link::node_type::MONITOR_DIST_PROC,
        reference,
        node_flag::SPAWN_PENDING | monitor_oflags,
        me.into(),
        Term::atom(atoms::PENDING),
        tag,
        monitor_tag,
    );
    let mld = entry.mld.expect("a connected or pending entry has its mld");
    p.monitors_mut().insert(origin);
    // erts_monitor_dist_insert(&mdp->u.target, dep->mld) under the entry lock.
    let inserted = mld.monitor_insert(target);
    debug_assert!(inserted.is_ok());
    drop(entry);
    if monitor_oflags & node_flag::PRIO_ML != 0 {
        p.prio_item_added(crate::receive::PrioItemType::Monitor);
    }

    ctx.reds =
        i64::from(p.process().heap.abi.fcalls.max(0)) * crate::dist::TERM_TO_BINARY_LOOP_FACTOR;
    dsig_send_spawn_request_ctl(
        &mut ctx,
        p,
        dep.sysname,
        [
            reference,
            crate::dist::local_pid_term(me),
            group_leader,
            mfna,
            opts,
        ],
        alist,
    );
    match crate::dist::erts_dsig_send(&mut ctx, Some(&mut *p)) {
        DsigSendRes::Ok => {}
        DsigSendRes::Yield => {
            return erts_bif_prep_yield_return(p, result);
        }
        DsigSendRes::Continue => {
            p.set_gc_enabled(false);
            let state = crate::dist::erts_dsend_export_trap_context(p, &mut ctx);
            // Port of erts/emulator/beam/dist.c:6149 (BUMP_ALL_REDS), OTP-29.1.1.
            crate::natives::bif::bump_all_reds(p);
            let regs = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
            erts_bif_prep_trap(p, regs, spawn_request_yield_export(), &[state, result, tag]);
            return Term::NON_VALUE;
        }
        DsigSendRes::TooLarge => {
            delete_pending_spawn_monitor(p, reference);
            send_spawn_error(
                p,
                tag,
                reference,
                Term::atom(atoms::SYSTEM_LIMIT),
                no_error_msg,
            );
        }
    }
    result
}

/// The control message and payload of `dsig_send_spawn_request(ctx, ref, from, gl, mfa,
/// alist, opts)`: `DOP_SPAWN_REQUEST`, or with a seq-trace token `DOP_SPAWN_REQUEST_TT`,
/// presented to the tracer as two sends (all data but the argument list, then the argument
/// list, which becomes a message; see erl_create_process).
// Port of erts/emulator/beam/dist.c:1843-1879 (dsig_send_spawn_request), OTP-29.1.1.
fn dsig_send_spawn_request_ctl(
    ctx: &mut ErtsDSigSendContext,
    sender: &mut crate::CP<'_>,
    node: arinsal_term::Atom,
    [reference, from, gl, mfa, opts]: [Term; 5],
    alist: Term,
) {
    if !crate::seq_trace::has_token(sender.process()) {
        ctx.set_ctl(29, &[reference, from, gl, mfa, opts]);
    } else {
        let node = Term::atom(node);
        let mut tmp_heap = [0u64; 8];
        crate::seq_trace::update_serial(sender.as_ptr());
        let token = crate::seq_trace::token_of(sender.process());
        let msg = arinsal_term::tuple_in(
            &mut tmp_heap,
            &[
                Term::atom(atoms::SPAWN_REQUEST),
                reference,
                from,
                gl,
                mfa,
                opts,
            ],
        );
        crate::seq_trace::seq_trace_output(
            token,
            msg,
            crate::seq_trace::SEND,
            node,
            sender.process(),
        );
        crate::seq_trace::update_serial(sender.as_ptr());
        let token = crate::seq_trace::token_of(sender.process());
        crate::seq_trace::seq_trace_output(
            token,
            alist,
            crate::seq_trace::SEND,
            node,
            sender.process(),
        );
        ctx.set_ctl(30, &[reference, from, gl, mfa, opts, token]);
    }
    ctx.set_msg(Some(alist));
}

// Port of erts/emulator/beam/dist.c:5762 (spawn_request_yield_3), OTP-29.1.1.
extern "C" fn spawn_request_yield_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [state, result, tag] = crate::bif_table::bif_args::<3>(reg);
    let outcome = state
        .with_magic_payload_mut::<crate::bif_traps::TrapContext<ErtsDSigSendContext>, _>(|ctx| {
            crate::dist::dsend_continue(p, &mut ctx.0)
        })
        .expect("distributed spawn continuation carries its send context");
    crate::native_hooks::from_raw(match outcome {
        DsigSendRes::Ok => {
            p.set_gc_enabled(true);
            result.word()
        }
        DsigSendRes::Yield => {
            p.set_gc_enabled(true);
            erts_bif_prep_yield_return(p, result).word()
        }
        DsigSendRes::Continue => {
            // Port of erts/emulator/beam/dist.c:5784 (BUMP_ALL_REDS), OTP-29.1.1.
            crate::natives::bif::bump_all_reds(p);
            let regs = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
            erts_bif_prep_trap(p, regs, spawn_request_yield_export(), &[state, result, tag]);
            Term::NON_VALUE.word()
        }
        DsigSendRes::TooLarge => {
            p.set_gc_enabled(true);
            let reference = tuple_pair(result).map_or(result, |(reference, _)| reference);
            delete_pending_spawn_monitor(p, reference);
            send_spawn_error(p, tag, reference, Term::atom(atoms::SYSTEM_LIMIT), false);
            result.word()
        }
    })
}

// Port of erts/emulator/beam/dist.c (spawn_request_yield_3 and
// erts_internal_dist_spawn_request_4, ERTS_DSIG_SEND_TOO_LRG), OTP-29.1.1.
fn delete_pending_spawn_monitor(p: &mut crate::CP<'_>, reference: Term) {
    if let Some(origin) = p.monitors_mut().remove(reference) {
        if origin.view().flags() & node_flag::PRIO_ML != 0 {
            {
                let (heap, _, psd) = p.rootset_mut();
                Process::prio_item_deleted(
                    &mut heap.abi.sig_qs,
                    psd,
                    crate::receive::PrioItemType::Monitor,
                );
            };
        }
        crate::dist::release_origin(origin);
    }
}

// Port of erts/emulator/beam/dist.c:6206-6210 (erts_internal_dist_spawn_request_4), OTP-29.1.1.
fn send_spawn_error(
    p: &mut crate::CP<'_>,
    tag: Term,
    reference: Term,
    reason: Term,
    no_error_msg: bool,
) {
    if no_error_msg {
        return;
    }
    super::erl_process::erts_send_local_spawn_reply(p, None, tag, reference, reason, Term::NIL);
}

#[cfg(test)]
mod tests {
    use arinsal_difftest::{CallResult, RefErl};

    const SOURCE: &str = r#"
-module(erl_bif_dist_diff).
-export([run/0]).
run() ->
    Far = 'dist_spawn_diff_absent@localhost',
    MFA = {erlang, abs, [1]},
    {
        erts_internal:dist_spawn_request(123, MFA, [], spawn_request),
        erts_internal:dist_spawn_request(node(), MFA, [], spawn_request),
        erts_internal:dist_spawn_request(Far, bad, [], spawn_request),
        erts_internal:dist_spawn_request(Far, {erlang, abs}, [], spawn_request),
        erts_internal:dist_spawn_request(Far, {1, abs, []}, [], spawn_request),
        erts_internal:dist_spawn_request(Far, {erlang, 1, []}, [], spawn_request),
        erts_internal:dist_spawn_request(Far, {erlang, abs, [1 | 2]}, [], spawn_request),
        erts_internal:dist_spawn_request(Far, {erlang, abs, 1}, [], spawn_request),
        erts_internal:dist_spawn_request(Far, MFA, bad, spawn_request),
        erts_internal:dist_spawn_request(Far, MFA, [link | bad], spawn_request),
        erts_internal:dist_spawn_request(Far, MFA, [{reply_tag, t}], spawn_opt),
        erts_internal:dist_spawn_request(Far, MFA, [{reply, yes}], spawn_opt),
        erts_internal:dist_spawn_request(Far, MFA, [{reply, no}], spawn_opt),
        erts_internal:dist_spawn_request(Far, MFA, [{reply, bad}], spawn_opt),
        erts_internal:dist_spawn_request(Far, MFA, [{monitor, bad}], spawn_opt),
        erts_internal:dist_spawn_request(Far, MFA, [{link, bad}], spawn_opt),
        req(Far, MFA, [{reply, bad}]),
        req(Far, MFA, [{reply_tag, my_tag}, {reply, bad}]),
        req(Far, MFA, [{reply, no}, {reply, bad}]),
        req(Far, MFA, [{reply, success_only}, {reply, bad}]),
        req(Far, MFA, [{reply, bad} | tail]),
        req(Far, MFA, [{monitor, bad}]),
        req(Far, MFA, [{monitor, [bad]}]),
        req(Far, MFA, [{link, bad}]),
        req(Far, MFA, [{link, [bad]}]),
        req(Far, MFA, []),
        req(Far, MFA, [link, monitor]),
        req(Far, MFA, [{reply_tag, custom_tag}]),
        req(Far, MFA, [{reply, error_only}]),
        req(Far, MFA, [{reply, success_only}]),
        req(Far, MFA, [{reply, no}]),
        req(Far, MFA, [{reply, no}, {reply, yes}]),
        req(Far, MFA, [{monitor, [{tag, down_tag}, priority, {alias, explicit_unalias}]}]),
        req(Far, MFA, [{link, [priority]}]),
        req(Far, MFA, [link, {reply_tag, t1}, {monitor, [{tag, m1}]}, {link, [priority]}, {min_heap_size, 100}]),
        req(Far, MFA, [{reply_tag, t2}, {min_heap_size, 100}]),
        opt(Far, MFA, []),
        opt(Far, MFA, [monitor]),
        opt(Far, MFA, [{monitor, [{tag, m2}]}]),
        opt(Far, MFA, [{link, [priority]}]),
        badarg(fun() -> erlang:spawn_request(Far, erlang, abs, 1, []) end)
    }.

req(Far, MFA, Opts) ->
    Ref = erts_internal:dist_spawn_request(Far, MFA, Opts, spawn_request),
    {is_reference(Ref), drain(Ref)}.

opt(Far, MFA, Opts) ->
    {Ref, Mon} = erts_internal:dist_spawn_request(Far, MFA, Opts, spawn_opt),
    {is_reference(Ref), Mon, drain(Ref)}.

drain(Ref) ->
    receive
        {Tag, Ref, Status, Reason} -> {Tag, Status, Reason}
    after 0 ->
        quiet
    end.

badarg(F) ->
    try F() of
        _ -> unexpected
    catch
        error:badarg -> badarg
    end.
"#;

    #[test]
    fn dist_spawn_request_matches_otp_29_on_scheduler() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping dist_spawn_request differential test");
            return;
        };
        let beam = reference
            .compile_named("erl_bif_dist_diff", SOURCE, &[])
            .unwrap();
        reference.load("erl_bif_dist_diff", &beam).unwrap();
        let expected = reference.call("erl_bif_dist_diff", "run", &[]);
        let mut vm = crate::boot::test_node();
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("erl_bif_dist_diff", "run", &[], 2)
            .unwrap();
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
    }
}
