//! The distribution control data BIFs of dist.c.
//!
//! Port of erts/emulator/beam/dist.c, OTP-29.1.1. Each entry has the
//! `(c_p, reg, I)` ABI used by `bif_table[].f`.

use crate::dist::{DistSendResult, DsendContinue, DsigSendContext};
use crate::natives::bif::{bif_error, erts_bif_prep_trap};
use crate::{Process, VmError};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::OwnedTerm;
use arinsal_sched::RunCtx;
use arinsal_term::{ExportEntry, Term, atoms, exc, global_atoms, to_owned};
use std::sync::OnceLock;

static SPAWN_REQUEST_YIELD_EXPORT: OnceLock<ExportEntry> = OnceLock::new();

/// Installs the hidden distributed spawn continuation.
// Port of erts/emulator/beam/dist.c:1152 (erts_init_dist), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_hidden_export(
        &SPAWN_REQUEST_YIELD_EXPORT,
        "erts_internal",
        "spawn_request_yield",
        3,
        crate::bif_table::bif!(spawn_request_yield_3),
    );
}

fn spawn_request_yield_export() -> &'static ExportEntry {
    SPAWN_REQUEST_YIELD_EXPORT
        .get()
        .expect("spawn_request_yield_export initialized by erts_init_dist")
}

/// `erlang:dist_ctrl_get_data/1` returns the next framed controller packet.
// Port of erts/emulator/beam/dist.c:4559-4653 (dist_ctrl_get_data_1), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_get_data_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |_vm, process, ctx, [handle]| {
        crate::dist::get_data(process, ctx, handle)
    })
}

/// `erlang:dist_ctrl_put_data/2` decodes and delivers a packet from the controller.
// Port of erts/emulator/beam/dist.c:4333-4557 (dist_ctrl_put_data_2), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_put_data_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |_vm, process, ctx, [handle, data]| {
        crate::dist::put_data(process, ctx, handle, data)
    })
}

/// `erts_internal:dist_spawn_request/4` validates options and sends the remote spawn request.
// Port of erts/emulator/beam/dist.c:5827-6098 (erts_internal_dist_spawn_request_4), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_dist_spawn_request_4(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched::<4>(c_p, reg, i, |_vm, process, ctx, args| {
        dist_spawn_request(process, ctx, &args)
    })
}

fn dist_spawn_request(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/dist.c:5827 (erts_internal_dist_spawn_request_4), OTP-29.1.1.
    let Some(node) = atom_name(args[0]) else {
        return Err(badarg());
    };
    let local = crate::node_tables::this_node().0.to_owned();
    if node == local {
        return Err(badarg());
    }
    let mfa = owned(args[1])?;
    let OwnedTerm::Tuple(values) = &mfa else {
        return Err(badarg());
    };
    if values.len() != 3
        || !matches!(&values[0], OwnedTerm::Atom(_))
        || !matches!(&values[1], OwnedTerm::Atom(_))
        || !matches!(&values[2], OwnedTerm::List { .. } | OwnedTerm::Nil)
    {
        return Err(badarg());
    }
    let options = owned(args[2])?;
    let option_terms = crate::signals::list(args[2]).ok_or_else(badarg)?;
    let kind = atom_name(args[3]).ok_or_else(badarg)?;
    let mut tag = Term::atom(atoms::SPAWN_REPLY);
    let mut monitor_tag = None;
    let mut monitor = false;
    let mut monitor_priority = false;
    let mut link = false;
    let mut link_priority = false;
    let mut no_success_msg = false;
    let mut no_error_msg = false;
    let mut badopt = false;
    let mut wire_opts = Vec::new();
    match &options {
        OwnedTerm::Nil => {}
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => {
            for (option, original) in elems.iter().zip(option_terms.iter().copied()) {
                match option {
                    OwnedTerm::Atom(name) if name == "monitor" => {
                        monitor = true;
                        wire_opts.push(option.clone());
                    }
                    OwnedTerm::Atom(name) if name == "link" => {
                        link = true;
                        wire_opts.push(option.clone());
                    }
                    OwnedTerm::Tuple(pair) if pair.len() == 2 => match &pair[0] {
                        OwnedTerm::Atom(name) if name == "reply_tag" => {
                            if kind != "spawn_request" {
                                return Err(badarg());
                            }
                            tag = crate::natives::proc::tuple2(original).ok_or_else(badarg)?.1;
                        }
                        OwnedTerm::Atom(name) if name == "reply" => match &pair[1] {
                            OwnedTerm::Atom(v) if v == "error_only" => {
                                no_success_msg = true;
                                no_error_msg = false;
                            }
                            OwnedTerm::Atom(v) if v == "no" => {
                                no_success_msg = true;
                                no_error_msg = true;
                            }
                            OwnedTerm::Atom(v) if v == "success_only" => {
                                no_success_msg = false;
                                no_error_msg = true;
                            }
                            OwnedTerm::Atom(v) if v == "yes" => {
                                no_success_msg = false;
                                no_error_msg = false;
                            }
                            _ if kind == "spawn_request" => badopt = true,
                            _ => return Err(badarg()),
                        },
                        OwnedTerm::Atom(name) if name == "monitor" => {
                            monitor = true;
                            match crate::signals::spawn_monitor_options(
                                crate::natives::proc::tuple2(original).ok_or_else(badarg)?.1,
                            ) {
                                Some((down_tag, _, priority)) => {
                                    monitor_tag = down_tag;
                                    monitor_priority = priority;
                                }
                                None if kind == "spawn_request" => badopt = true,
                                None => return Err(badarg()),
                            }
                            wire_opts.push(OwnedTerm::Atom("monitor".into()));
                        }
                        OwnedTerm::Atom(name) if name == "link" => {
                            let priority = crate::natives::bif::erts_link_opts(
                                crate::natives::proc::tuple2(original).ok_or_else(badarg)?.1,
                            );
                            match priority {
                                Some(priority) => {
                                    link = true;
                                    link_priority |= priority;
                                }
                                None if kind == "spawn_request" => badopt = true,
                                None => return Err(badarg()),
                            }
                            wire_opts.push(OwnedTerm::Atom("link".into()));
                        }
                        _ => wire_opts.push(option.clone()),
                    },
                    _ => wire_opts.push(option.clone()),
                }
            }
        }
        _ => return Err(badarg()),
    }
    let id = arinsal_sched::unique::next_ref_id();
    let reference = crate::signals::reference(process, id);
    let result = if kind == "spawn_opt" {
        crate::natives::proc::make_tuple(
            process,
            &[
                reference,
                Term::atom(if monitor { atoms::TRUE } else { atoms::FALSE }),
            ],
        )?
    } else {
        reference
    };
    if badopt {
        send_spawn_error(
            process,
            tag,
            reference,
            Term::atom(atoms::BADOPT),
            no_error_msg,
        )?;
        return Ok(result);
    }
    let dep = crate::node_tables::find_or_insert_dist_entry_atom(
        arinsal_term::global_atoms()
            .intern(&node)
            .map_err(|_| badarg())?,
    );
    let (connection_id, mld, connected, dflags) =
        match crate::dist::dsig_prepare(process, ctx, &dep, true, true)? {
            crate::dist::DsigPrepare::Connected {
                connection_id,
                mld,
                connected,
                dflags,
            } => (connection_id, mld, connected, dflags),
            crate::dist::DsigPrepare::NotAlive | crate::dist::DsigPrepare::NotConnected => {
                send_spawn_error(
                    process,
                    tag,
                    reference,
                    Term::atom(atoms::NOCONNECTION),
                    no_error_msg,
                )?;
                return Ok(result);
            }
            crate::dist::DsigPrepare::WouldSuspend => {
                unreachable!("spawn request allows suspension")
            }
        };
    if connected && dflags & crate::node_tables::DFLAG_SPAWN == 0 {
        send_spawn_error(
            process,
            tag,
            reference,
            Term::atom(atoms::NOTSUP),
            no_error_msg,
        )?;
        return Ok(result);
    }
    let wire_options = if wire_opts.is_empty() {
        OwnedTerm::Nil
    } else {
        OwnedTerm::List {
            elems: wire_opts,
            tail: Box::new(OwnedTerm::Nil),
        }
    };
    let mfa_control = OwnedTerm::tuple(vec![
        values[0].clone(),
        values[1].clone(),
        OwnedTerm::Int(list_owned_len(&values[2]).ok_or_else(badarg)? as i64),
    ]);
    let me = ctx.pid();
    let group_leader = process.heap.abi.group_leader;
    let mut ctl = crate::dist::CtlHeap::new();
    let fields = [
        reference,
        crate::dist::local_pid_term(me),
        group_leader,
        ctl.owned(&mfa_control)?,
        ctl.owned(&wire_options)?,
    ];
    let control = ctl.control(29, &fields)?;
    let spawn_args = ctl.owned(&values[2])?;
    let mut oflags = crate::monitor_link::node_flag::SPAWN_PENDING;
    for (set, flag) in [
        (monitor, crate::monitor_link::node_flag::SPAWN_MONITOR),
        (link, crate::monitor_link::node_flag::SPAWN_LINK),
        (
            link_priority,
            crate::monitor_link::node_flag::SPAWN_LINK_PRIO,
        ),
        (
            no_success_msg,
            crate::monitor_link::node_flag::SPAWN_NO_SMSG,
        ),
        (no_error_msg, crate::monitor_link::node_flag::SPAWN_NO_EMSG),
        (monitor_priority, crate::monitor_link::node_flag::PRIO_ML),
    ] {
        if set {
            oflags |= flag;
        }
    }
    let info = crate::proc_create::MonitorInfo::new(monitor_tag, None).with_dist_target(
        crate::proc_create::DistTarget::spawn_pending(tag, mld.clone()),
    );
    let (mut origin, target) = crate::monitor_link::Monitor::create(
        crate::monitor_link::node_type::MONITOR_DIST_PROC,
        crate::monitor_link::MonitorReference::ordinary(reference),
        me.into(),
        arinsal_term::Term::atom(arinsal_term::atoms::PENDING),
        0,
        info,
        crate::proc_create::OriginMonitor::Distributed,
    );
    origin.add_flags(oflags);
    process.monitors.insert(origin);
    if let Err(target) = mld.monitor_insert(target) {
        crate::dist::send_monitor_down_noconnection(process.runtime.scheduler()?, target);
    }
    if monitor_priority {
        process.prio_item_added(crate::receive::PrioItemType::Monitor);
    }
    let sent = crate::dist::queue_outgoing_with_options(
        process,
        ctx,
        &dep,
        connection_id,
        control,
        Some(spawn_args),
        true,
        true,
    );
    match sent {
        Ok(DistSendResult::Queued | DistSendResult::NotConnected) => {}
        Ok(DistSendResult::Yield) => {
            return Err(crate::natives::code::erts_bif_yield_return(process, result));
        }
        Ok(DistSendResult::Continue(ctx)) => {
            process.set_gc_enabled(false);
            let state = crate::dist::erts_dsend_export_trap_context(process, ctx);
            process.heap.abi.fcalls = 0;
            let regs = crate::beam_common::erts_proc_sched_x_reg_array(process);
            erts_bif_prep_trap(
                process,
                regs,
                spawn_request_yield_export(),
                &[state, result, tag],
            );
            return Ok(Term::NON_VALUE);
        }
        Ok(DistSendResult::WouldSuspend) => unreachable!("spawn request allows suspension"),
        Ok(DistSendResult::TooLarge) => {
            delete_pending_spawn_monitor(process, reference);
            send_spawn_error(
                process,
                tag,
                reference,
                Term::atom(atoms::SYSTEM_LIMIT),
                no_error_msg,
            )?;
        }
        Err(error) => {
            delete_pending_spawn_monitor(process, reference);
            return Err(error);
        }
    }
    Ok(result)
}

// Port of erts/emulator/beam/dist.c:5762 (spawn_request_yield_3), OTP-29.1.1.
extern "C" fn spawn_request_yield_3(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return Term::NON_VALUE.word();
    };
    let [state, result, tag] = crate::bif_table::bif_args::<3>(reg);
    let sender = process
        .self_pid()
        .expect("distributed spawn runs as a process");
    let outcome = state
        .with_magic_payload_mut::<crate::bif_traps::TrapContext<DsigSendContext>, _>(|ctx| {
            crate::dist::dsend_continue(process, &mut ctx.0, sender)
        })
        .expect("distributed spawn continuation carries its send context");
    match outcome {
        Ok(DsendContinue::Done) => {
            process.set_gc_enabled(true);
            result.word()
        }
        Ok(DsendContinue::Yield { .. }) => {
            process.set_gc_enabled(true);
            crate::natives::bif::bif_ret(
                c_p,
                i,
                Err(crate::natives::code::erts_bif_yield_return(process, result)),
            )
        }
        Ok(DsendContinue::Continue) => {
            process.heap.abi.fcalls = 0;
            let regs = crate::beam_common::erts_proc_sched_x_reg_array(process);
            erts_bif_prep_trap(
                process,
                regs,
                spawn_request_yield_export(),
                &[state, result, tag],
            );
            Term::NON_VALUE.word()
        }
        Ok(DsendContinue::TooLarge) => {
            process.set_gc_enabled(true);
            let reference = arinsal_term::erl_term::tuple_pair(result)
                .map_or(result, |(reference, _)| reference);
            delete_pending_spawn_monitor(process, reference);
            let reply = send_spawn_error(
                process,
                tag,
                reference,
                Term::atom(atoms::SYSTEM_LIMIT),
                false,
            );
            crate::natives::bif::bif_ret(c_p, i, reply.map(|()| result))
        }
        Err(_) => bif_error(c_p, exc::EXC_INTERNAL_ERROR),
    }
}

// Port of erts/emulator/beam/dist.c (spawn_request_yield_3 and
// erts_internal_dist_spawn_request_4, ERTS_DSIG_SEND_TOO_LRG), OTP-29.1.1.
fn delete_pending_spawn_monitor(process: &mut Process, reference: Term) {
    if let Some(origin) = process.monitors.remove(reference) {
        if origin.view().prio_ml() {
            Process::prio_item_deleted(
                &mut process.inbox,
                &mut process.psd,
                &mut process.heap.abi.sig_qs.recv_mrk_blk,
                crate::receive::PrioItemType::Monitor,
            );
        }
        crate::dist::release_origin(origin);
    }
}

fn atom_name(term: Term) -> Option<String> {
    global_atoms()
        .text(term.as_atom()?)
        .map(|name| name.to_string())
}

fn owned(term: Term) -> Result<OwnedTerm, VmError> {
    to_owned(term).map_err(|_| badarg())
}

fn list_owned_len(term: &OwnedTerm) -> Option<usize> {
    match term {
        OwnedTerm::Nil => Some(0),
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => Some(elems.len()),
        _ => None,
    }
}

fn send_spawn_error(
    process: &mut Process,
    tag: Term,
    reference: Term,
    reason: Term,
    no_error_msg: bool,
) -> Result<(), VmError> {
    if no_error_msg {
        return Ok(());
    }
    super::erl_process::erts_send_local_spawn_reply(
        process,
        None,
        tag,
        reference,
        reason,
        Term::NIL,
    )
}

fn badarg() -> VmError {
    VmError::Freason(arinsal_term::exc::EXC_BADARG)
}
