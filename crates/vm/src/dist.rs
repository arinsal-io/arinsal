//! Distribution controller state and the VM side of the controller BIFs.
//!
//! Control tuples and packet framing follow `erts/emulator/beam/dist.c` in
//! OTP-29.1.1. Socket ownership remains in Erlang's distribution modules.

use crate::natives::external_dist::{ErtsDistExternal, ErtsDistExternalData};
use crate::node_tables::{self, DistState};
use crate::process::Message;
use crate::{Process, VmError};
use arinsal_etf::{DistributionHeader, OwnedTerm};
use arinsal_external::dist::{
    DistHeaderFinalize, DsigEncode, DsigEncodeResult, ErtsDistOutputBuf,
    erts_encode_ext_dist_header_finalize,
};
use arinsal_sched::{Pid, RunCtx, Signal, plain_event_node};
use arinsal_term::message::NodeFragment;
use arinsal_term::{Atom, Term, TermBuilder, TermKind, from_owned, global_atoms, to_owned};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

mod elink;
mod emon;
pub(crate) mod raw;
pub(crate) use elink::{
    DistLinkHalf, proc_exit_handle_dist_link, proc_exit_handle_link, reply_dist_unlink_ack,
    send_link_exit_noconnection,
};
pub(crate) use emon::{
    RemoteObject, demonitor_remote, handle_dist_demonitor, insert_spawn_child_monitor,
    proc_exit_handle_dist_monitor, proc_exit_handle_target, release_origin, remote_object,
    send_monitor_down_noconnection,
};

static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1 << 40);

/// Build the `erts_dflags` global literal.
// Port of erts/emulator/beam/dist.c:1155-1185 (init_dist), OTP-29.1.1. Guarded by a `Once`
// because a VM can boot more than once in one process.
pub(crate) fn init_dist_dflags_record() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let mut build = arinsal_term::global_literal_allocate(7);
        let record = arinsal_term::TermBuilder::new(&mut build)
            .tuple(&[
                Term::atom(arinsal_term::atoms::ERTS_DFLAGS),
                integer(node_tables::DFLAG_DIST_DEFAULT),
                integer(node_tables::DFLAG_DIST_MANDATORY),
                integer(node_tables::DFLAG_DIST_ADDABLE),
                integer(node_tables::DFLAG_DIST_REJECTABLE),
                integer(node_tables::DFLAG_DIST_STRICT_ORDER),
            ])
            .expect("dflags literal");
        arinsal_term::set_global_dflags_record(build.register(record));
    });
}

/// Port of erts/emulator/beam/dist.c:5543 (erts_internal_get_dflags_0), OTP-29.1.1.
fn get_dflags(process: &mut Process) -> Result<Term, VmError> {
    let mask = !node_tables::test_remove_dflags(None);
    if mask == u64::MAX {
        return Ok(arinsal_term::global_dflags_record());
    }
    tuple(
        process,
        vec![
            Term::atom(arinsal_term::atoms::ERTS_DFLAGS),
            integer(node_tables::DFLAG_DIST_DEFAULT & mask),
            integer(node_tables::DFLAG_DIST_MANDATORY & mask),
            integer(node_tables::DFLAG_DIST_ADDABLE & mask),
            integer(node_tables::DFLAG_DIST_REJECTABLE & mask),
            integer(node_tables::DFLAG_DIST_STRICT_ORDER & mask),
        ],
    )
}

/// Port of erts/emulator/beam/dist.c:5571 (erts_internal_get_creation_0), OTP-29.1.1.
fn get_creation() -> Result<Term, VmError> {
    let creation = node_tables::this_node().1;
    if creation == 0 {
        Ok(Term::atom(arinsal_term::atoms::UNDEFINED))
    } else {
        Ok(integer(u64::from(creation)))
    }
}

/// Port of erts/emulator/beam/dist.c:5588 (erts_internal_new_connection_1), OTP-29.1.1.
fn new_connection(process: &mut Process, node: Term) -> Result<Term, VmError> {
    let OwnedTerm::Atom(ref name) = owned(node)? else {
        return Err(badarg());
    };
    let (conn_id, entry_ref) = node_tables::lock()
        .new_connection(name)
        .ok_or_else(badarg)?;
    let reference = crate::signals::reference(process, entry_ref);
    tuple(process, vec![integer(u64::from(conn_id)), reference])
}

/// Port of erts/emulator/beam/dist.c:5693 (erts_internal_abort_pending_connection_2), OTP-29.1.1.
fn abort_pending_connection(process: &Process, node: Term, dhandle: Term) -> Result<Term, VmError> {
    let OwnedTerm::Atom(ref name) = owned(node)? else {
        return Err(badarg());
    };
    let (conn_id, entry_ref) = parse_dhandle(dhandle)?;
    let result = abort_pending_connection_locally(process.runtime, name, conn_id, entry_ref)?;
    Ok(boolean(result.ok_or_else(badarg)?))
}

fn parse_dhandle(term: Term) -> Result<(u32, u64), VmError> {
    let OwnedTerm::Tuple(ref parts) = owned(term)? else {
        return Err(badarg());
    };
    if parts.len() != 2 {
        return Err(badarg());
    }
    let conn_id = as_u32(&parts[0]).ok_or_else(badarg)?;
    let OwnedTerm::Ref { ids, .. } = &parts[1] else {
        return Err(badarg());
    };
    if ids.len() < 2 {
        return Err(badarg());
    }
    let entry_ref = u64::from(ids[0]) | (u64::from(ids[1]) << 32);
    Ok((conn_id, entry_ref))
}

/// The argument of `setup_connection_distctrl`.
// Port of erts/emulator/beam/dist.c:5108 (ErtsSetupConnDistCtrl), OTP-29.1.1.
pub(crate) struct SetupConnDistCtrl {
    dep: node_tables::DistEntryRef,
    node: Term,
    dflags: u64,
    creation: u32,
    setup_pid: Pid,
}

// Port of erts/emulator/beam/dist.c:5127 (erts_internal_create_dist_channel_3), OTP-29.1.1:
// failures are returned as the atoms `badarg` / `system_limit`, which erlang:setnode/3 raises.
fn create_channel(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
) -> Result<Term, VmError> {
    let badarg_res = Ok(Term::atom(arinsal_term::atoms::BADARG));
    // `net_kernel` must be the true net_kernel (ERTS_PROC_GET_DIST_ENTRY == this entry).
    let runtime = process.runtime;
    if runtime.reg.whereis_proc_str("net_kernel").is_none() || !node_tables::is_alive() {
        return badarg_res;
    }
    // Node name...
    let OwnedTerm::Atom(ref node) = owned(args[0])? else {
        return badarg_res;
    };
    if !node.contains('@') {
        return badarg_res;
    }
    // Distribution controller...
    let port_controller = if args[1].is_port() {
        Some(args[1])
    } else if let OwnedTerm::Pid { .. } = owned(args[1])? {
        None
    } else {
        return badarg_res;
    };
    let OwnedTerm::Tuple(ref options) = owned(args[2])? else {
        return badarg_res;
    };
    if options.len() != 2 {
        return badarg_res;
    }
    // Dist flags... Creation...
    let (Some(flags), Some(creation)) = (as_u64(&options[0]), as_u32(&options[1])) else {
        return badarg_res;
    };
    if flags & node_tables::DFLAG_DIST_MANDATORY != node_tables::DFLAG_DIST_MANDATORY {
        return badarg_res;
    }
    // erts_find_or_insert_dist_entry
    let dep = {
        let mut tables = node_tables::lock();
        if node == crate::node_tables::this_node().0 {
            return badarg_res;
        }
        if node_tables::find_dist_entry(node).is_none() {
            let _ = tables.new_connection(node);
        }
        match node_tables::find_dist_entry(node) {
            Some(dep) => dep,
            None => return Ok(Term::atom(arinsal_term::atoms::SYSTEM_LIMIT)),
        }
    };
    let (res_tag, res) = match port_controller {
        None => {
            let Some(ctrlr) = Pid::from_term(args[1]) else {
                return badarg_res;
            };
            {
                let mut entry = dep.lock();
                if entry.pending_nodedown {
                    return suspend_nodeup(process, ctx, &mut entry, args);
                }
            }
            let scdc = SetupConnDistCtrl {
                dep,
                node: args[0],
                dflags: flags,
                creation,
                setup_pid: ctx.pid(),
            };
            if ctrlr == ctx.pid() {
                let res = setup_connection_distctrl(
                    process,
                    Some(crate::process::RpcArg::SetupConnDistCtrl(scdc)),
                    None,
                    None,
                );
                // BUMP_REDS(BIF_P, 5)
                bump_reds(process, 5);
                if res == Term::atom(arinsal_term::atoms::BADARG) {
                    return badarg_res;
                }
                (arinsal_term::atoms::OK, res)
            } else {
                let Some(res) = crate::process::erts_proc_sig_send_rpc_request(
                    process,
                    ctrlr,
                    true,
                    setup_connection_distctrl,
                    Some(crate::process::RpcArg::SetupConnDistCtrl(scdc)),
                ) else {
                    return badarg_res; // Was not able to send signal...
                };
                // Caller need to wait for dhandle in message
                (arinsal_term::atoms::MESSAGE, res)
            }
        }
        Some(port_id) => {
            let busy_limit = node_tables::lock().distribution_buffer_busy_limit;
            let mut entry = dep.lock();
            promote_pending(&mut entry);
            if entry.state != node_tables::ConnState::Pending {
                return badarg_res;
            }
            // Port DistCtrlr: a live inet port with ERL_DRV_FLAG_SOFT_BUSY.
            let owns_tcp_port = runtime
                .ports
                .lookup_raw(port_id, |handle| handle.tcp_driver_data().is_some())
                .unwrap_or(false);
            if !owns_tcp_port || entry.dist.is_some() {
                return badarg_res;
            }
            if entry.pending_nodedown {
                return suspend_nodeup(process, ctx, &mut entry, args);
            }
            // erts_prtsd_set(pp, ERTS_PRTSD_DIST_ENTRY, dep)
            runtime.ports.lookup_raw(port_id, |port| {
                port.set_dist_entry(Some(dep.clone()));
            });
            let conn_id = entry.connection_id;
            let entry_ref = entry.entry_ref;
            if !setup_connection_epiloge_rwunlock(
                process,
                entry,
                args[1],
                Some(port_id),
                args[0],
                flags,
                creation,
                ctx.pid(),
                busy_limit,
            )? {
                runtime.ports.lookup_raw(port_id, |port| {
                    port.set_dist_entry(None);
                });
                return badarg_res;
            }
            (
                arinsal_term::atoms::OK,
                crate::proc_create::raw::make_dhandle_term(process, conn_id, entry_ref),
            )
        }
    };
    tuple(process, vec![Term::atom(res_tag), res])
}

// Port of erts/emulator/beam/dist.c (erts_internal_create_dist_channel_3, suspend),
// OTP-29.1.1.
fn suspend_nodeup(
    process: &mut Process,
    ctx: &mut RunCtx<'_, Process>,
    entry: &mut node_tables::NodeEntry,
    args: &[Term],
) -> Result<Term, VmError> {
    debug_assert!(entry.suspended_nodeup.is_none());
    entry.suspended_nodeup = Some(ctx.erts_suspend());
    Err(crate::natives::bif::erts_bif_yield(
        process,
        crate::bif_table::bif_index("erts_internal", "create_dist_channel", 3),
        args,
    ))
}

/// `BUMP_REDS(p, gc)` (bif.h): charge `reds` to the running BIF's process.
fn bump_reds(process: &mut Process, reds: i32) {
    process.heap.abi.fcalls = process.heap.abi.fcalls.saturating_sub(reds).max(0);
}

/// An auto-connect entry may still be idle when the accept side commits: it becomes pending.
fn promote_pending(entry: &mut node_tables::NodeEntry) {
    if entry.state == node_tables::ConnState::Idle {
        entry.connection_id = (entry.connection_id + 1) & 0x00ff_ffff;
        entry.state = node_tables::ConnState::Pending;
        entry.mld = Some(node_tables::new_mld(&entry.name, entry.connection_id));
    }
}

/// Commit a pending connection to controller `ctrlr`: notify net_kernel, then connect the entry,
/// output what was queued while pending and send the nodeup messages. `false` when net_kernel is
/// gone. The entry lock is released.
// Port of erts/emulator/beam/dist.c:5385 (setup_connection_epiloge_rwunlock), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn setup_connection_epiloge_rwunlock(
    c_p: *mut Process,
    mut entry: parking_lot::MutexGuard<'_, node_tables::NodeEntry>,
    ctrlr: Term,
    port_id: Option<Term>,
    node: Term,
    flags: u64,
    creation: u32,
    setup_pid: Pid,
    busy_limit: u64,
) -> Result<bool, VmError> {
    let runtime = crate::proc_create::raw::process_runtime(c_p);
    // Notify net_kernel about the new dist controller...
    let Some(net_kernel) = runtime.reg.whereis_proc_str("net_kernel") else {
        return Ok(false);
    };
    notify_dist_ctrlr(c_p, net_kernel, ctrlr, node, setup_pid)?;
    entry.creation = creation;
    let visible = flags & 0x01 != 0; // DFLAG_PUBLISHED
    let owner = match port_id {
        Some(_) => setup_pid,
        None => Pid::from_term(ctrlr).ok_or_else(badarg)?,
    };
    let handle = port_id.map_or_else(
        || NEXT_HANDLE.fetch_add(1, Ordering::Relaxed),
        Term::tagged_word,
    );
    // erts_set_dist_entry_connected(dep, ctrlr, flags); create_cache with the atom cache flag.
    let mut state = DistState::new(handle, owner, flags);
    state.busy_limit = busy_limit;
    state.port_id = port_id;
    state.read = 0;
    entry.visible = visible;
    entry.connected = true;
    entry.state = node_tables::ConnState::Connected;
    let conn_id = entry.connection_id;
    let sysname = entry.name.clone();
    // The signals buffered while pending stay in the connection's output queue as encoded;
    // erts_encode_ext_dist_header_finalize transcodes them when they are output.
    let pending = std::mem::take(&mut entry.pending_out);
    let mut notify_proc = None;
    for signal in pending {
        let mut reds = 0;
        if let DistCmdKick::Notify(pid) = dsig_send_enqueue_locked(
            &mut state,
            &mut VecDeque::from([signal]),
            &mut reds,
            true,
            true,
        ) {
            notify_proc = Some(pid);
        }
    }
    entry.dist = Some(state);
    drop(entry);
    // `erts_schedule_dist_command(NULL, dep)` for a port with queued data.
    if let Some(port_id) = port_id {
        flush_port_output(runtime, port_id);
    }
    if let Some(handler) = notify_proc {
        // Port of erts/emulator/beam/dist.c:3191 (notify_dist_data), OTP-29.1.1.
        crate::proc_create::raw::with_proc_sched_data(c_p, |esdp| {
            arinsal_sched::erts_proc_lookup(esdp, handler, |rp| {
                let message = arinsal_sched::erts_alloc_message_term(Term::atom(
                    arinsal_term::atoms::DIST_DATA,
                ));
                let _ = arinsal_sched::erts_queue_system_message(esdp, rp.proc_ref(), message);
            });
        });
    }
    node_tables::inc_no_nodes();
    let nodeup_events =
        node_tables::NodeTables::nodes_monitor_events("nodeup", &sysname, conn_id, visible, None);
    send_nodes_monitor_events(runtime.scheduler()?, nodeup_events)?;
    Ok(true)
}

/// Make the calling process `c_p` the controller of the pending connection in `arg` and return
/// its dhandle, built on `c_p`'s heap for a direct call or in `*bpp` as an rpc request.
// Port of erts/emulator/beam/dist.c:5461 (setup_connection_distctrl), OTP-29.1.1.
fn setup_connection_distctrl(
    c_p: *mut Process,
    arg: Option<crate::process::RpcArg>,
    mut redsp: Option<&mut i32>,
    bpp: Option<&mut Option<arinsal_term::message::MessageHeapBlock>>,
) -> Term {
    let Some(crate::process::RpcArg::SetupConnDistCtrl(scdcp)) = arg else {
        unreachable!("setup_connection_distctrl carries ErtsSetupConnDistCtrl");
    };
    let badarg_res = Term::atom(arinsal_term::atoms::BADARG);
    if let Some(redsp) = redsp.as_deref_mut() {
        *redsp = 1;
    }
    let process = crate::proc_create::raw::bif_process_fields(c_p.cast());
    if process.proc_state().load(Ordering::Acquire) & arinsal_sched::psflg::EXITING != 0 {
        return badarg_res;
    }
    // The table lock comes before the entry lock.
    let busy_limit = node_tables::lock().distribution_buffer_busy_limit;
    let mut entry = scdcp.dep.lock();
    promote_pending(&mut entry);
    if entry.state != node_tables::ConnState::Pending {
        return badarg_res;
    }
    let conn_id = entry.connection_id;
    let entry_ref = entry.entry_ref;
    // is_not_nil(dep->cid)
    if entry.dist.is_some() {
        return badarg_res;
    }
    // ERTS_PROC_GET_DIST_ENTRY(c_p): net_kernel (erts_this_dist_entry) or a controller.
    if crate::proc_create::raw::has_process_dist_entry(c_p) {
        return badarg_res;
    }
    crate::proc_create::raw::set_process_dist_entry(c_p, Some(scdcp.dep.clone()));
    if let Some(redsp) = redsp {
        *redsp = 5;
    }
    let ctrlr = process
        .pid()
        .to_term()
        .expect("a process executing a distribution request has a representable pid");
    let connected = setup_connection_epiloge_rwunlock(
        c_p,
        entry,
        ctrlr,
        None,
        scdcp.node,
        scdcp.dflags,
        scdcp.creation,
        scdcp.setup_pid,
        busy_limit,
    );
    if !matches!(connected, Ok(true)) {
        crate::proc_create::raw::set_process_dist_entry(c_p, None);
        return badarg_res;
    }
    let Some(bpp) = bpp else {
        // called directly...
        return crate::proc_create::raw::make_dhandle_term(c_p, conn_id, entry_ref);
    };
    // *bpp = new_message_buffer(ERTS_DHANDLE_SIZE)
    let mut bp = arinsal_term::message::MessageHeapBlock::with_words(3 + 3);
    let reference = Term::local_ref(
        &mut bp,
        arinsal_sched::unique::ordinary_ref_words(entry_ref),
    );
    let dhandle = TermBuilder::new(&mut bp).tuple2(integer(u64::from(conn_id)), reference);
    *bpp = Some(bp);
    dhandle
}

fn notify_dist_ctrlr(
    c_p: *mut Process,
    net_kernel: Pid,
    ctrlr: Term,
    node: Term,
    setup_pid: Pid,
) -> Result<(), VmError> {
    // erts builds the notification for net_kernel (erts_alloc_message_heap(net_kernel)), not
    // on c_p's heap: this also runs as an rpc while c_p is dirty.
    let mut heap = arinsal_term::message::MessageHeapBlock::with_words(
        5 + arinsal_term::size_object(ctrlr) + arinsal_term::size_object(node),
    );
    let ctrlr = arinsal_term::copy_term_infallible(ctrlr, &mut heap);
    let node = arinsal_term::copy_term_infallible(node, &mut heap);
    let msg = TermBuilder::new(&mut heap)
        .tuple(&[
            Term::atom(arinsal_term::atoms::DIST_CTRLR),
            ctrlr,
            node,
            setup_pid.to_term().ok_or_else(badarg)?,
        ])
        .map_err(|_| badarg())?;
    crate::proc_create::raw::with_proc_sched_data(c_p, |esdp| {
        arinsal_sched::erts_send_message(
            esdp,
            Term::atom(arinsal_term::atoms::SYSTEM),
            net_kernel,
            Message::from_heap_block(msg, heap),
        )
    })
    .map_err(|error| VmError::Unsupported(format!("dist_ctrlr notify: {error}")))?;
    Ok(())
}

pub(crate) fn get_data(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    handle: Term,
) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_1): the buffer is finalized for
    // the connection's flags when taken (erts_encode_ext_dist_header_finalize); senders
    // suspended on the busy queue resume once it is below half the busy limit.
    // `initial_reds = ERTS_BIF_REDS_LEFT(BIF_P)`; the call returns with
    // `BIF_RET2(res, initial_reds - reds)`.
    let initial_reds = i64::from(process.heap.abi.fcalls);
    let mut reds = initial_reds;
    let bytes = with_dhandle(handle, ctx.pid(), true, |state| {
        let Some(mut packet) = state.output.pop_front() else {
            return Ok(None);
        };
        let obufsize = packet.size() as u64;
        let finalize = erts_encode_ext_dist_header_finalize(
            &mut packet,
            &mut state.outgoing_cache,
            state.flags,
            &mut reds,
        );
        if reds < 0 {
            // Finalize needs to be restarted: the buffer stays first in the queue.
            state.output.push_front(packet);
            return Ok(Some(None));
        }
        state.pending_bytes = state.pending_bytes.saturating_sub(obufsize);
        state.written = state.written.saturating_add(1);
        let resume = if state.busy && state.pending_bytes < state.busy_limit / 2 {
            state.busy = false;
            std::mem::take(&mut state.suspended)
        } else {
            Default::default()
        };
        Ok(Some(Some((
            packet,
            state.get_size,
            finalize,
            state.handle,
            resume,
        ))))
    })?;
    let Some(bytes) = bytes else {
        return Ok(Term::atom(arinsal_term::atoms::NONE));
    };
    let Some((packet, sized, finalize, conn_handle, resume)) = bytes else {
        // ERTS_BIF_YIELD1(BIF_TRAP_EXPORT(BIF_dist_ctrl_get_data_1), BIF_P, BIF_ARG_1).
        crate::bif_traps::vbump_all_reds(process);
        return Err(crate::natives::erl_bif_lists::bif_trap(
            crate::bif_table::trap_export(crate::bif_table::BIF_ERLANG_DIST_CTRL_GET_DATA_1),
            vec![handle],
        ));
    };
    let runtime = process.runtime;
    if let DistHeaderFinalize::SpawnNotSupported(ctl) = finalize {
        transcode_spawn_notsup(runtime, conn_handle, &ctl);
    }
    let resumed = resume_dist_senders(runtime, resume);
    reds -= resumed as i64 * ERTS_PORT_REDS_DIST_CMD_RESUMED;
    bump_reds(
        process,
        i32::try_from(initial_reds - reds).unwrap_or(i32::MAX),
    );
    let size = packet.size();
    // The buffer's I/O vector as a list of binaries referencing its Binaries
    // (erts_wrap_refc_bitstring), all in one HAlloc of `hsz` words; an empty buffer (a signal
    // transcoded into a tick) is the empty I/O vector.
    let elems = packet.into_iov();
    let mut hsz = (2 + ERL_REFC_BITS_SIZE) * elems.len();
    if sized {
        // 2-tuple; the size is a small.
        hsz += 3;
    }
    let mut hp = arinsal_term::HeapReservation::new(&mut process.heap, hsz);
    let mut builder = arinsal_term::TermBuilder::new(&mut hp);
    let mut parts = Vec::with_capacity(elems.len());
    for elem in elems {
        parts.push({
            let base = elem.bytes().as_ptr();
            let (bin, _, len) = elem.into_parts();
            builder.wrap_refc_bitstring(bin, base, 0, len * 8)
        });
    }
    let list = builder.list_from_slice(&parts).map_err(|_| badarg())?;
    if sized {
        let size = Term::small(size as i64).ok_or_else(badarg)?;
        builder.tuple(&[size, list]).map_err(|_| badarg())
    } else {
        Ok(list)
    }
}

/// Reductions per process resumed when a dist queue drains (dist.c).
const ERTS_PORT_REDS_DIST_CMD_RESUMED: i64 = 5;

/// `ERL_REFC_BITS_SIZE` (erl_bits.h): the heap words of a BinRef and its SubBits.
pub(crate) const ERL_REFC_BITS_SIZE: usize = 3 + 5;

pub(crate) fn put_data(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    handle: Term,
    data: Term,
) -> Result<Term, VmError> {
    let data = owned(data)?;
    let bytes = match &data {
        OwnedTerm::Binary(bytes) => bytes.clone(),
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => elems
            .iter()
            .map(|item| as_u32(item).filter(|byte| *byte <= 255).map(|v| v as u8))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(badarg)?,
        OwnedTerm::Nil => Vec::new(),
        _ => return Err(badarg()),
    };
    // Port of erts/emulator/beam/dist.c (dist_ctrl_put_data_2), OTP-29.1.1: an empty
    // binary is a tick; the rest goes to erts_net_message, whose header decode and fragment
    // reassembly are shared with the port controller.
    if bytes.is_empty() {
        return Ok(Term::atom(arinsal_term::atoms::OK));
    }
    let (connection_id, entry_ref) = parse_dhandle(handle)?;
    let dep = node_tables::lock()
        .dep_by_dhandle(connection_id, entry_ref)
        .ok_or_else(badarg)?;
    let (handle_id, packet) = {
        let mut entry = dep.lock();
        if entry.connection_id != connection_id || entry.state != node_tables::ConnState::Connected
        {
            return Err(badarg());
        }
        let node_tables::NodeEntry {
            dist, sequences, ..
        } = &mut *entry;
        let state = dist.as_mut().ok_or_else(badarg)?;
        if state.input_handler != ctx.pid() {
            return Err(badarg());
        }
        state.read = state.read.saturating_add(1);
        let packet = arinsal_etf::decode_dist_packet_indexed(
            &bytes,
            &mut state.incoming_cache,
            |name| {
                arinsal_term::global_atoms()
                    .intern(name)
                    .ok()
                    .map(|atom| atom.0)
            },
            |index| {
                arinsal_term::global_atoms()
                    .text(arinsal_term::Atom(index))
                    .map(str::to_owned)
            },
        )
        .ok()
        .map(|packet| reassemble_fragment(sequences, state.flags, packet, &dep, connection_id));
        (state.handle, packet)
    };
    let runtime = process.runtime;
    let packet = match packet {
        Some(Ok(Some(packet))) => packet,
        // A fragment of a signal still being reassembled.
        Some(Ok(None)) => return Ok(Term::atom(arinsal_term::atoms::OK)),
        // dist.c erts_net_message `data_error`: erts_kill_dist_connection.
        Some(Err(_)) | None => {
            let _ = kill_connection(runtime, &dep, connection_id);
            return Ok(Term::atom(arinsal_term::atoms::OK));
        }
    };
    // Decode failures are ignored here; erts_net_message takes the connection down.
    erts_net_message(runtime, handle_id, &dep, connection_id, packet);
    Ok(Term::atom(arinsal_term::atoms::OK))
}

/// The seq_trace token `term` of a `*_TT` control tuple (`None`: the operation has none,
/// `NIL`). A token that is not `[]` or a token tuple is an invalid control message. The
/// token stays in the decoded control message.
// Port of erts/emulator/beam/dist.c (erts_net_message, `token = tuple[N]` / `token = NIL`),
// OTP-29.1.1.
fn dist_token(term: Option<Term>) -> Result<Term, VmError> {
    match term {
        None => Ok(Term::NIL),
        Some(term) if term == Term::NIL || crate::seq_trace::is_token(term) => Ok(term),
        Some(_) => Err(badarg()),
    }
}

/// `is_external_pid(term)`: the stored external pid (`STORE_NC`).
// Port of erts/emulator/beam/erl_term.h (is_external_pid, external_pid_node), OTP-29.1.1.
pub(crate) fn ctl_external_pid(term: Term) -> Option<arinsal_term::Atom> {
    if term.is_pid() || term.classify() != arinsal_term::TermKind::Pid {
        return None;
    }
    match term.identity()? {
        arinsal_term::Identity::Pid { node, .. } => Some(node),
        _ => None,
    }
}

/// `is_internal_pid(term)`.
fn ctl_internal_pid(term: Term) -> Option<Pid> {
    Pid::from_term(term)
}

/// `is_pid(term)`.
pub(crate) fn ctl_is_pid(term: Term) -> bool {
    term.classify() == arinsal_term::TermKind::Pid
}

/// `is_ref(term)`.
fn ctl_is_ref(term: Term) -> bool {
    term.classify() == arinsal_term::TermKind::Ref
}

/// `is_internal_ref(term)`.
pub(crate) fn ctl_is_internal_ref(term: Term) -> bool {
    term.local_ref_numbers().is_some() || term.is_magic_ref()
}

/// `is_external(term) && external_dist_entry(term) == erts_this_dist_entry`: an external
/// pid, port or reference of an old incarnation of this node.
pub(crate) fn ctl_is_this_node(term: Term) -> bool {
    if term.is_pid() || term.is_port() || ctl_is_internal_ref(term) {
        return false;
    }
    let this = arinsal_term::this_node().0;
    matches!(
        term.identity(),
        Some(
            arinsal_term::Identity::Pid { node, .. }
                | arinsal_term::Identity::Port { node, .. }
                | arinsal_term::Identity::Ref { node, .. }
        ) if node == this
    )
}

/// `erts_get_pid_of_ref(to)` of an internal pid reference (an alias); other references name
/// no local process.
// Port of erts/emulator/beam/erl_bif_unique.h (erts_get_pid_of_ref), OTP-29.1.1.
fn ctl_alias_pid(term: Term) -> Option<Pid> {
    term.local_pid_ref_pid_data().map(Pid::from_data)
}

/// `term_to_Uint64(term, &value)`.
// Port of erts/emulator/beam/big.c (term_to_Uint64), OTP-29.1.1.
fn ctl_u64(term: Term) -> Option<u64> {
    arinsal_arith::big::to_u64(term)
}

/// The ALTACT flags byte: the least significant byte of a non-negative integer.
// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_ALTACT_SIG_SEND flags), OTP-29.1.1.
fn ctl_altact_flags(term: Term) -> Option<u64> {
    match term.as_small() {
        Some(value) => (value >= 0).then_some((value & 0xff) as u64),
        None => arinsal_term::raw::with_bignum_digits(term, |digits, negative| {
            (!negative).then(|| digits.first().copied().unwrap_or(0) & 0xff)
        })?,
    }
}

/// The `ErtsDistExternal` of a complete signal (`erts_prepare_dist_ext`): the bytes after the
/// distribution header, the atom translation table of the header, the connection it came in
/// on. The control message is decoded from it first, which moves `extp` to the payload.
// Port of erts/emulator/beam/external.c (erts_prepare_dist_ext), OTP-29.1.1.
fn dist_ext(
    packet: arinsal_etf::DistributionPacket,
    dep: &node_tables::DistEntry,
    connection_id: u32,
) -> ErtsDistExternal<&node_tables::DistEntry> {
    use crate::natives::external_dist::{ERTS_DIST_EXT_ATOM_TRANS_TAB, ERTS_DIST_EXT_DFLAG_HDR};
    let attab = match &packet.header {
        DistributionHeader::Start { translations, .. } => translations
            .atom_indices()
            .iter()
            .map(|index| arinsal_term::Atom(*index))
            .collect(),
        DistributionHeader::Continuation { .. } => Box::default(),
    };
    ErtsDistExternal {
        // `binp = NULL`: the bytes are the input buffer.
        data: ErtsDistExternalData::input(packet.payload.into_boxed_slice()),
        flags: ERTS_DIST_EXT_DFLAG_HDR | ERTS_DIST_EXT_ATOM_TRANS_TAB,
        connection_id,
        heap_size: -1,
        dep: Some(dep),
        attab,
        validation: None,
    }
}

/// `erts_net_message(prt, dep, conn_id, ...)`: one complete distribution signal from either
/// input path (the port controller or `erlang:dist_ctrl_put_data/2`). The control message is
/// decoded into a temporary heap; a message, an exit reason or a monitor-exit reason in the
/// payload is passed on still encoded (`ErtsDistExternal`) and decoded by the receiver. An
/// invalid signal takes the connection down (`invalid_message` / `decode_error` /
/// `data_error`: `erts_kill_dist_connection`).
// Port of erts/emulator/beam/dist.c (erts_net_message), OTP-29.1.1.
fn erts_net_message(
    runtime: &'static crate::process::Runtime,
    handle: u64,
    dep: &node_tables::DistEntry,
    connection_id: u32,
    packet: DistInput<'_>,
) {
    if net_message(runtime, handle, dep, packet).is_err() {
        let _ = kill_connection(runtime, dep, connection_id);
    }
}

/// The body of [`erts_net_message`]; an error is an invalid signal.
fn net_message(
    runtime: &'static crate::process::Runtime,
    handle: u64,
    dep: &node_tables::DistEntry,
    mut edep: DistInput<'_>,
) -> Result<(), VmError> {
    use crate::natives::external_dist::{erts_decode_dist_ext, erts_decode_dist_ext_size};
    let mut tmp_ctl;
    let arg = match &mut edep {
        DistInput::Stack(edep) => {
            let ctl_len = usize::try_from(erts_decode_dist_ext_size(None, edep, false))
                .map_err(|_| badarg())?;
            tmp_ctl = NodeFragment::new_message_buffer(ctl_len);
            let mut target = tmp_ctl.fragment_mut();
            let mut factory = arinsal_term::HeapReservation::new(&mut target, ctl_len);
            let arg = erts_decode_dist_ext(None, &mut factory, edep, false);
            edep.heap_size = -1;
            arg
        }
        DistInput::Fragmented { ctl_len, external } => {
            let arg = raw::decode_control(external, *ctl_len);
            external.heap_size = -1;
            arg
        }
    }
    .ok_or_else(badarg)?;
    let tuple = arinsal_term::raw::Tuple::try_from(arg).map_err(|_| badarg())?;
    // `tuple[1..=arity]`, `parts[0]` being `tuple[1]`.
    let parts: Vec<Term> = (0..tuple.arity()).filter_map(|i| tuple.get(i)).collect();
    let Some(op) = parts.first().and_then(|op| op.as_small()) else {
        return Err(badarg());
    };
    net_message_dispatch(runtime, handle, dep, op, &parts, edep)
}

/// The `switch (type)` of [`erts_net_message`] over the decoded control tuple `parts`
/// (`parts[i]` is erts' `tuple[i + 1]`).
// Port of erts/emulator/beam/dist.c (erts_net_message), OTP-29.1.1.
fn net_message_dispatch(
    runtime: &'static crate::process::Runtime,
    handle: u64,
    dep: &node_tables::DistEntry,
    op: i64,
    parts: &[Term],
    edep: DistInput<'_>,
) -> Result<(), VmError> {
    const FLG_PRIO: u64 = 1 << 0;
    const FLG_TOKEN: u64 = 1 << 1;
    const FLG_ALIAS: u64 = 1 << 2;
    const FLG_NAME: u64 = 1 << 3;
    const FLG_EXIT: u64 = 1 << 4;
    let arity = parts.len();
    // `is_external_pid(from) && dep == external_pid_dist_entry(from)`.
    let dep_pid = |term: Term| ctl_external_pid(term).filter(|sysname| *sysname == dep.sysname);
    let sched = runtime.scheduler()?;
    match op {
        // DOP_LINK {1, From, To}
        1 => {
            if arity != 3 {
                return Err(badarg());
            }
            let (from, to) = (parts[1], parts[2]);
            dep_pid(from).ok_or_else(badarg)?;
            if ctl_external_pid(to).is_some() && !ctl_is_this_node(to) {
                return Err(badarg());
            }
            elink::incoming_link(runtime, handle, from, to)?;
        }
        // DOP_UNLINK: the new link protocol is mandatory as of OTP 26.
        4 => return Err(badarg()),
        // DOP_GROUP_LEADER {7, Leader, Member}.
        // Port of erts/emulator/beam/dist.c:2872 (erts_net_message), OTP-29.1.1.
        7 => {
            if arity != 3 || !ctl_is_pid(parts[1]) || !ctl_is_pid(parts[2]) {
                return Err(badarg());
            }
            if let Some(to) = ctl_internal_pid(parts[2]) {
                let (node, _) =
                    arinsal_sched::erts_sig_group_leader(parts[1], Term::NIL, Term::NIL);
                sched.proc_queue_signal(Term::NIL, to, node);
            }
        }
        // DOP_UNLINK_ID {35, Id, From, To}, DOP_UNLINK_ID_ACK {36, Id, From, To}
        35 | 36 => {
            if arity != 4 {
                return Err(badarg());
            }
            let id = ctl_u64(parts[1]).ok_or_else(badarg)?;
            if op == 35 && id == 0 {
                return Err(badarg());
            }
            dep_pid(parts[2]).ok_or_else(badarg)?;
            // erts tests `erts_this_dist_entry == external_pid_dist_entry(from)` here, which
            // never holds for a pid of `dep`; an external `to` is an invalid message.
            let to = ctl_internal_pid(parts[3]).ok_or_else(badarg)?;
            elink::incoming_unlink(runtime, handle, id, parts[2], to, op == 36)?;
        }
        // DOP_MONITOR_P {19, Watcher, Watched, Ref}, DOP_DEMONITOR_P {20, ..}
        19 | 20 => {
            if arity != 4 {
                return Err(badarg());
            }
            let (watcher, watched, reference) = (parts[1], parts[2], parts[3]);
            if op == 19 {
                dep_pid(watcher).ok_or_else(badarg)?;
                if !ctl_is_ref(reference) {
                    return Err(badarg());
                }
                emon::incoming_monitor(runtime, handle, watcher, watched, reference)?;
            } else {
                if !ctl_is_ref(reference) {
                    return Err(badarg());
                }
                dep_pid(watcher).ok_or_else(badarg)?;
                emon::incoming_demonitor(runtime, handle, watcher, watched, reference)?;
            }
        }
        // DOP_REG_SEND {6, From, '', ToName}, DOP_REG_SEND_TT {16, From, '', ToName, Token}
        6 | 16 => {
            if (op == 16 && arity != 5) || (op == 6 && arity != 4) {
                return Err(badarg());
            }
            let (from, to) = (parts[1], parts[3]);
            if !ctl_is_pid(from) {
                return Err(badarg());
            }
            let name = to.as_atom().ok_or_else(badarg)?;
            if let Some(rp) = runtime.reg.whereis_proc(name) {
                let token = dist_token((op == 16).then(|| parts[4]))?;
                crate::process::erts_queue_dist_message(sched, rp, edep, token, from);
            }
        }
        // DOP_SEND {2, '', To}, DOP_SEND_SENDER {22, From, To}, DOP_SEND_TT {12, '', To, Token},
        // DOP_SEND_SENDER_TT {23, From, To, Token}
        2 | 22 | 12 | 23 => {
            let tt = matches!(op, 12 | 23);
            if arity != if tt { 4 } else { 3 } {
                return Err(badarg());
            }
            let token = dist_token(tt.then(|| parts[3]))?;
            let to = parts[2];
            if !ctl_is_pid(to) {
                return Err(badarg());
            }
            // `erts_proc_lookup(to)`: an external pid names no local process.
            if let Some(rp) = ctl_internal_pid(to) {
                crate::process::erts_queue_dist_message(sched, rp, edep, token, parts[1]);
            }
        }
        // DOP_ALIAS_SEND {33, From, Alias}, DOP_ALIAS_SEND_TT {34, From, Alias, Token}
        33 | 34 => {
            if arity != if op == 34 { 4 } else { 3 } {
                return Err(badarg());
            }
            let token = dist_token((op == 34).then(|| parts[3]))?;
            let to = parts[2];
            if !ctl_is_ref(to) {
                return Err(badarg());
            }
            erts_proc_sig_send_dist_altact_msg(sched, parts[1], to, edep, token, false)?;
        }
        // DOP_ALTACT_SIG_SEND {37, Flags, SenderPid, To} | {37, Flags, SenderPid, To, Token}
        37 => {
            if arity < 4 {
                return Err(badarg());
            }
            let flags = ctl_altact_flags(parts[1]).ok_or_else(badarg)?;
            let from = parts[2];
            if !ctl_is_pid(from) {
                return Err(badarg());
            }
            let mut to = parts[3];
            let token = if flags & FLG_TOKEN == 0 {
                Term::NIL
            } else if arity < 5 {
                return Err(badarg());
            } else {
                dist_token(Some(parts[4]))?
            };
            if flags & FLG_ALIAS != 0 {
                if !ctl_is_ref(to) || flags & FLG_NAME != 0 {
                    return Err(badarg());
                }
            } else if flags & FLG_NAME != 0 {
                let name = to.as_atom().ok_or_else(badarg)?;
                match runtime.reg.whereis_proc(name) {
                    Some(pid) => to = Term::from(pid),
                    // No such process registered; drop message.
                    None => return Ok(()),
                }
            } else if !ctl_is_pid(to) {
                return Err(badarg());
            }
            let prio = flags & FLG_PRIO != 0;
            if flags & FLG_EXIT != 0 {
                // erts_proc_sig_send_dist_exit(dep, from, to, edep, ede_hfrag, THE_NON_VALUE,
                // token, prio).
                erts_proc_sig_send_dist_exit(sched, from, to, edep, token, prio);
            } else {
                erts_proc_sig_send_dist_altact_msg(sched, from, to, edep, token, prio)?;
            }
        }
        // DOP_MONITOR_P_EXIT {21, Watched, Watcher, Ref, Reason},
        // DOP_PAYLOAD_MONITOR_P_EXIT {28, Watched, Watcher, Ref}:
        // erts_proc_sig_send_dist_monitor_down.
        21 | 28 => {
            if arity != if op == 28 { 4 } else { 5 } {
                return Err(badarg());
            }
            let (watched, watcher, reference) = (parts[1], parts[2], parts[3]);
            if !ctl_is_ref(reference) {
                return Err(badarg());
            }
            let watched_pid = ctl_external_pid(watched);
            if watched_pid.is_none() && watched.as_atom().is_none() {
                return Err(badarg());
            }
            let Some(watcher) = ctl_internal_pid(watcher) else {
                if ctl_external_pid(watcher).is_some() && ctl_is_this_node(watcher) {
                    // Monitored process not alive.
                    return Ok(());
                }
                return Err(badarg());
            };
            // erts_proc_sig_send_dist_monitor_down(dep, ref, watched, watcher, edep, hfrag,
            // reason): `{Name, Node}` for a name, then send_gen_exit_signal with
            // ERTS_SIG_Q_OP_MONITOR_DOWN; the watcher finds the origin half by reference.
            let node = Term::atom(dep.sysname);
            let mut heap = [0; 3];
            let monitored = if watched.as_atom().is_some() {
                arinsal_term::tuple2_at(heap.as_mut_ptr(), watched, node)
            } else {
                watched
            };
            let (reason, dist_ext) = if op == 21 {
                (parts[4], None)
            } else {
                (Term::NON_VALUE, Some(edep))
            };
            let signal = Message::gen_exit_signal(
                arinsal_term::message::sigtag::OP_MONITOR_DOWN,
                node,
                monitored,
                Term::atom(arinsal_term::atoms::PROCESS),
                false,
                reference,
                reason,
                dist_ext,
                Term::NIL,
                false,
                None,
                false,
            );
            // A dead watcher drops it ("Process not alive").
            sched.proc_queue_signal(watched, watcher, signal);
        }
        // DOP_EXIT {3, From, To, Reason}, DOP_EXIT_TT {13, From, To, Token, Reason},
        // DOP_PAYLOAD_EXIT {24, From, To}, DOP_PAYLOAD_EXIT_TT {25, From, To, Token}:
        // erts_proc_sig_send_dist_link_exit.
        3 | 13 | 24 | 25 => {
            let expected = match op {
                3 => 4,
                13 => 5,
                24 => 3,
                _ => 4,
            };
            if arity != expected {
                return Err(badarg());
            }
            let token = dist_token(matches!(op, 13 | 25).then(|| parts[3]))?;
            dep_pid(parts[1]).ok_or_else(badarg)?;
            let to = ctl_internal_pid(parts[2]).ok_or_else(badarg)?;
            // erts_proc_sig_send_dist_link_exit(dep, from, to, edep, hfrag, reason, token).
            let sysname = dep.sysname;
            let (reason, dist_ext) = dist_exit_reason(op < 24, parts, edep);
            elink::send_dist_exit(
                sched,
                sysname,
                parts[1],
                to.into(),
                to,
                true,
                reason,
                dist_ext,
                token,
                false,
            );
        }
        // DOP_EXIT2 {8, ..}, DOP_EXIT2_TT {18, ..}, DOP_PAYLOAD_EXIT2 {26, ..},
        // DOP_PAYLOAD_EXIT2_TT {27, ..}: erts_proc_sig_send_dist_exit.
        8 | 18 | 26 | 27 => {
            let expected = match op {
                8 => 4,
                18 => 5,
                26 => 3,
                _ => 4,
            };
            if arity != expected {
                return Err(badarg());
            }
            let token = dist_token(matches!(op, 18 | 27).then(|| parts[3]))?;
            let from = parts[1];
            dep_pid(from).ok_or_else(badarg)?;
            let to = parts[2];
            let Some(to) = ctl_internal_pid(to) else {
                if ctl_external_pid(to).is_some() && ctl_is_this_node(to) {
                    // Old incarnation of this node.
                    return Ok(());
                }
                return Err(badarg());
            };
            // erts_proc_sig_send_dist_exit(dep, from, to, edep, hfrag, reason, token, 0).
            let sysname = dep.sysname;
            let (reason, dist_ext) = dist_exit_reason(op < 24, parts, edep);
            elink::send_dist_exit(
                sched,
                sysname,
                from,
                to.into(),
                to,
                false,
                reason,
                dist_ext,
                token,
                false,
            );
        }
        // DOP_SPAWN_REQUEST {29, ReqId, From, GroupLeader, {M,F,Arity}, Opts},
        // DOP_SPAWN_REQUEST_TT {30, .., Token} (token dropped, DIST-TOKEN-1); the argument
        // list in the payload.
        29 | 30 => {
            if arity != if op == 30 { 7 } else { 6 } {
                return Err(badarg());
            }
            handle_spawn_request(runtime, handle, parts, edep)?;
        }
        // DOP_SPAWN_REPLY {31, ReqId, To, Flags, Result}, DOP_SPAWN_REPLY_TT {32, .., Token}.
        31 | 32 => {
            if arity != if op == 32 { 6 } else { 5 } {
                return Err(badarg());
            }
            let token = dist_token(parts.get(5).copied())?;
            dist_spawn_reply(runtime, handle, parts, token)?;
        }
        _ => return Err(badarg()),
    }
    Ok(())
}

/// The reason of a `DOP_EXIT*` / `DOP_EXIT2*` signal: the last control element, copied into
/// the signal (`reason = tuple[N]`, `edep = NULL`), or the payload still encoded for the
/// `DOP_PAYLOAD_*` variants (`THE_NON_VALUE` and `edep`).
// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_EXIT* and DOP_EXIT2*), OTP-29.1.1.
fn dist_exit_reason<'dep>(
    in_control: bool,
    parts: &[Term],
    edep: DistInput<'dep>,
) -> (Term, Option<DistInput<'dep>>) {
    if in_control {
        (parts[parts.len() - 1], None)
    } else {
        (Term::NON_VALUE, Some(edep))
    }
}

/// `erts_proc_sig_send_dist_altact_msg(from, to, edep, hfrag, token, prio)`: a message to a
/// pid or an alias, its payload still encoded. A target that names no local process drops it.
/// A fragmented message becomes an `ERTS_SIG_Q_TYPE_DIST_FRAG` signal with the sender (with
/// priority), the alias and the token words in its fragment and the control buffer as
/// `hfrag.next`; an unfragmented one an `ERTS_SIG_Q_TYPE_DIST` combined block that also holds
/// the copies of those terms and the dist ext.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_altact_msg),
// OTP-29.1.1.
fn erts_proc_sig_send_dist_altact_msg(
    sched: &arinsal_sched::Scheduler<Process>,
    from: Term,
    to: Term,
    edep: DistInput<'_>,
    token: Term,
    prio: bool,
) -> Result<(), VmError> {
    use arinsal_term::message::sigtag;
    let mut extra = 0;
    if prio {
        extra |= sigtag::ALTACT_PRIO;
    }
    let (pid, has_alias) = if ctl_is_ref(to) {
        extra |= sigtag::ALTACT_ALIAS;
        (ctl_alias_pid(to), true)
    } else {
        (ctl_internal_pid(to), false)
    };
    let Some(pid) = pid else {
        return Ok(());
    };
    let has_token = token != Term::NIL;
    if has_token {
        extra |= sigtag::ALTACT_TOKEN;
    }
    let mut words = [Term::NIL; 3];
    let mut extra_hsz = 0;
    for word in [prio.then_some(from), has_alias.then_some(to)]
        .into_iter()
        .chain([has_token.then_some(token)])
        .flatten()
    {
        words[extra_hsz] = word;
        extra_hsz += 1;
    }
    let node = Term::atom(edep.dist_entry().sysname);
    let signal = match edep {
        // Fragmented message: `from`, `to` and the token live in its control fragment.
        DistInput::Fragmented { external, .. } => {
            crate::process::MessageNode::new_dist_altact_frag(
                sigtag::make_tag(sigtag::OP_ALTACT_MSG, sigtag::TYPE_DIST_FRAG, extra),
                node,
                &words[..extra_hsz],
                external,
            )
        }
        DistInput::Stack(mut edep) => crate::process::MessageNode::new_dist_altact(
            sigtag::make_tag(sigtag::OP_ALTACT_MSG, sigtag::TYPE_DIST, extra),
            node,
            &words[..extra_hsz],
            crate::natives::external_dist::erts_make_dist_ext_copy(&mut edep),
        ),
    };
    let _ = sched.signal_ordered_node(from, pid, signal);
    Ok(())
}

/// `erts_proc_sig_send_dist_exit(dep, from, to, edep, hfrag, THE_NON_VALUE, token, prio)` of a
/// `DOP_ALTACT_SIG_SEND` with `ERTS_DOP_ALTACT_SIG_FLG_EXIT`: `to` is a pid or an alias; a
/// target that names no local process drops it.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_exit), OTP-29.1.1.
fn erts_proc_sig_send_dist_exit(
    sched: &arinsal_sched::Scheduler<Process>,
    from: Term,
    to: Term,
    edep: DistInput<'_>,
    token: Term,
    prio: bool,
) {
    let pid = if ctl_is_ref(to) {
        ctl_alias_pid(to)
    } else {
        ctl_internal_pid(to)
    };
    let Some(pid) = pid else {
        return;
    };
    elink::send_dist_exit(
        sched,
        edep.dist_entry().sysname,
        from,
        to,
        pid,
        false,
        Term::NON_VALUE,
        Some(edep),
        token,
        prio,
    );
}

/// The key of a reference with numbers `ids` (in ETF order).
/// The outcome of [`dsig_prepare`] (`ERTS_DSIG_PREP_*`).
pub(crate) enum DsigPrepare {
    /// `ERTS_DSIG_PREP_NOT_ALIVE`: this node is not distributed, or the auto-connect failed.
    NotAlive,
    /// `ERTS_DSIG_PREP_NOT_CONNECTED`: the connection is going down.
    NotConnected,
    /// `ERTS_DSIG_PREP_WOULD_SUSPEND`: a busy entry and a caller that cannot suspend.
    WouldSuspend,
    /// `ERTS_DSIG_PREP_PENDING` or `ERTS_DSIG_PREP_CONNECTED`: connection `connection_id`
    /// with its `dep->mld`.
    Connected {
        connection_id: u32,
        mld: std::sync::Arc<crate::monitor_link::MonLnkDist>,
        connected: bool,
        dflags: u64,
    },
}

/// Port of erts/emulator/beam/dist.c (erts_dsig_prepare with `connect`), OTP-29.1.1: the
/// state of the connection at `dep`, set up with `erts_auto_connect` when idle. A signal
/// prepared here goes out with [`queue_outgoing_on`], which drops it when the connection is
/// no longer `connection_id`, as `erts_dsig_send` does.
pub(crate) fn dsig_prepare(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    connect: bool,
    suspend: bool,
) -> Result<DsigPrepare, VmError> {
    let entry = match dsig_prepare_locked(process, ctx, dep, connect, suspend)? {
        Ok(entry) => entry,
        Err(result) => return Ok(result),
    };
    Ok(match entry.mld.clone() {
        Some(mld) => DsigPrepare::Connected {
            connection_id: entry.connection_id,
            mld,
            connected: entry.state == node_tables::ConnState::Connected,
            dflags: entry.dflags(),
        },
        None => DsigPrepare::NotConnected,
    })
}

/// `erts_dsig_prepare` with `ERTS_DSP_RLOCK`: the success result keeps the entry locked.
// Port of erts/emulator/beam/dist.c (erts_dsig_prepare), OTP-29.1.1.
pub(crate) fn dsig_prepare_locked<'d>(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &'d node_tables::DistEntryRef,
    connect: bool,
    suspend: bool,
) -> Result<Result<parking_lot::MutexGuard<'d, node_tables::NodeEntry>, DsigPrepare>, VmError> {
    if !node_tables::is_alive() {
        return Ok(Err(DsigPrepare::NotAlive));
    }
    loop {
        use node_tables::ConnState::{Connected, Exiting, Idle, Pending};
        let mut entry = dep.lock();
        match entry.state {
            Connected | Pending => {
                if !suspend && entry.dist.as_ref().is_some_and(|state| state.busy) {
                    return Ok(Err(DsigPrepare::WouldSuspend));
                }
                return Ok(Ok(entry));
            }
            Exiting => return Ok(Err(DsigPrepare::NotConnected)),
            Idle if !connect => return Ok(Err(DsigPrepare::NotConnected)),
            Idle => entry.set_pending(),
        };
        let (conn_id, entry_ref) = (entry.connection_id, entry.entry_ref);
        drop(entry);
        if !notify_auto_connect(process, ctx, dep, conn_id, entry_ref)? {
            return Ok(Err(DsigPrepare::NotAlive));
        }
    }
}

/// Send a control tuple without a payload or continuation.
// Port of erts/emulator/beam/dist.c (dsig_send_ctl), OTP-29.1.1.
fn dsig_send_ctl(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    connection_id: u32,
    control: Term,
) -> Result<DsigSend, VmError> {
    match queue_outgoing_with_options(process, ctx, dep, connection_id, control, None, true, false)?
    {
        DistSendResult::Queued | DistSendResult::NotConnected => Ok(DsigSend::Ok),
        DistSendResult::Yield => Ok(DsigSend::Yield),
        result => unreachable!("invalid dsig_send_ctl result: {result:?}"),
    }
}

/// Send the control-only group leader signal on the prepared connection.
// Port of erts/emulator/beam/dist.c:1832 (erts_dsig_send_group_leader), OTP-29.1.1.
pub(crate) fn dsig_send_group_leader(
    process: &mut Process,
    ctx: &mut RunCtx<'_, Process>,
    dep: &node_tables::DistEntryRef,
    connection_id: u32,
    leader: Term,
    remote: Term,
) -> Result<DistSendResult, VmError> {
    let mut ctl = CtlHeap::new();
    let control = ctl.control(7, &[leader, remote])?;
    queue_outgoing_with_options(process, ctx, dep, connection_id, control, None, true, false)
}

#[derive(Debug)]
pub(crate) enum DistSendResult {
    Queued,
    Yield,
    NotConnected,
    WouldSuspend,
    /// `ERTS_DSIG_SEND_TOO_LRG`: the message exceeded the distribution encoding limit.
    TooLarge,
    /// `ERTS_DSIG_SEND_CONTINUE`: the context holds the fragments still to send.
    Continue(DsigSendContext),
}

// Port of erts/emulator/beam/dist.c (erts_dsig_send), OTP-29.1.1: `ctx->reds` starts at
// `ERTS_BIF_REDS_LEFT(c_p) * TERM_TO_BINARY_LOOP_FACTOR` (erts_dsig_prepare) and what the
// send used is bumped on the sender at `done`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn queue_outgoing_with_options(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    conn_id: u32,
    control: Term,
    message: Option<Term>,
    suspend: bool,
    trap: bool,
) -> Result<DistSendResult, VmError> {
    let initial_reds = dsig_initial_reds(process);
    let mut reds = initial_reds;
    let result = erts_dsig_send_init(
        process, ctx, dep, conn_id, control, message, suspend, trap, &mut reds,
    );
    dsig_bump_reds(process, initial_reds, reds);
    result
}

/// `erts_dsig_send` of a context `erts_dsig_prepare` made with the sending process, from
/// `ERTS_DSIG_SEND_PHASE_INIT`, on the caller's `ctx->reds` (`reds`, loop units). The caller
/// bumps the reductions used (`done: BUMP_REDS(ctx->c_p, ...)`).
// Port of erts/emulator/beam/dist.c:3339-3790 (erts_dsig_send), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn erts_dsig_send_init(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    conn_id: u32,
    control: Term,
    message: Option<Term>,
    suspend: bool,
    trap: bool,
    reds: &mut i64,
) -> Result<DistSendResult, VmError> {
    let mut entry = dep.lock();
    if entry.connection_id != conn_id
        || !matches!(
            entry.state,
            node_tables::ConnState::Connected | node_tables::ConnState::Pending
        )
    {
        return Ok(DistSendResult::NotConnected);
    }

    if entry.connected
        && let Some(state) = entry.dist.as_mut().filter(|state| state.handle != 0)
    {
        // Port of erts/emulator/beam/dist.c:3280, OTP-29.1.1.
        if !suspend && state.busy {
            return Ok(DistSendResult::WouldSuspend);
        }
        // erts_dsig_send with `ctx->no_trap = !trap` and `ctx->no_suspend = !suspend`, for a
        // port or a process controller alike: the encode phases run on the sender's
        // reductions and a trapping send continues in dsend_continue_trap/1.
        let mut encode = DsigEncode::new(control, message, state.flags, dsig_from(Some(ctx.pid())));
        let res = encode.step(Some(&state.acmp), reds, !trap);
        let mut send_ctx = DsigSendContext {
            dep: dep.clone(),
            connection_id: conn_id,
            encode: None,
            fragments: VecDeque::new(),
            no_suspend: !suspend,
            no_trap: !trap,
            return_term: Term::NIL,
        };
        match res.map_err(|_| badarg())? {
            DsigEncodeResult::TooLarge => return Ok(DistSendResult::TooLarge),
            DsigEncodeResult::Continue => {
                // erts_dsend_export_trap_context.
                encode.export(Some(&state.acmp));
                send_ctx.encode = Some(Box::new(encode));
                return Ok(DistSendResult::Continue(send_ctx));
            }
            DsigEncodeResult::Send => send_ctx.fragments = encode.take_obufs().into(),
        }
        drop(entry);
        return Ok(match dsig_send(process, &mut send_ctx, ctx.pid(), reds) {
            DsigSend::Continue => DistSendResult::Continue(send_ctx),
            DsigSend::Ok => DistSendResult::Queued,
            DsigSend::Yield => DistSendResult::Yield,
        });
    }

    // Pending (or Connected without a controller yet): encoded with DFLAG_PENDING_CONNECT
    // and buffered until the channel is up.
    let signal = node_tables::encode_pending(control, message, dsig_from(Some(ctx.pid())))
        .map_err(|_| badarg())?;
    entry.pending_out.push_back(signal);
    Ok(DistSendResult::Queued)
}

/// The deferred exit state of `ErtsProcExitContext` that the dist exit handlers write:
/// `dist_state` (the magic reference of a send that continues in `ERTS_CONTINUE_EXIT_DIST_SEND`,
/// or NIL) and `yield`.
// Port of erts/emulator/beam/erl_process.h (ErtsProcExitContext: dist_state, yield), OTP-29.1.1.
pub(crate) struct ProcExitDistYield<'a> {
    pub(crate) dist_state: &'a mut Term,
    pub(crate) yield_: &'a mut bool,
}

/// The `switch (code)` after `erts_dsig_send_exit_tt` / `erts_dsig_send_m_exit` in the dist
/// exit handlers: a yield or a continuation forces the exit to yield (`reds_consumed = reds`),
/// a continuation keeps its context in `dist_state`, a too large signal kills the connection.
// Port of erts/emulator/beam/erl_process.c:13606-13627 and 14040-14059
// (erts_proc_exit_handle_dist_monitor, erts_proc_exit_handle_dist_link), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(crate) fn proc_exit_dist_send(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    connection_id: u32,
    control: Term,
    message: Option<Term>,
    reds: i32,
    pectxt: &mut ProcExitDistYield<'_>,
) -> i32 {
    let runtime = process.runtime;
    match dsig_send_exit_from_proc(process, ctx, dep, connection_id, control, message, reds) {
        Ok((DistSendResult::Queued | DistSendResult::NotConnected, consumed)) => consumed,
        Ok((DistSendResult::Yield, _)) => {
            *pectxt.yield_ = true;
            reds
        }
        Ok((DistSendResult::WouldSuspend, _)) => {
            unreachable!("an exit signal is prepared with no_suspend = 0")
        }
        Ok((DistSendResult::Continue(send), _)) => {
            *pectxt.dist_state = erts_dsend_export_trap_context(process, send);
            *pectxt.yield_ = true;
            reds
        }
        // ERTS_DSIG_SEND_TOO_LRG; the encoder's only failure on a heap term is the size limit.
        Ok((DistSendResult::TooLarge, _)) | Err(_) => {
            let _ = kill_connection(runtime, dep, connection_id);
            reds
        }
    }
}

/// `erts_dsig_send` of an exit signal from the exit continuation of the exiting process
/// (erts_proc_exit_handle_dist_link / erts_proc_exit_handle_dist_monitor): `ctx.reds =
/// reds * TERM_TO_BINARY_LOOP_FACTOR`, the reductions used are bumped on the process, and
/// the result comes with `reds_consumed = reds - ctx.reds / TERM_TO_BINARY_LOOP_FACTOR`.
// Port of erts/emulator/beam/erl_process.c:13581-13628 and 14018-14058
// (erts_proc_exit_handle_dist_monitor, erts_proc_exit_handle_dist_link), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dsig_send_exit_from_proc(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    connection_id: u32,
    control: Term,
    message: Option<Term>,
    reds: i32,
) -> Result<(DistSendResult, i32), VmError> {
    let initial_reds = i64::from(reds) * DSIG_LOOP_FACTOR;
    let mut ctx_reds = initial_reds;
    let result = erts_dsig_send_init(
        process,
        ctx,
        dep,
        connection_id,
        control,
        message,
        true,
        true,
        &mut ctx_reds,
    );
    dsig_bump_reds(process, initial_reds, ctx_reds);
    let consumed = i64::from(reds) - ctx_reds / DSIG_LOOP_FACTOR;
    Ok((result?, consumed.clamp(0, i64::from(i32::MAX)) as i32))
}

/// Port of erts/emulator/beam/dist.c:5713 (erts_auto_connect), OTP-29.1.1. Without a
/// `net_kernel` the pending connection is aborted (dist.c abort_pending_connection, with
/// schedule_con_monitor_link_seq_cleanup of its `mld`) and the result is `false`.
fn notify_auto_connect(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntry,
    conn_id: u32,
    entry_ref: u64,
) -> Result<bool, VmError> {
    let runtime = process.runtime;
    let Some(net_kernel) = runtime.reg.whereis_proc_str("net_kernel") else {
        let node = global_atoms().text(dep.sysname).ok_or_else(badarg)?;
        abort_pending_connection_locally(runtime, node, conn_id, entry_ref)?;
        return Ok(false);
    };
    // {auto_connect, Node, DHandle} with the erts_build_dhandle {ConnId, Ref} handle.
    let mut heap = arinsal_term::VecHeap::with_initial_chunk_words(16);
    let conn = Term::small(i64::from(conn_id)).ok_or_else(badarg)?;
    let mut builder = TermBuilder::new(&mut heap);
    let dref = builder.local_ref(arinsal_sched::unique::ordinary_ref_words(entry_ref));
    let dhandle = builder.tuple(&[conn, dref]).map_err(|_| badarg())?;
    let msg = builder
        .tuple(&[atom_term("auto_connect")?, Term::atom(dep.sysname), dhandle])
        .map_err(|_| badarg())?;
    ctx.send(net_kernel, Message::copy_from(msg)?)
        .map_err(|error| VmError::Unsupported(format!("auto_connect notify: {error}")))?;
    Ok(true)
}

/// Abort a pending connection and release its links, monitors and spawn requests.
// Port of erts/emulator/beam/dist.c:5681 (abort_pending_connection), OTP-29.1.1.
fn abort_pending_connection_locally(
    runtime: &'static crate::process::Runtime,
    node: &str,
    conn_id: u32,
    entry_ref: u64,
) -> Result<Option<bool>, VmError> {
    let Some((result, mld)) = node_tables::abort_pending(node, conn_id, entry_ref) else {
        return Ok(None);
    };
    schedule_con_monitor_link_seq_cleanup(runtime, mld, raw::DistSeqTree::default(), None)?;
    Ok(Some(result))
}

/// `net_kernel` exited: kill every distribution controller port, abort the pending
/// connections and drop net_kernel's own `no_nodes` count; the node goes not-alive once the
/// last controller is gone.
// Port of erts/emulator/beam/dist.c:922 (erts_do_net_exits, `dep == erts_this_dist_entry`
// branch and the final dec_no_nodes), OTP-29.1.1.
pub(crate) fn net_kernel_exited(
    process: &mut Process,
    runtime: &'static crate::process::Runtime,
    reason: Term,
) -> Result<(), VmError> {
    let no_network = global_atoms().intern("no_network").ok();
    let nd_reason = if reason.as_atom().is_some() && reason.as_atom() == no_network {
        "no_network"
    } else {
        "net_kernel_terminated"
    };
    // The controllers of the visible and hidden (connected or exiting) entries.
    let (dist_ctrl, pending) = {
        let mut dist_ctrl = Vec::new();
        let mut pending = Vec::new();
        for (_, dep) in node_tables::dist_entries() {
            let entry = dep.lock();
            if entry.state == node_tables::ConnState::Pending {
                pending.push((entry.name.clone(), entry.connection_id, entry.entry_ref));
            } else if entry.connected
                && let Some(state) = entry.dist.as_ref()
            {
                dist_ctrl.push((state.port_id, state.owner));
            }
        }
        (dist_ctrl, pending)
    };
    let reason_term = Term::atom(global_atoms().intern(nd_reason).map_err(|_| badarg())?);
    for cid in dist_ctrl {
        match cid {
            (None, pid) => schedule_kill_dist_ctrl_proc(runtime, pid)?,
            (Some(port), _) => crate::port::exit_port(process, port, reason_term)?,
        }
    }
    for (name, conn_id, entry_ref) in pending {
        abort_pending_connection_locally(runtime, &name, conn_id, entry_ref)?;
    }
    node_tables::set_nodedown_reason(nd_reason);
    node_tables::dec_no_nodes(runtime);
    Ok(())
}

/// Ingest one length-delimited distribution packet from a DistCtrlr inet port.
///
/// Port of erts/emulator/beam/dist.c:2017 (erts_net_message), OTP-29.1.1.
pub(crate) fn ingest_port_data(
    runtime: &'static crate::process::Runtime,
    dep: &node_tables::DistEntry,
    port_id: Term,
    bytes: &[u8],
) -> Result<(), VmError> {
    // A zero-length body is a distribution tick (packet header length 0).
    if bytes.is_empty() {
        return Ok(());
    }
    // The port's own `ERTS_PRTSD_DIST_ENTRY` reference: only the entry lock is taken.
    let (handle, connection_id, packet) = {
        let mut entry = dep.lock();
        let connection_id = entry.connection_id;
        let node_tables::NodeEntry {
            dist, sequences, ..
        } = &mut *entry;
        let state = dist
            .as_mut()
            .filter(|state| state.port_id == Some(port_id))
            .ok_or_else(badarg)?;
        state.read = state.read.saturating_add(1);
        let packet = arinsal_etf::decode_dist_packet_indexed(
            bytes,
            &mut state.incoming_cache,
            |name| {
                arinsal_term::global_atoms()
                    .intern(name)
                    .ok()
                    .map(|atom| atom.0)
            },
            |index| {
                arinsal_term::global_atoms()
                    .text(arinsal_term::Atom(index))
                    .map(str::to_owned)
            },
        )
        .ok()
        .map(|packet| reassemble_fragment(sequences, state.flags, packet, dep, connection_id));
        (state.handle, connection_id, packet)
    };
    match packet {
        Some(Ok(Some(packet))) => {
            erts_net_message(runtime, handle, dep, connection_id, packet);
        }
        // A fragment of a signal still being reassembled.
        Some(Ok(None)) => {}
        // dist.c erts_net_message `data_error`: erts_kill_dist_connection.
        Some(Err(_)) | None => {
            let _ = kill_connection(runtime, dep, connection_id);
        }
    }
    Ok(())
}

/// Distribution input over the current packet or reassembled in a message heap buffer.
pub(crate) enum DistInput<'dep> {
    Stack(ErtsDistExternal<&'dep node_tables::DistEntry>),
    Fragmented {
        ctl_len: usize,
        external: arinsal_term::dist_ext::DistExtFragment,
    },
}

impl DistInput<'_> {
    /// The entry borrowed by input or retained by the sequence's external copy.
    pub(crate) fn dist_entry(&self) -> &node_tables::DistEntry {
        match self {
            Self::Stack(edep) => edep.dep.expect("distribution input has an entry"),
            Self::Fragmented { external, .. } => external
                .dep
                .as_ref()
                .expect("distribution sequence has an entry")
                .as_ref(),
        }
    }
}

/// Collect the packets of a distribution signal under the dist entry lock.
///
/// Port of erts/emulator/beam/dist.c:2119-2165, OTP-29.1.1.
fn reassemble_fragment<'dep>(
    sequences: &mut raw::DistSeqTree,
    flags: u64,
    packet: arinsal_etf::DistributionPacket,
    dep: &'dep node_tables::DistEntry,
    connection_id: u32,
) -> Result<Option<DistInput<'dep>>, VmError> {
    use crate::natives::external_dist::erts_decode_dist_ext_size;
    match &packet.header {
        DistributionHeader::Start {
            sequence_id: None,
            fragment_id: None,
            ..
        } => Ok(Some(DistInput::Stack(dist_ext(packet, dep, connection_id)))),
        DistributionHeader::Start {
            sequence_id: Some(sequence_id),
            fragment_id: Some(fragment_id),
            ..
        } if *fragment_id > 0 => {
            if flags & node_tables::DFLAG_FRAGMENTS == 0 {
                return Err(badarg());
            }
            let sequence_id = *sequence_id;
            let fragment_id = *fragment_id;
            if sequence_id == 0 {
                return Ok(Some(DistInput::Stack(dist_ext(packet, dep, connection_id))));
            }
            let mut edep = dist_ext(packet, dep, connection_id);
            edep.data.retain_binary();
            let ctl_len = usize::try_from(erts_decode_dist_ext_size(None, &mut edep, false))
                .map_err(|_| badarg())?;
            sequences.start(sequence_id, fragment_id, ctl_len, &mut edep)
        }
        DistributionHeader::Continuation {
            sequence_id,
            fragment_id,
        } => {
            if flags & node_tables::DFLAG_FRAGMENTS == 0 {
                return Err(badarg());
            }
            sequences.finish_fragment(
                *sequence_id,
                *fragment_id,
                Some(ErtsDistExternalData::input(
                    packet.payload.into_boxed_slice(),
                )),
            )
        }
        _ => Err(badarg()),
    }
}

/// `erts_do_net_exits(dep, reason)` for the exit of an `F_DISTRIBUTION` process: net_kernel
/// (`dep == erts_this_dist_entry`) takes the node down, a process controller its
/// connection.
// Port of erts/emulator/beam/dist.c (erts_do_net_exits), OTP-29.1.1.
pub(crate) fn erts_do_net_exits(
    process: &mut Process,
    runtime: &'static crate::process::Runtime,
    dep: &node_tables::DistEntryRef,
    pid: Pid,
    reason: Term,
) -> Result<(), VmError> {
    if node_tables::erts_this_dist_entry().is_some_and(|this| this.ptr_eq(dep)) {
        net_kernel_exited(process, runtime, reason)
    } else {
        erts_do_net_exits_ctrl(
            runtime,
            dep,
            crate::natives::erts_debug::DistCid::Pid(pid),
            reason,
        )
    }
}

/// `erts_do_net_exits(dep, reason)` called from a distribution controller (port or
/// process) that exits: the connection goes down with `reason` (`{shutdown, R}` of a
/// process controller unwrapped to `R`), links and monitors over it are taken down, the
/// suspended senders resumed and the node monitors told `nodedown` (`connection_closed` for
/// `normal`).
// Port of erts/emulator/beam/dist.c:922 (erts_do_net_exits, "Call from distribution
// controller (port/process)"), OTP-29.1.1.
pub(crate) fn erts_do_net_exits_ctrl(
    runtime: &'static crate::process::Runtime,
    dep: &node_tables::DistEntryRef,
    cid: crate::natives::erts_debug::DistCid,
    mut reason: Term,
) -> Result<(), VmError> {
    use crate::natives::erts_debug::DistCid;
    if matches!(cid, DistCid::Pid(_))
        && let Ok(tpl) = arinsal_term::raw::Tuple::try_from(reason)
        && tpl.arity() == 2
        && tpl.get(0) == Some(Term::atom(arinsal_term::atoms::SHUTDOWN))
        && let Some(inner) = tpl.get(1)
    {
        // Supervised distribution controllers may exit "normally" with {shutdown,Reason}.
        reason = inner;
    }
    let nodedown_reason = if reason == Term::atom(arinsal_term::atoms::NORMAL) {
        OwnedTerm::atom("connection_closed")
    } else {
        owned(reason)?
    };
    if let DistCid::Port(port_id) = cid {
        // A scheduled dist command task is aborted (erts_port_task_abort(&dep->dist_cmd));
        // `dist_cmd_scheduled` stays set so none is scheduled again.
        let current = {
            let mut entry = dep.lock();
            entry
                .dist
                .as_mut()
                .filter(|state| state.port_id == Some(port_id))
                .map(|state| state.flushing_output = true)
                .is_some()
        };
        if current && dep.dist_cmd.is_scheduled() {
            runtime.ports.lookup_raw(port_id, |port| {
                port.abort_task(&dep.dist_cmd);
            });
        }
    }
    let (dist, seq, nodedown, suspendees) = {
        let mut entry = dep.lock();
        let current = entry.dist.as_ref().is_some_and(|state| match cid {
            DistCid::Port(port_id) => state.port_id == Some(port_id),
            DistCid::Pid(pid) => state.port_id.is_none() && state.owner == pid,
        });
        if !current {
            return Ok(());
        }
        entry.state = node_tables::ConnState::Exiting;
        let dist = entry.mld.take();
        let seq = std::mem::take(&mut entry.sequences);
        let suspendees = get_suspended_on_de(&mut entry);
        let nodedown = DistNodeDown {
            dep: dep.clone(),
            visible: entry.visible,
            reason: nodedown_reason,
        };
        entry.set_not_connected();
        entry.pending_nodedown = true;
        (dist, seq, nodedown, suspendees)
    };
    schedule_con_monitor_link_seq_cleanup(runtime, dist, seq, Some(nodedown))?;
    resume_dist_senders(runtime, suspendees);
    // Port of erts/emulator/beam/dist.c:1114 (erts_do_net_exits: dec_no_nodes).
    node_tables::dec_no_nodes(runtime);
    Ok(())
}

/// Detached distribution lists and trees with the cursor of the current phase.
// Port of erts/emulator/beam/dist.c (ErtsConMonLnkSeqCleanup), OTP-29.1.1.
struct ErtsConMonLnkSeqCleanup {
    state: ErtsConMonLnkSeqCleanupState,
    connection_id: u32,
    dist: Option<crate::monitor_link::MonLnkDistCleanup>,
    seq: raw::DistSeqTree,
    nodedown: Option<DistNodeDown>,
}

type MonLnkListYieldState = crate::monitor_link::MonLnkListYieldState;
type MonLnkTreeYieldState =
    crate::monitor_link::MonLnkTreeYieldState<crate::proc_create::ProcessMonitor>;

// Port of erts/emulator/beam/dist.c (ErtsConMonLnkSeqCleanupState), OTP-29.1.1.
enum ErtsConMonLnkSeqCleanupState {
    Links(MonLnkListYieldState),
    Monitors(MonLnkListYieldState),
    OnameMonitors(Option<MonLnkTreeYieldState>),
    PendSpawnExitMonitors(Option<MonLnkTreeYieldState>),
    Sequences(Option<raw::SeqYieldState>),
    NodeMonitors,
}

// dist.c: the cost shared by link_connection_down and monitor_connection_down.
const ERTS_MON_LNK_FIRE_REDS: isize = 40;

struct DistNodeDown {
    dep: node_tables::DistEntryRef,
    visible: bool,
    reason: OwnedTerm,
}

// Port of erts/emulator/beam/dist.c (schedule_con_monitor_link_seq_cleanup), OTP-29.1.1.
fn schedule_con_monitor_link_seq_cleanup(
    runtime: &'static crate::process::Runtime,
    dist: Option<Arc<crate::monitor_link::MonLnkDist>>,
    seq: raw::DistSeqTree,
    nodedown: Option<DistNodeDown>,
) -> Result<(), VmError> {
    if dist.is_none() && nodedown.is_none() && seq.is_empty() {
        return Ok(());
    }
    let scheduler = runtime.scheduler()?;
    let sched = arinsal_erts_process::current_normal_scheduler().map_or(1, |ix| ix + 1);
    use ErtsConMonLnkSeqCleanupState::{Links, NodeMonitors};
    let (state, connection_id) = match &dist {
        Some(dist) => (Links(MonLnkListYieldState::default()), dist.connection_id),
        None => (NodeMonitors, 0),
    };
    let cleanup = raw::CmlCleanup::new(ErtsConMonLnkSeqCleanup {
        state,
        connection_id,
        dist: dist.map(crate::monitor_link::MonLnkDist::mark_dead),
        seq,
        nodedown,
    });
    scheduler.erts_schedule_misc_aux_work(sched, move || {
        con_monitor_link_seq_cleanup(runtime, sched, cleanup);
    });
    Ok(())
}

// Port of erts/emulator/beam/dist.c (con_monitor_link_seq_cleanup), OTP-29.1.1.
fn con_monitor_link_seq_cleanup(
    runtime: &'static crate::process::Runtime,
    sched: usize,
    mut cleanup: raw::CmlCleanup,
) {
    let Ok(scheduler) = runtime.scheduler() else {
        return;
    };
    let cleanup_state = cleanup.state_mut();
    let mut reds = arinsal_erts_process::CONTEXT_REDS_SYS as isize;
    use ErtsConMonLnkSeqCleanupState::*;
    loop {
        let (remaining, next) = match &mut cleanup_state.state {
            Links(cursor) => (
                cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .links_foreach_delete_yielding(cursor, reds, |link| {
                        elink::link_connection_down(runtime, link)
                    }),
                Monitors(MonLnkListYieldState::default()),
            ),
            Monitors(cursor) => (
                cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .monitors_foreach_delete_yielding(cursor, reds, |monitor| {
                        emon::monitor_connection_down(scheduler, monitor)
                    }),
                OnameMonitors(None),
            ),
            OnameMonitors(cursor) => (
                cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .name_monitors_foreach_delete_yielding(cursor, reds, |monitor| {
                        emon::monitor_connection_down(scheduler, monitor)
                    }),
                PendSpawnExitMonitors(None),
            ),
            PendSpawnExitMonitors(cursor) => {
                let remaining = cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .pend_spawn_exit_foreach_delete_yielding(cursor, reds, |monitor| {
                        emon::dist_pend_spawn_exit_connection_down(scheduler, monitor)
                    });
                if remaining > 0 {
                    cleanup_state.dist = None;
                }
                (remaining, Sequences(None))
            }
            Sequences(cursor) => (
                raw::erts_dist_seq_tree_foreach_delete_yielding(
                    &mut cleanup_state.seq,
                    cursor,
                    reds,
                ),
                NodeMonitors,
            ),
            NodeMonitors => {
                if let Some(DistNodeDown {
                    dep,
                    visible,
                    reason,
                }) = cleanup_state.nodedown.take()
                {
                    let node = node_tables::dist_entry_name_text(dep.sysname);
                    let events = node_tables::NodeTables::nodes_monitor_events(
                        "nodedown",
                        &node,
                        cleanup_state.connection_id,
                        visible,
                        Some(reason),
                    );
                    let _ = send_nodes_monitor_events(scheduler, events);
                    let waiter = {
                        let mut entry = dep.lock();
                        entry.pending_nodedown = false;
                        entry.suspended_nodeup.take()
                    };
                    drop(dep);
                    if let Some(waiter) = waiter {
                        waiter.erts_resume();
                    }
                }
                return;
            }
        };
        if remaining <= 0 {
            break;
        }
        reds = remaining;
        cleanup_state.state = next;
    }
    scheduler.erts_schedule_misc_aux_work(sched, move || {
        con_monitor_link_seq_cleanup(runtime, sched, cleanup);
    });
}

/// `erts_kill_dist_connection(dep, conn_id)`: a connected entry of that connection goes
/// `EXITING`; a port controller gets the dist command task, which terminates the port
/// (`killed`) and so runs `erts_do_net_exits`.
// Port of erts/emulator/beam/dist.c (erts_kill_dist_connection, kill_connection),
// OTP-29.1.1.
pub(crate) fn kill_connection(
    runtime: &crate::process::Runtime,
    dep: &node_tables::DistEntry,
    connection_id: u32,
) -> Result<bool, VmError> {
    let mut entry = dep.lock();
    if !entry.connected
        || entry.connection_id != connection_id
        || entry.state != node_tables::ConnState::Connected
    {
        return Ok(false);
    }
    entry.state = node_tables::ConnState::Exiting;
    let cid = entry
        .dist
        .as_ref()
        .map(|state| (state.port_id, state.owner));
    drop(entry);
    match cid {
        Some((Some(port_id), _)) => flush_port_output(runtime, port_id),
        Some((None, pid)) => schedule_kill_dist_ctrl_proc(runtime, pid)?,
        None => {}
    }
    Ok(true)
}

/// `kill_dist_ctrl_proc`: a `kill` exit signal from the init process (`erts_init_process_id`)
/// to the process controller `pid`; its exit then runs `erts_do_net_exits` for the connection.
// Port of erts/emulator/beam/dist.c:897-903 (kill_dist_ctrl_proc), OTP-29.1.1.
fn kill_dist_ctrl_proc(scheduler: &arinsal_sched::Scheduler<crate::Process>, init: Pid, pid: Pid) {
    // erts_proc_sig_send_exit(NULL, erts_init_process_id, pid, am_kill, NIL, 0, 0).
    let node = Message::gen_exit_signal(
        arinsal_term::message::sigtag::OP_EXIT,
        init.into(),
        init.into(),
        Term::atom(arinsal_term::atoms::PROCESS),
        false,
        Term::NIL,
        Term::atom(arinsal_term::atoms::KILL),
        None,
        Term::NIL,
        false,
        None,
        false,
    );
    scheduler.proc_queue_signal(init.into(), pid, node);
}

/// `schedule_kill_dist_ctrl_proc`: [`kill_dist_ctrl_proc`] as misc aux work of the calling
/// normal scheduler (scheduler 1 from any other thread).
// Port of erts/emulator/beam/dist.c:905-917 (schedule_kill_dist_ctrl_proc), OTP-29.1.1.
fn schedule_kill_dist_ctrl_proc(
    runtime: &crate::process::Runtime,
    pid: Pid,
) -> Result<(), VmError> {
    let Some(&init) = runtime.init_process_id.get() else {
        return Ok(());
    };
    let sched_ix = match arinsal_sched::current_scheduler_type() {
        arinsal_sched::SchedulerType::Normal => arinsal_erts_process::current_normal_scheduler(),
        _ => None,
    }
    .map_or(0, |ix| ix + 1);
    let scheduler = Arc::clone(runtime.scheduler()?);
    let target = Arc::clone(&scheduler);
    scheduler
        .erts_schedule_misc_aux_work(sched_ix, move || kill_dist_ctrl_proc(&target, init, pid));
    Ok(())
}

pub(crate) fn send_nodes_monitor_events(
    scheduler: &arinsal_sched::Scheduler<Process>,
    events: Vec<node_tables::NodesMonitorEvent>,
) -> Result<(), VmError> {
    for event in events {
        let mut heap = arinsal_term::VecHeap::new();
        let term = arinsal_term::from_owned(&event.message, &mut heap)
            .map_err(|error| VmError::Unsupported(format!("node monitor event: {error:?}")))?;
        let words = arinsal_term::size_object(term);
        let signal = arinsal_sched::Signal::PersistentMonitorMessage {
            key: event.key,
            message: Term::NIL,
        };
        let mut node = arinsal_sched::plain_event_node_with_fragment(signal, words);
        // erl_proc_sig_queue.c (erts_proc_sig_send_monitor_nodes_msg):
        // `ERL_MESSAGE_FROM(mp) = from`, the `am_system` sender.
        node.set_from(Term::atom(arinsal_term::atoms::SYSTEM));
        let message = arinsal_term::copy_struct(
            term,
            &mut node.heap_fragment().expect("node monitor fragment"),
            words,
        )
        .expect("node monitor message size");
        node.payload = arinsal_sched::Signal::PersistentMonitorMessage {
            key: event.key,
            message,
        };
        scheduler.proc_queue_signal(Term::atom(arinsal_term::atoms::SYSTEM), event.pid, node);
    }
    Ok(())
}

/// `ERTS_DIST_SPAWN_FLAG_LINK` (dist.h:185) in the flags of DOP_SPAWN_REPLY.
const DIST_SPAWN_FLAG_LINK: u64 = 1 << 0;
/// `ERTS_DIST_SPAWN_FLAG_MONITOR` (dist.h:186) in the flags of DOP_SPAWN_REPLY.
const DIST_SPAWN_FLAG_MONITOR: u64 = 1 << 1;

/// A DOP_SPAWN_REPLY as its parent receives it in the [`Signal::DistSpawnReply`] signal.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c (ErtsDistSpawnReplySigData), OTP-29.1.1.
/// erts builds the reply message on the sending side and patches the tag in on reception;
/// Arinsal copies the reference and the result into the signal's heap the same way
/// (`copy_struct` into `mp->hfrag`) and builds the message tuple on the receiver heap.
pub(crate) struct DistSpawnReplyData {
    /// The connection the reply arrived on (erts: `dep` plus its connection id).
    handle: u64,
    /// `datap->ref`, in `heap`.
    reference: Term,
    /// The parent, for DOP_DEMONITOR.
    parent: Pid,
    /// `datap->result`: the child pid in `heap`, or the error atom of a failed spawn.
    result: Term,
    /// `mp->hfrag`: the copies of `reference`, `result` and the signal's token.
    _heap: crate::proc_create::HeapFrag,
    /// The DOP_SPAWN_REPLY flags.
    flags: u64,
    /// `datap->link`: the proc half of the external link to the child of a successful spawn
    /// with link, its dist half already in the connection.
    link: Option<elink::DistLinkHalf>,
}

impl DistSpawnReplyData {
    /// The request reference (`datap->ref`).
    pub(crate) fn reference(&self) -> Term {
        self.reference
    }

    /// `datap->result`: the child pid, or the error atom of a failed spawn.
    pub(crate) fn result(&self) -> Term {
        self.result
    }

    /// The spawn succeeded: the result is the child pid.
    pub(crate) fn is_success(&self) -> bool {
        self.result.as_atom().is_none()
    }

    /// The remote monitors the child.
    fn monitor(&self) -> bool {
        self.is_success() && self.flags & DIST_SPAWN_FLAG_MONITOR != 0
    }

    /// Take `datap->link`.
    pub(crate) fn link(&self) -> Option<crate::monitor_link::Link> {
        self.link.as_ref().and_then(elink::DistLinkHalf::take_half)
    }
}

/// Handle DOP_SPAWN_REPLY / DOP_SPAWN_REPLY_TT on connection `handle`: queue one
/// [`Signal::DistSpawnReply`] to the parent, or clean up when the parent is gone.
///
/// Port of erts/emulator/beam/dist.c:3017-3124 (DOP_SPAWN_REPLY), OTP-29.1.1.
fn dist_spawn_reply(
    runtime: &crate::process::Runtime,
    handle: u64,
    parts: &[Term],
    token: Term,
) -> Result<(), VmError> {
    if node_tables::lock().dep_by_handle(handle).is_none() {
        // The connection went down while the reply was routed.
        return Ok(());
    }
    let (reference, parent, flags_term, result) = (parts[1], parts[2], parts[3], parts[4]);
    let Some(parent_pid) = ctl_internal_pid(parent) else {
        if ctl_external_pid(parent).is_some() && ctl_is_this_node(parent) {
            // Old incarnation of this node.
            return Ok(());
        }
        return Err(badarg());
    };
    let parent = parent_pid;
    if !ctl_is_internal_ref(reference) {
        if ctl_is_ref(reference) && ctl_is_this_node(reference) {
            // Old incarnation of this node.
            return Ok(());
        }
        return Err(badarg());
    }
    let flags = flags_term
        .as_small()
        .and_then(|flags| u64::try_from(flags).ok())
        .ok_or_else(badarg)?;
    if flags >= 1 << 27 {
        return Err(badarg());
    }
    let remote_child = ctl_external_pid(result);
    if remote_child.is_none() && result.as_atom().is_none() {
        return Err(badarg());
    }
    // Successful spawn-link: the link the parent inserts (dist.c DOP_SPAWN_REPLY:
    // erts_link_external_create, erts_link_dist_insert).
    let link = match remote_child {
        Some(_) if flags & DIST_SPAWN_FLAG_LINK != 0 => {
            Some(elink::spawn_reply_link(runtime, handle, parent, result)?)
        }
        _ => None,
    };
    // erl_proc_sig_queue.c erts_proc_sig_send_dist_spawn_reply: ref, result and token copied
    // into the signal's heap fragment.
    let (heap, [reference, result, token]) =
        crate::proc_create::HeapFrag::copy([reference, result, token]);
    let data = std::sync::Arc::new(DistSpawnReplyData {
        handle,
        reference,
        parent,
        result,
        _heap: heap,
        flags,
        link,
    });
    // Ordered against signals from the spawned process; a failed spawn is ordered from the
    // spawn service (erl_proc_sig_queue.c:3337-3352).
    let ordered_from = if remote_child.is_some() {
        result
    } else {
        crate::atom_cache::put("spawn_service")
    };
    let payload: std::sync::Arc<dyn std::any::Any + Send + Sync> = data.clone();
    let sent = runtime
        .scheduler()?
        .signal_ordered_node(
            ordered_from,
            parent,
            plain_event_node(Signal::DistSpawnReply(
                arinsal_sched::SharedPayload(payload),
                token,
            )),
        )
        .is_ok();
    if !sent {
        spawn_reply_send_failed(runtime, &data);
    }
    Ok(())
}

/// A `DOP_SPAWN_REQUEST[_TT]` queued toward a pending connection whose peer turned out not to
/// support distributed spawn: decode its control message and answer the spawning process with
/// `notsup`.
// Port of erts/emulator/beam/external.c (transcode_dist_obuf: transcode_decode_ctl_msg,
// erts_proc_sig_send_dist_spawn_reply(dep->sysname, ref, pid, NULL, am_notsup, token)),
// OTP-29.1.1.
fn transcode_spawn_notsup(runtime: &crate::process::Runtime, handle: u64, ctl: &[u8]) {
    use crate::natives::external_dist::{
        ERTS_DIST_EXT_DFLAG_HDR, ErtsDistExternal, ErtsDistExternalData, erts_decode_dist_ext,
        erts_decode_dist_ext_size,
    };
    let mut edep: ErtsDistExternal = ErtsDistExternal {
        data: ErtsDistExternalData::input(ctl.into()),
        flags: ERTS_DIST_EXT_DFLAG_HDR,
        connection_id: 0,
        heap_size: -1,
        dep: None,
        attab: Box::default(),
        validation: None,
    };
    // This node encoded the control message, so it decodes.
    let Ok(hsz) = usize::try_from(erts_decode_dist_ext_size(None, &mut edep, false)) else {
        return;
    };
    let mut heap = arinsal_term::message::NodeFragment::new_message_buffer(hsz);
    let ctl_msg = {
        let mut target = heap.fragment_mut();
        let mut factory = arinsal_term::HeapReservation::new(&mut target, hsz);
        erts_decode_dist_ext(None, &mut factory, &mut edep, false)
    };
    let Some(tuple) = ctl_msg.and_then(|ctl| arinsal_term::raw::Tuple::try_from(ctl).ok()) else {
        return;
    };
    // {DOP_SPAWN_REPLY, Ref, Pid, 0, notsup}: the reply handling of dist_spawn_reply with an
    // error result inserts no link or monitor and only signals the parent.
    let (Some(reference), Some(pid), Ok(notsup)) =
        (tuple.get(1), tuple.get(2), atom_term("notsup"))
    else {
        return;
    };
    let parts = [
        Term::small(31).unwrap_or(Term::NIL),
        reference,
        pid,
        Term::small(0).unwrap_or(Term::NIL),
        notsup,
    ];
    let Ok(token) = dist_token(tuple.get(6)) else {
        return;
    };
    let _ = dist_spawn_reply(runtime, handle, &parts, token);
    drop(heap);
}

/// erts_proc_sig_send_dist_spawn_reply failed: the parent left the process table. A
/// monitored child is demonitored, and for a spawn with link the result is saved so the
/// terminating parent can send the child an exit signal with the correct exit reason.
///
/// Port of erts/emulator/beam/dist.c:3090-3121 (DOP_SPAWN_REPLY), OTP-29.1.1. The link half
/// was never inserted in a process; it is released with the reply data.
pub(crate) fn spawn_reply_send_failed(
    runtime: &crate::process::Runtime,
    data: &DistSpawnReplyData,
) {
    if data.monitor() {
        spawn_reply_demonitor(
            runtime,
            data.handle,
            data.parent,
            data.result,
            data.reference,
        );
    }
    if data.flags & DIST_SPAWN_FLAG_LINK != 0
        && let Some((_node, _connection_id, mld)) = elink::connection_of_handle(data.handle)
    {
        dist_pend_spawn_exit_save_child_result(runtime, data.result, data.reference, &mld);
    }
}

/// The `am_pending` other item of a spawn request still waiting for its reply.
fn is_pending(item: Term) -> bool {
    item == Term::atom(arinsal_term::atoms::PENDING)
}

/// The distribution target of a pending-spawn monitor half.
fn spawn_target<'a>(
    monitor: crate::proc_create::ProcessMonitorRef<'a>,
) -> crate::proc_create::ProcessMonitorRef<'a> {
    monitor
        .info()
        .dist_target()
        .expect("a pending-spawn monitor has a distribution target")
}

/// Store the result of a spawn with link for its terminating parent and resume the parent if
/// it suspended waiting for it. A parent that did not reach its pending-spawn phase yet finds
/// the result in a record monitor in `dist_pend_spawn_exit`.
///
/// Port of erts/emulator/beam/dist.c:552-640 (dist_pend_spawn_exit_save_child_result),
/// OTP-29.1.1: erts_resume after `dist->mtx` is released.
fn dist_pend_spawn_exit_save_child_result(
    runtime: &crate::process::Runtime,
    result: Term,
    reference: Term,
    dist: &std::sync::Arc<crate::monitor_link::MonLnkDist>,
) {
    let mut new_mdp: Option<crate::proc_create::ProcessMonitor> = None;
    let mut resume = None;
    loop {
        let done = dist
            .with_pend_spawn_exit(|tree: &mut crate::proc_create::MonitorTree| {
                match tree.get(reference) {
                    None => match new_mdp.take() {
                        Some(record) => {
                            // Save info so the parent can get the child pid when handling
                            // links during termination.
                            tree.insert(record);
                            true
                        }
                        None => false,
                    },
                    Some(monitor) => {
                        // The terminating parent is waiting for this signal: store the
                        // child's pid and resume the parent if it has suspended.
                        let target = spawn_target(monitor);
                        if is_pending(target.target()) {
                            target.set_item(result);
                        }
                        resume = raw::swap_spawn_waiter(target, None);
                        true
                    }
                }
            })
            // !dist->alive
            .unwrap_or(true);
        if done {
            break;
        }
        // No monitor previously saved by the parent; create one and store the child pid.
        let info = crate::proc_create::MonitorInfo::default()
            .with_dist_target(crate::proc_create::DistTarget::new(result, dist.clone()));
        let (origin, target) = crate::monitor_link::Monitor::create(
            crate::monitor_link::node_type::MONITOR_DIST_PROC,
            crate::monitor_link::MonitorReference::ordinary(reference),
            Term::atom(arinsal_term::atoms::UNDEFINED),
            Term::NIL,
            0,
            info,
            crate::proc_create::OriginMonitor::Distributed,
        );
        drop(origin);
        new_mdp = Some(target);
    }
    if let Some(proc) = resume
        && let Ok(scheduler) = runtime.scheduler()
    {
        scheduler.erts_resume_process(proc);
    }
    drop(new_mdp);
}

/// Mark the outstanding spawn request `id` of `process` abandoned, or drop it when it has no
/// link. Returns false when `id` is not an outstanding request of `process`.
///
/// Port of erts/emulator/beam/bif.c:1166 (spawn_request_abandon_1), OTP-29.1.1, for a
/// distributed request.
pub(crate) fn spawn_request_abandon(process: &mut Process, id: Term) -> bool {
    use crate::monitor_link::node_flag;
    let Some(flags) = process.monitors.get(id).map(|omon| omon.flags()) else {
        return false;
    };
    if flags & (node_flag::SPAWN_PENDING | node_flag::SPAWN_ABANDONED) != node_flag::SPAWN_PENDING
        || flags & node_flag::TARGET != 0
    {
        // Not an outstanding spawn_request of this process.
        return false;
    }
    if flags & node_flag::SPAWN_LINK != 0 {
        // Leave it for the reply.
        if let Some(mut omon) = process.monitors.get_mut(id) {
            omon.update_flags(node_flag::SPAWN_ABANDONED, node_flag::PRIO_ML);
        }
    } else if let Some(origin) = process.monitors.remove(id) {
        // We don't need it anymore; remove it.
        emon::release_origin(origin);
    }
    if flags & node_flag::PRIO_ML != 0 {
        Process::prio_item_deleted(
            &mut process.inbox,
            &mut process.psd,
            &mut process.heap.abi.sig_qs.recv_mrk_blk,
            crate::receive::PrioItemType::Monitor,
        );
    }
    true
}

/// The reply tag in the shared data `info` of a pending-spawn monitor (`mdep->u.name`).
pub(crate) fn spawn_reply_tag_of(info: crate::proc_create::ProcessMonitorRef<'_>) -> Term {
    info.reply_tag()
        .unwrap_or(Term::atom(arinsal_term::atoms::SPAWN_REPLY))
}

/// The fragment of a spawn reply message, with the reply tag of the pending-spawn monitor
/// already copied into it (`get_heap_frag_eterm(&tag_hfrag, &mdep->u.name)`).
// Port of erts/emulator/beam/erl_proc_sig_queue.c:5690 (handle_dist_spawn_reply), OTP-29.1.1.
pub(crate) fn spawn_reply_fragment(
    tag: Term,
    data: &DistSpawnReplyData,
    token: Term,
) -> (Term, arinsal_term::message::MessageHeapBlock) {
    // 4-tuple, the request reference, the tag and the result.
    let words = 5
        + arinsal_term::size_object(data.reference)
        + arinsal_term::size_object(tag)
        + arinsal_term::size_object(data.result)
        + arinsal_term::size_object(token);
    let mut heap = arinsal_term::message::MessageHeapBlock::with_words(words);
    let tag = arinsal_term::copy_term_infallible(tag, &mut heap);
    (tag, heap)
}

/// The `{Tag, Ref, ok|error, Pid|ErrorAtom}` reply message in its fragment
/// (erl_proc_sig_queue.c:5741 patch point plus convert_prepared_sig_to_msg).
pub(crate) fn spawn_reply_message(
    mut heap: arinsal_term::message::MessageHeapBlock,
    tag: Term,
    data: &DistSpawnReplyData,
    token: Term,
) -> crate::process::MessageNode {
    let status = if data.is_success() { "ok" } else { "error" };
    let reference = arinsal_term::copy_term_infallible(data.reference, &mut heap);
    let result = arinsal_term::copy_term_infallible(data.result, &mut heap);
    let tuple =
        TermBuilder::new(&mut heap).tuple4(tag, reference, crate::atom_cache::put(status), result);
    // erl_proc_sig_queue.c (erts_proc_sig_send_dist_spawn_reply): `ERL_MESSAGE_TOKEN(mp)`
    // is the token copied into the message's fragment.
    let token = arinsal_term::copy_term_infallible(token, &mut heap);
    let mut message = crate::process::Message::from_heap_block(tuple, heap);
    message.message_words_mut().set_token(token);
    message
}

/// The `{Tag, Ref, error, Reason}` message of a pending-spawn monitor whose connection went
/// down. `state` is `c_p->state`.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c:4864-4900 (convert_to_down_message for a
/// spawn-pending monitor), OTP-29.1.1.
pub(crate) fn spawn_down_message(
    process: &mut Process,
    state: u32,
    info: crate::proc_create::ProcessMonitorRef<'_>,
    reference: Term,
    reason: Term,
) -> crate::process::MessageNode {
    fn build<H: arinsal_term::HeapAlloc + ?Sized>(
        heap: &mut H,
        tag: Term,
        reference: Term,
        reason: Term,
    ) -> Term {
        let tag = arinsal_term::copy_term_infallible(tag, heap);
        let reference = arinsal_term::copy_term_infallible(reference, heap);
        TermBuilder::new(heap).tuple4(
            tag,
            reference,
            Term::atom(arinsal_term::atoms::ERROR),
            reason,
        )
    }
    let tag = spawn_reply_tag_of(info);
    // hsz = 5 (4-tuple) + reference, plus the tag.
    let hsz = 5 + arinsal_term::size_object(reference) + arinsal_term::size_object(tag);
    match crate::process::erts_alloc_message_heap(process, state, hsz) {
        None => {
            arinsal_sched::erts_alloc_message_term(build(&mut process.heap, tag, reference, reason))
        }
        Some(mut heap) => {
            let tuple = build(&mut heap, tag, reference, reason);
            crate::process::Message::from_heap_block(tuple, heap)
        }
    }
}

/// `erts_dist_pend_spawn_exit_delete(&mdp->u.target)`: take the target half of `origin` out of
/// `dist_pend_spawn_exit`, when the connection is alive and holds it.
// Port of erts/emulator/beam/dist.c:641 (erts_dist_pend_spawn_exit_delete), OTP-29.1.1.
fn dist_pend_spawn_exit_delete(
    origin: &crate::proc_create::ProcessMonitor,
) -> Option<crate::proc_create::ProcessMonitor> {
    let view = origin.view();
    let dist = spawn_target(view).dist().clone();
    let id = view.reference_term();
    dist.with_pend_spawn_exit(|tree: &mut crate::proc_create::MonitorTree| tree.remove(id))
        .flatten()
}

/// Handle a spawn reply that reaches its parent while the parent is exiting: a monitored child
/// is demonitored and a linked child gets the parent's exit reason, or `abandoned`.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c:5927 (handle_dist_spawn_reply_exiting),
/// OTP-29.1.1, on the `pend_spawn_monitors` of the exit context.
pub(crate) fn handle_dist_spawn_reply_exiting(
    runtime: &crate::process::Runtime,
    parent: Pid,
    reason: Term,
    shared: &arinsal_sched::SharedPayload,
    pend_spawn_monitors: &mut crate::proc_create::MonitorTree,
) -> i32 {
    use crate::monitor_link::node_flag;
    let data = shared
        .0
        .downcast_ref::<DistSpawnReplyData>()
        .expect("the signal contains the distributed spawn reply");
    let Some(omon) = pend_spawn_monitors.remove(data.reference) else {
        // May happen when the connection concurrently closed; the link is released with the
        // reply data.
        return 3;
    };
    let mut cnt = 4;
    let flags = omon.view().flags();
    // `None`: the connection closed or is closing.
    let target = dist_pend_spawn_exit_delete(&omon);
    if data.is_success() {
        if flags & node_flag::SPAWN_MONITOR != 0 && target.is_some() {
            cnt += 1;
            // erts_proc_exit_dist_demonitor on the connection the monitor was made on.
            let dist = spawn_target(omon.view()).dist().clone();
            let mut ctl = CtlHeap::new();
            if let Ok(control) =
                ctl.control(20, &[local_pid_term(parent), data.result, data.reference])
            {
                elink::send_on_connection(
                    runtime,
                    dist.nodename,
                    dist.connection_id,
                    control,
                    None,
                );
            }
        }
        if let Some(link) = data.link() {
            cnt += 1;
            // erts_proc_exit_handle_link: the link exit carries the actual reason, unless the
            // operation was abandoned.
            let reason = if flags & node_flag::SPAWN_ABANDONED != 0 {
                Term::atom(arinsal_term::atoms::ABANDONED)
            } else {
                reason
            };
            proc_exit_handle_link(runtime, parent, link, reason);
        }
    }
    match target {
        Some(target) => crate::proc_create::ProcessMonitor::release_both(omon, target),
        None => drop(omon),
    }
    cnt
}

/// DOP_DEMONITOR of a child spawned for a parent that no longer takes the reply.
// Port of erts/emulator/beam/dist.c:3092-3101 (erts_dsig_send_demonitor), OTP-29.1.1.
fn spawn_reply_demonitor(
    runtime: &crate::process::Runtime,
    handle: u64,
    parent: Pid,
    child: Term,
    reference: Term,
) {
    let mut ctl = CtlHeap::new();
    let Ok(control) = ctl.control(20, &[local_pid_term(parent), child, reference]) else {
        return;
    };
    let _ = emit_control_message_on_handle(runtime, handle, control, None);
}

/// The MONITORS phase of an exiting parent meets a pending-spawn origin monitor: move the
/// target half from the connection to `dist_pend_spawn_exit`, where a reply that arrives from
/// now on stores the child for this process. Returns false when the monitor is to be dropped:
/// the connection is closing, or the spawn already failed.
///
/// Port of erts/emulator/beam/dist.c:665 (erts_dist_pend_spawn_exit_parent_setup),
/// OTP-29.1.1.
pub(crate) fn pend_spawn_exit_parent_setup(origin: &crate::proc_create::ProcessMonitor) -> bool {
    let target = spawn_target(origin.view());
    let dist = target.dist().clone();
    let id = origin.view().reference_term();
    let Some(target_half) = dist.monitor_delete_other(origin) else {
        return false;
    };
    target.reset_waiter();
    let mut target_half = Some(target_half);
    loop {
        let found = dist.with_pend_spawn_exit(|tree: &mut crate::proc_create::MonitorTree| {
            let found = tree.remove(id);
            if found.is_none()
                && let Some(half) = target_half.take()
            {
                tree.insert(half);
            }
            found
        });
        match found {
            None => {
                // !dist->alive
                drop(target_half);
                return false;
            }
            Some(None) => return true,
            Some(Some(record)) => {
                // The child had responded: copy its pid, then store the original target end.
                // `item` lives in the record's heap fragment: it is copied before
                // erts_monitor_release(tmp_mon) frees it.
                let item = spawn_target(record.view()).target();
                if item.as_atom().is_some() {
                    // The spawn failed; drop it.
                    drop(record);
                    drop(target_half);
                    return false;
                }
                // A result already stored means the peer sent more than one response.
                if is_pending(target.target()) {
                    target.set_item(item);
                }
                drop(record);
            }
        }
    }
}

/// Result of one pass of ERTS_CONTINUE_EXIT_DIST_PEND_SPAWN_MONITORS.
pub(crate) enum PendSpawnExit {
    /// Every pending-spawn monitor of the parent is handled.
    Done,
    /// The parent is suspended until a spawn reply or the loss of the connection resumes it.
    Wait,
}

/// Handle the pending-spawn monitors of exiting `parent`, in tree order: drop those without
/// link, send the link exit to every child whose pid is known, and suspend on `waiter` at the
/// first one still pending (`suspend` is `erts_suspend(c_p)`). Without `suspend` (the
/// Arinsal-only exit of a process whose dirty job still runs, `notify_exit`) a pending one is
/// dropped.
///
/// Port of erts/emulator/beam/erl_process.c:13647-13780 (proc_exit_handle_pend_spawn_monitors)
/// with dist.c:641 (erts_dist_pend_spawn_exit_delete) and dist.c:758-790
/// (erts_dist_pend_spawn_exit_parent_wait), OTP-29.1.1. The suspend is recorded under
/// `dist->mtx`, so a reply cannot slip between test and suspend. The monitor being waited
/// for stays first in the tree (erts: `wait_pend_spawn_monitor`).
pub(crate) fn pend_spawn_exit(
    runtime: &crate::process::Runtime,
    parent: Pid,
    reason: Term,
    mut suspend: Option<&mut dyn FnMut() -> arinsal_sched::SuspendedProcess<Process>>,
    pend_spawn_monitors: &mut crate::proc_create::MonitorTree,
) -> PendSpawnExit {
    use crate::monitor_link::node_flag;
    let ids: Vec<Term> = pend_spawn_monitors
        .iter()
        .map(|m| m.reference_term())
        .collect();
    for id in ids {
        let Some(view) = pend_spawn_monitors.get(id) else {
            continue;
        };
        let flags = view.flags();
        let target = spawn_target(view);
        let dist = target.dist().clone();
        if flags & node_flag::SPAWN_LINK == 0 {
            // Just cleanup.
            if let Some(omon) = pend_spawn_monitors.remove(id) {
                match dist_pend_spawn_exit_delete(&omon) {
                    Some(target) => crate::proc_create::ProcessMonitor::release_both(omon, target),
                    None => drop(omon),
                }
            }
            continue;
        }
        // erts_dist_pend_spawn_exit_parent_wait: > 0 the child pid is in the monitor, 0 the
        // connection is not alive, < 0 suspended.
        let code = dist.with_pend_spawn_exit(|tree: &mut crate::proc_create::MonitorTree| {
            if !is_pending(target.target()) {
                Ok(tree.remove(id))
            } else if let Some(suspend) = suspend.as_mut() {
                // `mdp->u.target.other.ptr = c_p; erts_suspend(c_p, ...)`.
                let old = raw::swap_spawn_waiter(target, Some(suspend()));
                debug_assert!(old.is_none(), "one suspend per pending-spawn wait");
                Err(())
            } else {
                Ok(tree.remove(id))
            }
        });
        let (alive, target_half) = match code {
            Some(Err(())) => return PendSpawnExit::Wait,
            Some(Ok(target_half)) => (true, target_half),
            None => (false, None),
        };
        let Some(omon) = pend_spawn_monitors.remove(id) else {
            continue;
        };
        let item = spawn_target(omon.view()).target();
        // An atom: the spawn failed; `am_pending`: dropped without a result.
        if alive && ctl_external_pid(item).is_some() {
            let reason = if flags & node_flag::SPAWN_ABANDONED != 0 {
                Term::atom(arinsal_term::atoms::ABANDONED)
            } else {
                reason
            };
            // erts_dsig_send_exit_tt when `dist->connection_id` is still the connection's.
            elink::send_exit(
                runtime,
                dist.nodename,
                dist.connection_id,
                parent,
                item,
                reason,
            );
        }
        match target_half {
            Some(target) => crate::proc_create::ProcessMonitor::release_both(omon, target),
            None => drop(omon),
        }
    }
    PendSpawnExit::Done
}

fn spawn_opts_acceptable(options: &OwnedTerm) -> bool {
    match options {
        OwnedTerm::Nil => true,
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => elems.iter().all(|opt| {
            matches!(opt, OwnedTerm::Atom(_))
                || matches!(opt, OwnedTerm::Tuple(parts) if parts.len() == 2)
        }),
        _ => false,
    }
}

fn spawn_opts_want_monitor(options: &OwnedTerm) -> bool {
    match options {
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => elems.iter().any(|opt| {
            matches!(opt, OwnedTerm::Atom(name) if name == "monitor")
                || matches!(
                    opt,
                    OwnedTerm::Tuple(parts)
                        if parts.len() == 2 && parts[0] == OwnedTerm::Atom("monitor".into())
                )
        }),
        _ => false,
    }
}

fn spawn_opts_want_link(options: &OwnedTerm) -> bool {
    match options {
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => elems.iter().any(|opt| {
            matches!(opt, OwnedTerm::Atom(name) if name == "link")
                || matches!(
                    opt,
                    OwnedTerm::Tuple(parts)
                        if parts.len() == 2 && parts[0] == OwnedTerm::Atom("link".into())
                )
        }),
        _ => false,
    }
}

// Port of erts/emulator/beam/dist.c (erts_net_message, DOP_SPAWN_REQUEST) and
// external.c (erts_decode_dist_ext), OTP-29.1.1.
fn decode_spawn_arguments(
    edep: &mut ErtsDistExternal<impl AsRef<node_tables::DistEntry>>,
) -> Result<OwnedTerm, VmError> {
    use crate::natives::external_dist::{erts_decode_dist_ext, erts_decode_dist_ext_size};
    let need =
        usize::try_from(erts_decode_dist_ext_size(None, edep, false)).map_err(|_| badarg())?;
    let mut hfrag = NodeFragment::new_message_buffer(need);
    let mut target = hfrag.fragment_mut();
    let mut factory = arinsal_term::HeapReservation::new(&mut target, need);
    let arguments = erts_decode_dist_ext(None, &mut factory, edep, false).ok_or_else(badarg)?;
    to_owned(arguments).map_err(|_| badarg())
}

// Port of erts/emulator/beam/dist.c:2885 (erts_net_message, DOP_SPAWN_REQUEST), OTP-29.1.1.
fn handle_spawn_request(
    runtime: &'static crate::process::Runtime,
    handle: u64,
    parts: &[Term],
    mut edep: DistInput<'_>,
) -> Result<(), VmError> {
    let (ref_term, from_term, gl, mfa, opts) = (parts[1], parts[2], parts[3], parts[4], parts[5]);
    if !ctl_is_ref(ref_term) || ctl_is_internal_ref(ref_term) {
        return Err(badarg());
    }
    ctl_external_pid(from_term).ok_or_else(badarg)?;
    if !ctl_is_pid(gl) {
        return Err(badarg());
    }
    let mfa = arinsal_term::raw::Tuple::try_from(mfa).map_err(|_| badarg())?;
    if mfa.arity() != 3 {
        return Err(badarg());
    }
    let (Some(module), Some(function), Some(arity)) = (
        mfa.get(0).and_then(Term::as_atom),
        mfa.get(1).and_then(Term::as_atom),
        mfa.get(2).and_then(Term::as_small),
    ) else {
        return Err(badarg());
    };
    let (Some(mod_name), Some(fun_name)) =
        (global_atoms().text(module), global_atoms().text(function))
    else {
        return Err(badarg());
    };
    // The argument list, the payload (erts decodes it on the child's heap in
    // erts_internal:dist_spawn_init from `so.edep`).
    // The sequence fragment owns the control terms used below to finish the spawn request.
    let arguments = match &mut edep {
        DistInput::Stack(edep) => decode_spawn_arguments(edep)?,
        DistInput::Fragmented { external, .. } => {
            external.join_payload_fragments();
            decode_spawn_arguments(&mut **external)?
        }
    };
    let options = &to_owned(opts).map_err(|_| badarg())?;
    if Some(arity as u64) != list_owned_len(&arguments).map(|n| n as u64) {
        return Err(badarg());
    }
    let monitor = spawn_opts_want_monitor(options);
    let link = spawn_opts_want_link(options);
    let arg_list = match &arguments {
        OwnedTerm::Nil => Vec::new(),
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => elems.clone(),
        _ => return Err(badarg()),
    };
    let (_, _, mld) = elink::connection_of_handle(handle).ok_or_else(badarg)?;
    let monitor_origin =
        monitor.then(|| crate::proc_create::DistOrigin::new(from_term, ref_term, mld.clone()));
    let spawn_result = if spawn_opts_acceptable(options) {
        runtime.spawn_mfa_unscheduled(
            (mod_name, fun_name),
            &arg_list,
            link.then_some(&mld),
            monitor_origin,
            from_term,
            gl,
        )
    } else {
        Err(VmError::Unsupported("bad spawn options".into()))
    };
    // The child stays main-locked by this thread until the reply is sent (erl_create_process
    // sends the dist spawn reply before `erts_proc_unlock(p, locks & ERTS_PROC_LOCK_MAIN)`).
    let child_to_schedule = spawn_result.ok();
    let result = child_to_schedule.as_ref().map_or_else(
        || Term::atom(arinsal_term::atoms::BADOPT),
        |child| local_pid_term(child.pid()),
    );
    let flags = if child_to_schedule.is_some() {
        (i64::from(monitor) << 1) | i64::from(link)
    } else {
        0
    };
    // Port of erts/emulator/beam/dist.c:1875-1898 (erts_dsig_send_spawn_reply), OTP-29.1.1.
    let send_reply = || {
        let mut ctl = CtlHeap::new();
        let fields = [
            ref_term,
            from_term,
            Term::small(flags).ok_or_else(badarg)?,
            result,
        ];
        let reply = ctl.control(31, &fields)?;
        emit_control_message_on_handle(runtime, handle, reply, None)
    };
    let reply_result = send_reply();
    // erl_create_process: `schedule_process(p, state, 0)` whatever the reply's outcome.
    if let Some(child) = child_to_schedule {
        runtime.schedule_spawn(child)?;
    }
    reply_result
}

fn emit_control_message_on_handle(
    runtime: &crate::process::Runtime,
    handle: u64,
    control: Term,
    message: Option<Term>,
) -> Result<(), VmError> {
    let dep = node_tables::lock()
        .dep_by_handle(handle)
        .ok_or_else(badarg)?;
    emit_control_message_on_entry(runtime, &dep, handle, control, message)
}

/// Encode and queue a control message on `dep`'s connection while it still has `handle`;
/// only the entry lock is taken.
pub(crate) fn emit_control_message_on_entry(
    runtime: &crate::process::Runtime,
    dep: &node_tables::DistEntry,
    handle: u64,
    control: Term,
    message: Option<Term>,
) -> Result<(), VmError> {
    let mut entry = dep.lock();
    let state = entry
        .dist
        .as_mut()
        .filter(|state| state.handle == handle)
        .ok_or_else(badarg)?;
    let kick = dsig_send_no_proc_locked(state, control, message)?;
    drop(entry);
    dist_cmd_kick(runtime, kick);
    Ok(())
}

/// The `is_external_pid` arm of `link_opt` for a pid of another node: `erts_dsig_prepare` with
/// the scheduler's distribution state, then `erts_dsig_send_link`.
// Port of erts/emulator/beam/bif.c (link_opt: is_external_pid) and dist.c
// (erts_dsig_send_link), OTP-29.1.1.
pub(crate) fn link_remote(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    target: Term,
    priority: bool,
) -> Result<Term, VmError> {
    elink::link_external(process, ctx, dep, target, priority)
}

/// The `is_external_pid` arm of `unlink_1` for a pid of another node.
// Port of erts/emulator/beam/bif.c (unlink_1: is_external_pid) and dist.c
// (erts_dsig_send_unlink), OTP-29.1.1.
pub(crate) fn unlink_remote(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    target: Term,
) -> Result<Term, VmError> {
    elink::unlink_external(process, ctx, dep, target)
}

/// The `is_external_pid || is_external_ref` arm of `send_exit_signal_bif` for an id of another
/// node: dropped when the node is not alive or not connected, else `erts_dsig_send_exit2`.
// Port of erts/emulator/beam/bif.c (send_exit_signal_bif: is_external_pid) and dist.c
// (erts_dsig_send_exit2), OTP-29.1.1.
pub(crate) fn exit2_remote(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    target: Term,
    reason: Term,
    prio: bool,
) -> Result<DistSendResult, VmError> {
    if let DsigPrepare::Connected {
        connection_id,
        dflags,
        ..
    } = dsig_prepare(process, ctx, dep, true, true)?
    {
        let mut ctl = CtlHeap::new();
        if let Some((control, payload)) = dsig_send_exit2_ctl(
            &mut ctl,
            dflags,
            local_pid_term(ctx.pid()),
            target,
            reason,
            prio,
        )? {
            return queue_outgoing_with_options(
                process,
                ctx,
                dep,
                connection_id,
                control,
                payload,
                true,
                true,
            );
        }
    }
    Ok(DistSendResult::Queued)
}

/// The control message and payload of `erts_dsig_send_exit2`: `DOP_ALTACT_SIG_SEND` with
/// `ERTS_DOP_ALTACT_SIG_FLG_EXIT` for a priority or alias exit when the peer takes it, else
/// `DOP_PAYLOAD_EXIT2` / `DOP_EXIT2`; `None` drops an alias exit the peer cannot take.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_exit2), OTP-29.1.1.
fn dsig_send_exit2_ctl(
    ctl: &mut CtlHeap,
    dflags: u64,
    local: Term,
    remote: Term,
    reason: Term,
    prio: bool,
) -> Result<Option<(Term, Option<Term>)>, VmError> {
    const ERTS_DOP_ALTACT_SIG_FLG_PRIO: i64 = 1 << 0;
    const ERTS_DOP_ALTACT_SIG_FLG_ALIAS: i64 = 1 << 2;
    const ERTS_DOP_ALTACT_SIG_FLG_EXIT: i64 = 1 << 4;
    let alias = ctl_is_ref(remote);
    if (prio || alias) && dflags & node_tables::DFLAG_ALTACT_SIG != 0 {
        let mut fs = ERTS_DOP_ALTACT_SIG_FLG_EXIT;
        if alias {
            fs |= ERTS_DOP_ALTACT_SIG_FLG_ALIAS;
        }
        if prio {
            fs |= ERTS_DOP_ALTACT_SIG_FLG_PRIO;
        }
        let flags = Term::small(fs).ok_or_else(badarg)?;
        return Ok(Some((
            ctl.control(37, &[flags, local, remote])?,
            Some(reason),
        )));
    }
    if alias {
        // Not supported by the receiver node; drop it.
        return Ok(None);
    }
    Ok(Some(if dflags & node_tables::DFLAG_EXIT_PAYLOAD != 0 {
        (ctl.control(26, &[local, remote])?, Some(reason))
    } else {
        (ctl.control(8, &[local, remote, reason])?, None)
    }))
}

/// The `remote_process` arm of `monitor/2,3` (bif.c `monitor`): an external pid or
/// `{Name, Node}` of another node.
// Port of erts/emulator/beam/bif.c (monitor: remote_process) and dist.c:1528
// (erts_dsig_send_monitor), OTP-29.1.1.
pub(crate) fn monitor_remote(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    args: &[Term],
    dep: node_tables::DistEntryRef,
) -> Result<Term, VmError> {
    let target = args[1];
    let named = name_node_tuple(target);
    // Port of dist.c:1528 (erts_dsig_send_monitor), OTP-29.1.1.
    let (tag, alias_mode, priority) = crate::signals::monitor_options(args)?;
    // bif.c monitor: `{Name, Node}` on a node that is not alive is badarg.
    if named.is_some() && !node_tables::is_alive() {
        return Err(badarg());
    }
    let id = arinsal_sched::unique::next_ref_id();
    let reference = if alias_mode.is_some() {
        crate::signals::pid_reference(process, id, ctx.pid())?
    } else {
        crate::signals::reference(process, id)
    };
    // DOP_MONITOR_P ToProc is a pid or registered name atom (not {Name,Node}).
    let wire_target = named.map_or(target, |(name, _)| Term::atom(name));
    let name = named.and_then(|(name, _)| global_atoms().text(name));
    let info = crate::signals::monitor_info_for(tag, name)?;
    let prepared = dsig_prepare(process, ctx, &dep, true, true)?;
    let dist = match &prepared {
        DsigPrepare::Connected { mld, .. } => mld.clone(),
        DsigPrepare::NotAlive | DsigPrepare::NotConnected => {
            // bif.c monitor: erts_monitor_set_dead_dist.
            std::sync::Arc::new(crate::monitor_link::MonLnkDist::dead(dep.sysname.0))
        }
        DsigPrepare::WouldSuspend => unreachable!("monitor allows suspension"),
    };
    let runtime = process.runtime;
    // origin `other.item`: the external pid, or the node of a monitor by name.
    let remote = named.map_or(target, |(_, node)| Term::atom(node));
    let origin = emon::create_origin_or_down(
        runtime,
        process.heap.alloc_ix(),
        crate::natives::bif::prio_ml(
            crate::proc_create::monitor_reference(reference, alias_mode, false),
            priority,
        ),
        ctx.pid(),
        info,
        crate::proc_create::DistTarget::new(remote, dist),
    )?;
    process.monitors.insert(origin);
    // bif.c monitor `done:` (add_oflags & ERTS_ML_FLG_PRIO_ML).
    if priority {
        process.prio_item_added(crate::receive::PrioItemType::Monitor);
    }
    if let DsigPrepare::Connected { connection_id, .. } = prepared {
        let mut ctl = CtlHeap::new();
        let fields = [local_pid_term(ctx.pid()), wire_target, reference];
        let control = ctl.control(19, &fields)?;
        if dsig_send_ctl(process, ctx, &dep, connection_id, control)? == DsigSend::Yield {
            return Ok(crate::natives::bif::erts_bif_prep_yield_return(
                process, reference,
            ));
        }
    }
    Ok(reference)
}

/// Resolve the remote branch of `monitor` to the distribution entry `bif.c` uses.
pub(crate) fn monitor_dist_entry(term: Term) -> Option<node_tables::DistEntryRef> {
    let dep = if term.classify() == TermKind::Pid {
        node_tables::external_dist_entry(term)?
    } else {
        let (_, node) = name_node_tuple(term)?;
        node_tables::find_or_insert_dist_entry_atom(node)
    };
    (!dep.is_this()).then_some(dep)
}

/// An internal pid as a term; the dist encoder names it by `erts_this_node` (enc_pid).
pub(crate) fn local_pid_term(pid: Pid) -> Term {
    Term::from(pid)
}

/// `ctx->ctl_heap` of an `erts_dsig_send_*`: the heap its control message is built on. It
/// lives until the signal is encoded.
// Port of erts/emulator/beam/dist.h (ErtsDSigSendContext.ctl_heap), OTP-29.1.1.
pub(crate) struct CtlHeap(arinsal_term::VecHeap);

impl CtlHeap {
    pub(crate) fn new() -> Self {
        Self(arinsal_term::VecHeap::with_initial_chunk_words(32))
    }

    /// Place a datum Arinsal keeps as an [`OwnedTerm`] (a monitor reference, a spawn tag, a
    /// seq_trace token, a stored exit reason) on the control heap.
    pub(crate) fn owned(&mut self, term: &OwnedTerm) -> Result<Term, VmError> {
        from_owned(term, &mut self.0).map_err(|_| badarg())
    }

    /// An external pid term.
    /// The control tuple `{Op, Fields...}` (`TUPLEn(ctx->ctl_heap, make_small(DOP_*), ...)`).
    pub(crate) fn control(&mut self, op: i64, fields: &[Term]) -> Result<Term, VmError> {
        let mut tuple = Vec::with_capacity(fields.len() + 1);
        tuple.push(Term::small(op).ok_or_else(badarg)?);
        tuple.extend_from_slice(fields);
        TermBuilder::new(&mut self.0)
            .tuple(&tuple)
            .map_err(|_| badarg())
    }
}

/// The connection's `ctx->dflags` and the seq_trace part of `erts_dsig_send_msg`: with a token,
/// the sender's serial is bumped and the send is traced to `full_remote`; the token goes in the
/// control message when the peer can take it (`can_send_seqtrace_token`). A connection not yet
/// set up encodes with the pending entry's flags (`dep->dflags`, erts_dsig_prepare).
// Port of erts/emulator/beam/dist.c (erts_dsig_send_msg, seq_trace_update_serial,
// seq_trace_output SEQ_TRACE_SEND, can_send_seqtrace_token), OTP-29.1.1.
fn dsig_send_msg_token(
    process: &mut Process,
    dflags: u64,
    full_remote: Term,
    message: Term,
) -> Option<Term> {
    if !crate::seq_trace::has_token(process) {
        return None;
    }
    let token = crate::seq_trace::on_send(&raw mut *process, full_remote, message);
    crate::seq_trace::dist_token_for(token, dflags & node_tables::DFLAG_BIG_SEQTRACE_LABELS != 0)
}

/// Send to `remote` over the connection selected by `erts_dsig_prepare`.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_msg), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(crate) fn erts_dsig_send_msg(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    dep: &node_tables::DistEntryRef,
    connection_id: u32,
    dflags: u64,
    remote: Term,
    full_to: Term,
    message: Term,
    suspend: bool,
    prio: bool,
) -> Result<DistSendResult, VmError> {
    let token = dsig_send_msg_token(process, dflags, full_to, message);
    let mut ctl = CtlHeap::new();
    let control = dsig_send_msg_ctl(
        &mut ctl,
        dflags,
        local_pid_term(ctx.pid()),
        remote,
        token,
        prio,
    )?;
    queue_outgoing_with_options(
        process,
        ctx,
        dep,
        connection_id,
        control,
        Some(message),
        suspend,
        true,
    )
}

/// The control message of `erts_dsig_send_msg` for `remote` (an external pid or alias, or the
/// registered name of a `{Name, Node}` send): `DOP_ALTACT_SIG_SEND` for a priority or alias
/// message when the peer takes it, else `DOP_REG_SEND[_TT]`, `DOP_ALIAS_SEND[_TT]`,
/// `DOP_SEND_SENDER[_TT]` or `DOP_SEND[_TT]` with the empty cookie. `token` is set when it
/// goes in the control message (`can_send_seqtrace_token`).
// Port of erts/emulator/beam/dist.c (erts_dsig_send_msg), OTP-29.1.1.
fn dsig_send_msg_ctl(
    ctl: &mut CtlHeap,
    dflags: u64,
    sender: Term,
    remote: Term,
    token: Option<Term>,
    prio: bool,
) -> Result<Term, VmError> {
    const ERTS_DOP_ALTACT_SIG_FLG_PRIO: i64 = 1 << 0;
    const ERTS_DOP_ALTACT_SIG_FLG_TOKEN: i64 = 1 << 1;
    const ERTS_DOP_ALTACT_SIG_FLG_ALIAS: i64 = 1 << 2;
    const ERTS_DOP_ALTACT_SIG_FLG_NAME: i64 = 1 << 3;
    let alias = ctl_is_ref(remote);
    let name = remote.as_atom().is_some();
    let send_sender = dflags & node_tables::DFLAG_SEND_SENDER != 0;
    let (op, mut fields) = if (prio || alias) && dflags & node_tables::DFLAG_ALTACT_SIG != 0 {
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
        (
            37,
            vec![Term::small(fs).ok_or_else(badarg)?, sender, remote],
        )
    } else if name {
        (
            if token.is_some() { 16 } else { 6 },
            vec![sender, atom_term("")?, remote],
        )
    } else if alias {
        (if token.is_some() { 34 } else { 33 }, vec![sender, remote])
    } else if send_sender {
        (if token.is_some() { 23 } else { 22 }, vec![sender, remote])
    } else {
        (
            if token.is_some() { 12 } else { 2 },
            vec![atom_term("")?, remote],
        )
    };
    fields.extend(token);
    ctl.control(op, &fields)
}

/// An atom term (`am_*`) for a control message.
fn atom_term(name: &str) -> Result<Term, VmError> {
    global_atoms()
        .intern(name)
        .map(Term::atom)
        .map_err(|_| badarg())
}

/// The part of `ErtsDSigSendContext` that outlives the encode: the fragments not yet in the
/// distribution output queue, and the connection they belong to. It is the payload of the
/// magic binary a trapped send keeps in its `dsend_continue_trap/1` argument.
// Port of erts/emulator/beam/dist.h (ErtsDSigSendContext: dep, connection_id, obuf, fragments,
// no_suspend), OTP-29.1.1.
pub(crate) struct DsigSendContext {
    /// `ctx->dep`, kept referenced while the send is parked.
    dep: node_tables::DistEntryRef,
    /// `ctx->connection_id`: the connection the signal was encoded for.
    connection_id: u32,
    /// The encode phases while the send is in `ERTS_DSIG_SEND_PHASE_MSG_SIZE` ..
    /// `ERTS_DSIG_SEND_PHASE_FIN`, `None` once it reached `ERTS_DSIG_SEND_PHASE_SEND`.
    encode: Option<Box<DsigEncode>>,
    /// `ctx->obuf[0..ctx->fragments]`: the encoded fragments still to be enqueued, in order.
    fragments: VecDeque<ErtsDistOutputBuf>,
    /// `ctx->no_suspend`.
    no_suspend: bool,
    /// `ctx->no_trap`: every fragment is queued whatever the reductions.
    no_trap: bool,
    /// `ctx->return_term`: a process-heap term, kept valid by disabling garbage collection
    /// while the send is parked.
    return_term: Term,
}

arinsal_term::magic_payload!(
    crate::bif_traps::TrapContext<DsigSendContext> => dsig_send_context_destructor,
);

/// Exports the send context into an off-heap magic reference carried by the trap arguments.
// Port of erts/emulator/beam/dist.c:1417 (erts_dsend_export_trap_context), OTP-29.1.1.
pub(crate) fn erts_dsend_export_trap_context(process: &mut Process, ctx: DsigSendContext) -> Term {
    // sizeof(ErtsDSigSendContext) from dist.h, measured on the OTP-29.1.1 arm64 Darwin build.
    const ERTS_DSIG_SEND_CONTEXT_SIZE: usize = 536;
    // external.h: three ints, 2048 cix ints, then 2048 eight-byte-aligned atom/index pairs.
    const ERTS_ATOM_CACHE_MAP_SIZE: usize =
        (3_usize * 4 + 2048 * 4).next_multiple_of(8) + 2048 * 16;
    let state = arinsal_term::MagicBin::with_erts_payload_size_and_refn(
        crate::bif_traps::TrapContext::new(ctx),
        ERTS_DSIG_SEND_CONTEXT_SIZE + ERTS_ATOM_CACHE_MAP_SIZE,
        arinsal_sched::unique::next_ref_words(),
    );
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(&mut process.heap)).magic_ref(state)
}

impl DsigSendContext {
    /// `ctx->return_term = ...` of `erts_dsend_export_trap_context`.
    pub(crate) fn set_return_term(&mut self, term: Term) {
        self.return_term = term;
    }

    /// `ctx->return_term`.
    pub(crate) fn return_term(&self) -> Term {
        self.return_term
    }

    /// `erts_kill_dist_connection(ctx->dep, ctx->connection_id)` of a send that is too large.
    pub(crate) fn kill_connection(&self, runtime: &crate::process::Runtime) {
        let _ = kill_connection(runtime, &self.dep, self.connection_id);
    }
}

/// `ctx->reds = ERTS_BIF_REDS_LEFT(c_p) * TERM_TO_BINARY_LOOP_FACTOR`.
fn dsig_initial_reds(process: &Process) -> i64 {
    i64::from(process.heap.abi.fcalls.max(0)) * DSIG_LOOP_FACTOR
}

/// `BUMP_REDS(c_p, (initial_reds - ctx->reds) / TERM_TO_BINARY_LOOP_FACTOR)`.
fn dsig_bump_reds(process: &mut Process, initial_reds: i64, reds: i64) {
    let bump = ((initial_reds - reds) / DSIG_LOOP_FACTOR).clamp(0, i64::from(i32::MAX)) as i32;
    process.heap.abi.fcalls = process.heap.abi.fcalls.saturating_sub(bump).max(0);
}

impl std::fmt::Debug for DsigSendContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DsigSendContext")
            .field("fragments", &self.fragments.len())
            .finish()
    }
}

/// The result codes of `erts_dsig_send` that a sender acts on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DsigSend {
    /// `ERTS_DSIG_SEND_OK`.
    Ok,
    /// `ERTS_DSIG_SEND_YIELD`: everything is queued and the sender was suspended on the busy
    /// distribution entry.
    Yield,
    /// `ERTS_DSIG_SEND_CONTINUE`: fragments are left in the context.
    Continue,
}

/// `ERTS_DSIG_SEND_PHASE_SEND`: verify that the connection still exists, enqueue as many
/// fragments as the reductions and the busy limit allow, suspend the sender when the queue
/// is busy, and tell the controller (dist command of a port, `dist_data` of a process).
// Port of erts/emulator/beam/dist.c:3594-3760 (erts_dsig_send, ERTS_DSIG_SEND_PHASE_SEND),
// OTP-29.1.1. `reds` is `ctx->reds` in loop units; the caller bumps what was used.
fn dsig_send(
    process: &mut Process,
    ctx: &mut DsigSendContext,
    sender: Pid,
    reds: &mut i64,
) -> DsigSend {
    use arinsal_term::pflags::F_FRAGMENTED_SEND;

    let dep = ctx.dep.clone();
    let mut entry = dep.lock();
    let connection_ok = entry.state != node_tables::ConnState::Exiting
        && entry.state != node_tables::ConnState::Idle
        && entry.connection_id == ctx.connection_id;
    let Some(state) = entry.dist.as_mut().filter(|_| connection_ok) else {
        // Not the same connection as when we started; drop message.
        ctx.fragments.clear();
        process.heap.abi.flags &= !F_FRAGMENTED_SEND;
        return DsigSend::Ok;
    };
    let kick =
        dsig_send_enqueue_locked(state, &mut ctx.fragments, reds, ctx.no_trap, ctx.no_suspend);
    let busy = state.busy && !ctx.no_suspend;
    let cid = match state.port_id {
        Some(port_id) => crate::natives::erts_debug::DistCid::Port(port_id),
        None => crate::natives::erts_debug::DistCid::Pid(state.owner),
    };
    let mut suspended = false;
    let mut resume = None;
    if busy {
        // The queue lock is released around erts_suspend, then the busy flag is read again.
        drop(entry);
        let probe = process
            .signal_probe()
            .expect("erts_dsig_send runs in ctx->c_p");
        let scheduler = process
            .runtime
            .scheduler()
            .expect("a running sender has a scheduler");
        let plp = scheduler.erts_proclist_create(probe.erts_proc_inc_refc::<crate::Process>());
        // erts_suspend only: the BIF that gets ERTS_DSIG_SEND_YIELD gives up its slice
        // (ERTS_BIF_YIELD_RETURN), the exit continuation yields with BUMP_ALL_REDS.
        crate::suspend::suspend_self(process);
        suspended = true;
        let mut entry = dep.lock();
        match entry.dist.as_mut() {
            // Enqueue suspended process on dist entry (erts_proclist_store_last).
            Some(state) if state.busy => state.suspended.store_last(plp),
            // was busy, but isn't now
            _ => resume = Some(plp),
        }
    } else {
        drop(entry);
    }
    dist_cmd_kick(process.runtime, kick);
    let resume = resume.is_some_and(|plp| {
        // erts_resume(ctx->c_p, ERTS_PROC_LOCK_MAIN); erts_proclist_destroy(plp). The caller
        // still yields as if it suspended.
        crate::suspend::resume_self(process);
        drop(plp);
        true
    });
    // monitor_busy_dist_port(ctx->c_p, cid), with fragments left (ERTS_DSIG_SEND_CONTINUE) or
    // after suspending (ERTS_DSIG_SEND_YIELD), unless the entry was no longer busy.
    if !resume && (suspended || !ctx.fragments.is_empty()) {
        crate::natives::erts_debug::monitor_busy_dist_port(process, sender, cid);
    }
    if !ctx.fragments.is_empty() {
        process.heap.abi.flags |= F_FRAGMENTED_SEND;
        DsigSend::Continue
    } else {
        process.heap.abi.flags &= !F_FRAGMENTED_SEND;
        if suspended {
            DsigSend::Yield
        } else {
            DsigSend::Ok
        }
    }
}

/// What `ERTS_DSIG_SEND_PHASE_SEND` does once the entry is unlocked: schedule the dist
/// command of a port controller (`erts_schedule_dist_command`), or send `dist_data` to a
/// process controller that asked for it when its queue was empty (`notify_dist_data`).
#[derive(Clone, Copy, Debug)]
enum DistCmdKick {
    Port(Term),
    Notify(Pid),
    None,
}

/// The enqueue step of `ERTS_DSIG_SEND_PHASE_SEND` with the entry locked: the fragments that
/// fit the reductions and the busy limit go to the output queue (`update_qsizes`), the busy
/// flag is set at the limit.
// Port of erts/emulator/beam/dist.c:3612-3687 (erts_dsig_send, ERTS_DSIG_SEND_PHASE_SEND),
// OTP-29.1.1.
fn dsig_send_enqueue_locked(
    state: &mut node_tables::DistState,
    obufs: &mut VecDeque<ErtsDistOutputBuf>,
    reds: &mut i64,
    no_trap: bool,
    no_suspend: bool,
) -> DistCmdKick {
    let mut fragments = 0;
    let mut obsz = 0u64;
    while fragments < obufs.len()
        && ((*reds > 0 && state.pending_bytes + obsz < state.busy_limit) || no_trap || no_suspend)
    {
        if !no_trap && !no_suspend {
            *reds -= DSIG_FRAGMENT_REDS;
        }
        obsz += obufs[fragments].size() as u64;
        fragments += 1;
    }
    let empty_fill = state.pending_bytes == 0 && obsz > 0;
    state.pending_bytes += obsz;
    if state.pending_bytes >= state.busy_limit {
        state.busy = true;
    }
    state.output.extend(obufs.drain(..fragments));
    match state.port_id {
        Some(port_id) => {
            state.written = state.written.saturating_add(1);
            DistCmdKick::Port(port_id)
        }
        None if empty_fill && std::mem::take(&mut state.notify) => DistCmdKick::Notify(state.owner),
        None => DistCmdKick::None,
    }
}

/// Run the [`DistCmdKick`] of a send.
fn dist_cmd_kick(runtime: &crate::process::Runtime, kick: DistCmdKick) {
    match kick {
        DistCmdKick::Port(port_id) => flush_port_output(runtime, port_id),
        DistCmdKick::Notify(pid) => notify_dist_data(runtime, pid),
        DistCmdKick::None => (),
    }
}

/// `notify_dist_data`: an empty `dist_data` message from the system to the controller.
// Port of erts/emulator/beam/dist.c:3191 (notify_dist_data), OTP-29.1.1.
fn notify_dist_data(runtime: &crate::process::Runtime, pid: Pid) {
    let scheduler = runtime
        .scheduler_if_started()
        .expect("a distribution controller runs on a scheduler");
    // The controller can exit between releasing the entry lock and looking up the pid.
    let _ = scheduler.send(
        Term::atom(arinsal_term::atoms::SYSTEM),
        pid,
        Message::copy_from_infallible(Term::atom(arinsal_term::atoms::DIST_DATA)),
    );
}

/// `ctx->from` of `erts_dsig_prepare`: the sending process, or `am_undefined` without one. It
/// names the fragments of the signal (the sequence id of `DIST_FRAG_HEADER`).
// Port of erts/emulator/beam/dist.c (erts_dsig_prepare: `ctx->from = proc ?
// proc->common.id : am_undefined`), OTP-29.1.1.
pub(crate) fn dsig_from(sender: Option<Pid>) -> u64 {
    sender
        .and_then(Pid::to_term)
        .unwrap_or(Term::atom(arinsal_term::atoms::UNDEFINED))
        .word()
}

/// `erts_dsig_send` without a process (`ctx->c_p == NULL`: `no_trap` and `no_suspend`) on
/// a connected entry the caller holds locked: every phase runs to the end.
// Port of erts/emulator/beam/dist.c (erts_dsig_send, PHASE_INIT with `!ctx->c_p`),
// OTP-29.1.1.
fn dsig_send_no_proc_locked(
    state: &mut node_tables::DistState,
    control: Term,
    message: Option<Term>,
) -> Result<DistCmdKick, VmError> {
    let mut encode = DsigEncode::new(control, message, state.flags, dsig_from(None));
    let mut obufs: VecDeque<_> = node_tables::encode_no_trap(&mut encode, Some(&state.acmp))
        .map_err(|_| badarg())?
        .into();
    let mut reds = 0;
    Ok(dsig_send_enqueue_locked(
        state, &mut obufs, &mut reds, true, true,
    ))
}

/// `TERM_TO_BINARY_LOOP_FACTOR`: the loop units one reduction buys `erts_dsig_send`.
const DSIG_LOOP_FACTOR: i64 = 32;
/// The loop units `erts_dsig_send` charges per fragment it enqueues.
const DSIG_FRAGMENT_REDS: i64 = 10;

/// The outcome of `dsend_continue_trap/1`, mapped to what the trap does.
pub(crate) enum DsendContinue {
    /// `ERTS_DSIG_SEND_OK`: return the context's return term.
    Done,
    /// `ERTS_DSIG_SEND_YIELD`: `nosuspend` or `ERTS_BIF_YIELD_RETURN`.
    Yield { no_suspend: bool },
    /// `ERTS_DSIG_SEND_CONTINUE`: trap again.
    Continue,
    /// `ERTS_DSIG_SEND_TOO_LRG`: `system_limit`.
    TooLarge,
}

/// `dsend_continue_trap_1`: resume `erts_dsig_send` on the context of a parked send.
// Port of erts/emulator/beam/bif.c:2806-2840 (dsend_continue_trap_1), OTP-29.1.1.
pub(crate) fn dsend_continue(
    process: &mut Process,
    ctx: &mut DsigSendContext,
    sender: Pid,
) -> Result<DsendContinue, VmError> {
    // erts_dsig_send from ctx->phase on `ctx->reds = ERTS_BIF_REDS_LEFT(c_p) *
    // TERM_TO_BINARY_LOOP_FACTOR`, bumped on the process at `done`.
    let initial_reds = dsig_initial_reds(process);
    let mut reds = initial_reds;
    let result = dsend_continue_phases(process, ctx, sender, &mut reds);
    dsig_bump_reds(process, initial_reds, reds);
    result
}

// Port of erts/emulator/beam/dist.c:3339-3790 (erts_dsig_send from ctx->phase), OTP-29.1.1.
fn dsend_continue_phases(
    process: &mut Process,
    ctx: &mut DsigSendContext,
    sender: Pid,
    reds: &mut i64,
) -> Result<DsendContinue, VmError> {
    if let Some(encode) = ctx.encode.as_mut() {
        match encode.step(None, reds, ctx.no_trap).map_err(|_| badarg())? {
            DsigEncodeResult::Continue => return Ok(DsendContinue::Continue),
            DsigEncodeResult::TooLarge => return Ok(DsendContinue::TooLarge),
            DsigEncodeResult::Send => {
                ctx.fragments = encode.take_obufs().into();
                ctx.encode = None;
            }
        }
    }
    Ok(match dsig_send(process, ctx, sender, reds) {
        DsigSend::Ok => DsendContinue::Done,
        DsigSend::Yield => DsendContinue::Yield {
            no_suspend: ctx.no_suspend,
        },
        DsigSend::Continue => DsendContinue::Continue,
    })
}

/// Schedule the dist command task that drains the entry's queued buffers into its port.
///
/// Port of erts/emulator/beam/dist.c (erts_schedule_dist_command): the output goes out in
/// a `ERTS_PORT_TASK_DIST_CMD` task of the connection's port, at most one scheduled at a time
/// (`dep->dist_cmd_scheduled`, handle in `dep->dist_cmd`). An exiting entry gets the task to
/// terminate the port.
fn flush_port_output(runtime: &crate::process::Runtime, port_id: Term) {
    let Some(dep) = node_tables::port_dist_entry(runtime, port_id) else {
        return;
    };
    let mut entry = dep.lock();
    let Some(state) = entry
        .dist
        .as_mut()
        .filter(|state| state.port_id == Some(port_id))
    else {
        return;
    };
    // Port of erts/emulator/beam/dist.c (erts_schedule_dist_command), OTP-29.1.1.
    if !std::mem::replace(&mut state.flushing_output, true) {
        runtime.ports.lookup_raw(port_id, |port| {
            port.schedule_dist_cmd(&dep.dist_cmd);
        });
    }
}

/// Reductions of `erts_dist_command` (dist.c).
const ERTS_PORT_REDS_DIST_CMD_START: i64 = 5;
const ERTS_PORT_REDS_DIST_CMD_EXIT: i64 = 200;
const ERTS_PORT_REDS_MASK: i64 = 0x003f_ffff_ffff_ffff;

/// `ERTS_PORT_REDS_DIST_CMD_DATA(SZ)`: one reduction per KiB written, at least one.
// Port of erts/emulator/beam/dist.c (ERTS_PORT_REDS_DIST_CMD_DATA), OTP-29.1.1.
fn erts_port_reds_dist_cmd_data(size: usize) -> i64 {
    if size < 1 << 10 {
        1
    } else {
        ((size as i64) >> 10) & ERTS_PORT_REDS_MASK
    }
}

/// `dist_port_commandv`: one output buffer written to the connection's port as its I/O
/// vector, the binaries referenced. Returns the bytes written, whether the port is busy
/// now (`ERTS_PTS_FLG_BUSY_PORT`) and whether it is gone (`ERTS_PTS_FLG_EXIT`).
// Port of erts/emulator/beam/dist.c (dist_port_commandv), OTP-29.1.1.
fn dist_port_commandv(port: &crate::port::Port, obuf: ErtsDistOutputBuf) -> (usize, bool, bool) {
    let size = obuf.size();
    let mut eiov = crate::drv::CommandVector::new();
    eiov.extend(obuf.into_iov().into_iter().map(|iov| {
        let (bin, offset, len) = iov.into_parts();
        crate::drv::CommandPiece::Refc(
            crate::drv::RefcSegment::new(bin, offset, len)
                .expect("an I/O vector element lies inside its Binary"),
        )
    }));
    let Some(sock) = port.tcp_driver_data() else {
        return (size, false, true);
    };
    crate::inet_drv::dist_outputv(&sock, eiov);
    let flags = port.sched_flags();
    (
        size,
        flags & crate::drv::port_task::PTS_FLG_BUSY_PORT != 0,
        flags & crate::drv::port_task::PTS_FLG_EXIT != 0,
    )
}

/// `erts_atomic32_read_nob(&prt->sched.flags) & ERTS_PTS_FLG_BUSY_PORT`.
fn port_is_busy(handle: &crate::port::Port) -> bool {
    handle.sched_flags() & crate::drv::port_task::PTS_FLG_BUSY_PORT != 0
}

/// `erts_dist_command(prt, initial_reds)`: the connection port's task. An exiting entry
/// terminates the port (`killed`). Otherwise both queues are taken: the finalized queue is
/// written first unless the port is busy; the out queue is finalized and written buffer by
/// buffer, and when the port is (or becomes) busy only finalized into the finalized queue.
/// The task is scheduled again when the reductions run out (`reds <= 0`) with buffers left;
/// when everything queued has been written and the port is not busy, senders suspended on
/// the busy entry are resumed. Returns the reductions used, `initial_reds - reds`.
// Port of erts/emulator/beam/dist.c (erts_dist_command), OTP-29.1.1.
pub(crate) fn dist_cmd(
    runtime: &crate::process::Runtime,
    port: &crate::port::Port,
    initial_reds: i32,
) -> i32 {
    let port_id = port.id();
    let initial = i64::from(initial_reds);
    let mut reds = initial - ERTS_PORT_REDS_DIST_CMD_START;
    let ret = |reds: i64| {
        (initial - reds.max(i64::from(i32::MIN / 2))).clamp(0, i64::from(i32::MAX)) as i32
    };
    let Some(dep) = port.dist_entry() else {
        return ret(reds);
    };
    let mut port_busy = port_is_busy(port);
    let (mut oq, mut foq, flags, conn_handle) = {
        let mut entry = dep.lock();
        let exiting = entry.state == node_tables::ConnState::Exiting;
        let Some(state) = entry
            .dist
            .as_mut()
            .filter(|state| state.port_id == Some(port_id))
        else {
            return ret(reds);
        };
        // erts_atomic_set_mb(&dep->dist_cmd_scheduled, 0).
        state.flushing_output = false;
        if exiting {
            drop(entry);
            crate::port::erts_deliver_port_exit(
                port,
                port_id,
                Term::atom(arinsal_term::atoms::KILLED),
                false,
                true,
            );
            reds -= ERTS_PORT_REDS_DIST_CMD_EXIT;
            return ret(reds);
        }
        (
            std::mem::take(&mut state.output),
            std::mem::take(&mut state.finalized_out_queue),
            state.flags,
            state.handle,
        )
    };
    // `obufsize`: bytes removed from the queues (add_obuf_sizes / subtract_obuf_sizes
    // around a finalize that changes a buffer's size), subtracted from the queue size at
    // the end.
    let mut obufsize = 0i64;
    let mut exited = false;
    // Finalizes one buffer with the connection's output cache; `false` when finalize needs to
    // be restarted (`reds < 0`).
    let finalize = |ob: &mut ErtsDistOutputBuf, reds: &mut i64| -> bool {
        let result = {
            let mut entry = dep.lock();
            let Some(state) = entry.dist.as_mut() else {
                return true;
            };
            erts_encode_ext_dist_header_finalize(ob, &mut state.outgoing_cache, flags, reds)
        };
        if let DistHeaderFinalize::SpawnNotSupported(ctl) = result {
            transcode_spawn_notsup(runtime, conn_handle, &ctl);
        }
        *reds >= 0
    };
    let mut preempted = reds < 0;
    if !preempted && !port_busy && !foq.is_empty() {
        let mut preempt = false;
        while let Some(fob) = foq.pop_front() {
            obufsize += fob.size() as i64;
            let (size, busy, gone) = dist_port_commandv(port, fob);
            reds -= erts_port_reds_dist_cmd_data(size);
            port_busy = busy;
            exited = gone;
            preempt = reds < 0 || exited;
            if port_busy || preempt {
                break;
            }
        }
        preempted = preempt;
    }
    let mut resume = None;
    if !preempted {
        let mut finalize_only = port_busy;
        if !port_busy {
            let mut preempt = false;
            while !preempt && let Some(mut ob) = oq.pop_front() {
                let queued = ob.size() as i64;
                if !finalize(&mut ob, &mut reds) {
                    // Finalize needs to be restarted.
                    oq.push_front(ob);
                    preempt = true;
                    break;
                }
                obufsize += queued;
                let (size, busy, gone) = dist_port_commandv(port, ob);
                reds -= erts_port_reds_dist_cmd_data(size);
                port_busy = busy;
                exited = gone;
                preempt = reds <= 0 || exited;
                if port_busy && !oq.is_empty() && !preempt {
                    finalize_only = true;
                    break;
                }
            }
            if !finalize_only {
                // Preempt if not all buffers have been handled.
                if preempt && !oq.is_empty() {
                    preempted = true;
                } else {
                    resume = Some(());
                }
            }
        }
        if finalize_only && !oq.is_empty() {
            // finalize_only: the buffers are finalized now and written when the port is no
            // longer busy.
            while let Some(mut ob) = oq.pop_front() {
                obufsize += ob.size() as i64;
                let restart = !finalize(&mut ob, &mut reds);
                obufsize -= ob.size() as i64;
                if restart {
                    oq.push_front(ob);
                    break;
                }
                foq.push_back(ob);
            }
            if reds <= 0 {
                preempted = true;
            }
        }
    }
    let mut again = false;
    let resumed = {
        let mut entry = dep.lock();
        match entry
            .dist
            .as_mut()
            .filter(|state| state.port_id == Some(port_id))
        {
            None => Default::default(),
            Some(state) => {
                state.pending_bytes = state.pending_bytes.saturating_add_signed(-obufsize);
                if preempted && exited {
                    // The port died during the port command: the buffers taken go.
                    oq.clear();
                    foq.clear();
                } else if preempted {
                    // Unhandled buffers go back first in the out queue.
                    while let Some(ob) = oq.pop_back() {
                        state.output.push_front(ob);
                    }
                    again = true;
                }
                debug_assert!(state.finalized_out_queue.is_empty());
                state.finalized_out_queue = std::mem::take(&mut foq);
                // Everything that was buffered has been written: resume the senders of a
                // busy entry once the queue is below the busy limit.
                if resume.is_some()
                    && state.busy
                    && !port_busy
                    && state.pending_bytes < state.busy_limit
                {
                    state.busy = false;
                    std::mem::take(&mut state.suspended)
                } else {
                    Default::default()
                }
            }
        }
    };
    let resumed = resume_dist_senders(runtime, resumed);
    reds -= resumed as i64 * ERTS_PORT_REDS_DIST_CMD_RESUMED;
    if again {
        flush_port_output(runtime, port_id);
    }
    ret(reds)
}

/// `get_suspended_on_de(dep, ERTS_DE_QFLGS_ALL)` of a connection going down: the processes
/// suspended on the busy entry, resumed once the entry is unlocked (`erts_do_net_exits`).
// Port of erts/emulator/beam/dist.c (get_suspended_on_de; erts_do_net_exits), OTP-29.1.1.
fn get_suspended_on_de(
    entry: &mut node_tables::NodeEntry,
) -> arinsal_sched::ErtsProcList<crate::Process> {
    entry
        .dist
        .as_mut()
        .map(|state| {
            state.busy = false;
            std::mem::take(&mut state.suspended)
        })
        .unwrap_or_default()
}

/// `erts_resume_processes`: returns how many were resumed.
// Port of erts/emulator/beam/erl_process.c:9413 (erts_resume_processes), OTP-29.1.1.
fn resume_dist_senders(
    runtime: &crate::process::Runtime,
    senders: arinsal_sched::ErtsProcList<crate::Process>,
) -> usize {
    if senders.is_empty() {
        return 0;
    }
    runtime
        .scheduler()
        .expect("a dist entry outlives the scheduler")
        .erts_resume_processes(senders)
}

/// `erts_dist_port_not_busy`: the connection's port left the busy state (io.c set_busy_port);
/// the dist command task writes the finalized queue and resumes the senders suspended on the
/// entry once everything is written.
// Port of erts/emulator/beam/dist.c (erts_dist_port_not_busy), OTP-29.1.1.
pub(crate) fn erts_dist_port_not_busy(runtime: &crate::process::Runtime, port_id: Term) {
    flush_port_output(runtime, port_id);
}

/// The two atoms of a named process destination.
// Port of erts/emulator/beam/bif.c (do_send, arity-two atom tuple), OTP-29.1.1.
pub(crate) fn name_node_tuple(target: Term) -> Option<(Atom, Atom)> {
    let (name, node) = arinsal_term::raw::Tuple2::try_from(target).ok()?.pair();
    Some((name.as_atom()?, node.as_atom()?))
}

fn get_data_notification(
    ctx: &mut RunCtx<'_, crate::Process>,
    handle: Term,
) -> Result<Term, VmError> {
    let handler = with_dhandle(handle, ctx.pid(), true, |state| {
        if state.output.is_empty() {
            state.notify = true;
            Ok(None)
        } else {
            Ok(Some(state.owner))
        }
    })?;
    if let Some(handler) = handler {
        ctx.send(
            handler,
            Message::copy_from(Term::atom(arinsal_term::atoms::DIST_DATA))?,
        )
        .map_err(|error| VmError::Unsupported(format!("dist data notification: {error}")))?;
    }
    Ok(Term::atom(arinsal_term::atoms::OK))
}

fn input_handler(caller: Pid, handle: Term, handler: Term) -> Result<Term, VmError> {
    let handler = Pid::from_term(handler).ok_or_else(badarg)?;
    with_dhandle(handle, caller, true, |state| {
        state.input_handler = handler;
        Ok(())
    })?;
    Ok(Term::atom(arinsal_term::atoms::OK))
}

fn get_opt(caller: Pid, handle: Term, option: Term) -> Result<Term, VmError> {
    if atom_name(option).as_deref() != Some("get_size") {
        return Err(badarg());
    }
    let value = with_dhandle(handle, caller, true, |state| Ok(state.get_size))?;
    Ok(boolean(value))
}

fn set_opt(caller: Pid, handle: Term, option: Term, value: Term) -> Result<Term, VmError> {
    if atom_name(option).as_deref() != Some("get_size") {
        return Err(badarg());
    }
    let Some(value) = boolean_value(value) else {
        return Err(badarg());
    };
    let previous = with_dhandle(handle, caller, true, |state| {
        let previous = state.get_size;
        state.get_size = value;
        Ok(previous)
    })?;
    Ok(boolean(previous))
}

fn get_stat(process: &mut Process, handle: Term) -> Result<Term, VmError> {
    let caller = process.self_pid().ok_or_else(badarg)?;
    let (read, written, pending) = with_dhandle(handle, caller, false, |state| {
        Ok((state.read, state.written, state.pending_bytes))
    })?;
    tuple(
        process,
        vec![
            Term::atom(arinsal_term::atoms::OK),
            integer(read),
            integer(written),
            integer(pending),
        ],
    )
}

fn with_dhandle<R>(
    handle: Term,
    caller: Pid,
    require_owner: bool,
    f: impl FnOnce(&mut DistState) -> Result<R, VmError>,
) -> Result<R, VmError> {
    let (conn_id, entry_ref) = parse_dhandle(handle)?;
    let dep = node_tables::lock()
        .dep_by_dhandle(conn_id, entry_ref)
        .ok_or_else(badarg)?;
    let mut entry = dep.lock();
    let state = entry.dist.as_mut().ok_or_else(badarg)?;
    if require_owner && state.owner != caller {
        return Err(badarg());
    }
    f(state)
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

fn tuple(process: &mut Process, values: Vec<Term>) -> Result<Term, VmError> {
    TermBuilder::new(&mut process.heap)
        .tuple(&values)
        .map_err(|_| badarg())
}

fn atom_name(term: Term) -> Option<String> {
    global_atoms()
        .text(term.as_atom()?)
        .map(|name| name.to_string())
}

fn boolean(value: bool) -> Term {
    Term::atom(if value {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    })
}
fn boolean_value(term: Term) -> Option<bool> {
    match atom_name(term)?.as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}
fn integer(value: u64) -> Term {
    Term::small(value as i64).expect("controller statistic fits small int")
}
fn as_u64(term: &OwnedTerm) -> Option<u64> {
    match term {
        OwnedTerm::Int(value) if *value >= 0 => Some(*value as u64),
        OwnedTerm::BigInt(v) => v.to_u64(),
        _ => None,
    }
}
fn as_u32(term: &OwnedTerm) -> Option<u32> {
    as_u64(term).and_then(|value| u32::try_from(value).ok())
}
fn badarg() -> VmError {
    VmError::Freason(arinsal_term::exc::EXC_BADARG)
}

/// `node/0`: `erts_this_node->sysname`.
// Port of erts/emulator/beam/dist.c (node_0), OTP-29.1.1.
pub(crate) extern "C" fn node_0(
    _c_p: *mut arinsal_beamasm::ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::native_hooks::raw(crate::natives::node::node_0_term())
}

/// `node/1`.
// Port of erts/emulator/beam/dist.c (node_1), OTP-29.1.1.
pub(crate) extern "C" fn node_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [term] = crate::bif_table::bif_args::<1>(reg);
    // Port of erts/emulator/beam/dist.c:6219-6225 (node_1): BIF_ERROR(BIF_P, BADARG) for a
    // term that is not a node container. `i_bif` calls this with no `c_p->current`.
    match crate::natives::node::node(term) {
        Ok(name) => crate::native_hooks::raw(name),
        Err(_) => crate::natives::bif::bif_badarg(c_p),
    }
}

fn caller_pid(process: &Process) -> Result<Pid, VmError> {
    process.self_pid().ok_or_else(badarg)
}

/// `erlang:dist_get_stat/1`.
// Port of erts/emulator/beam/dist.c:4489 (dist_get_stat_1), OTP-29.1.1.
pub(crate) extern "C" fn dist_get_stat_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, [handle]| get_stat(process, handle))
}

/// `erlang:dist_ctrl_get_opt/2`.
// Port of erts/emulator/beam/dist.c:4452 (dist_ctrl_get_opt_2), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_get_opt_2(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, [handle, option]| {
        get_opt(caller_pid(process)?, handle, option)
    })
}

/// `erlang:dist_ctrl_set_opt/3`.
// Port of erts/emulator/beam/dist.c:4408 (dist_ctrl_set_opt_3), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_set_opt_3(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, [handle, option, value]| {
        set_opt(caller_pid(process)?, handle, option, value)
    })
}

/// `erts_internal:get_dflags/0`.
// Port of erts/emulator/beam/dist.c:5543 (erts_internal_get_dflags_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_get_dflags_0(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, []| get_dflags(process))
}

/// `erts_internal:get_creation/0`.
// Port of erts/emulator/beam/dist.c:5571 (erts_internal_get_creation_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_get_creation_0(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |_, []| get_creation())
}

/// `erts_internal:new_connection/1`.
// Port of erts/emulator/beam/dist.c:5588 (erts_internal_new_connection_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_new_connection_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, [node]| new_connection(process, node))
}

/// `erts_internal:abort_pending_connection/2`.
// Port of erts/emulator/beam/dist.c:5693 (erts_internal_abort_pending_connection_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_abort_pending_connection_2(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, [node, dhandle]| {
        abort_pending_connection(process, node, dhandle)
    })
}

/// `erts_internal:create_dist_channel/3`.
// Port of erts/emulator/beam/dist.c:5127 (erts_internal_create_dist_channel_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_create_dist_channel_3(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |_vm, process, ctx, args: [Term; 3]| {
        create_channel(process, ctx, &args)
    })
}

/// `net_kernel:dflag_unicode_io/1`.
// Port of erts/emulator/beam/dist.c:6670 (net_kernel_dflag_unicode_io_1), OTP-29.1.1.
pub(crate) extern "C" fn net_kernel_dflag_unicode_io_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |_, [pid]| {
        if pid.as_pid().is_some() {
            return Ok(Term::atom(arinsal_term::atoms::TRUE));
        }
        let identity = match pid.identity() {
            Some(arinsal_term::Identity::Pid { node, .. }) => global_atoms().text(node),
            _ => return Err(badarg()),
        };
        let node = identity.unwrap_or("nonode@nohost");
        Ok(Term::atom(if node_tables::lock().pid_unicode_io(node) {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        }))
    })
}

/// `erlang:dist_ctrl_input_handler/2`.
// Port of erts/emulator/beam/dist.c:4532 (dist_ctrl_input_handler_2), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_input_handler_2(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_process(c_p, reg, i, |process, [handle, handler]| {
        input_handler(caller_pid(process)?, handle, handler)
    })
}

/// `erlang:dist_ctrl_get_data_notification/1`.
// Port of erts/emulator/beam/dist.c:4272 (dist_ctrl_get_data_notification_1), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_get_data_notification_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    crate::natives::bif::bif_sched(c_p, reg, i, |_vm, _process, ctx, [handle]| {
        get_data_notification(ctx, handle)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_tables::DistState;
    use similar_asserts::assert_eq;

    const SEND_TO_MISSING_NODES: &str = r#"
-module(dist_missing_send_diff).
-export([run/0]).
run() ->
    Small = {unregistered_small, node()} ! small,
    Big = {unregistered_big, node()} ! lists:duplicate(4096, payload),
    Remote = {'unregistered_remote', abc@boromir} ! remote_payload,
    ExportFun = [fun blipp:blapp/7],
    MissingNode = {dummy, dummy@dummy} ! ExportFun,
    {Small, length(Big), Remote, MissingNode}.
"#;

    #[test]
    fn sends_to_missing_registered_names_match_otp() {
        let Ok(reference) = arinsal_difftest::RefErl::start() else {
            eprintln!(
                "erl unavailable; skipping missing distribution destination differential test"
            );
            return;
        };
        let beam = reference
            .compile_named("dist_missing_send_diff", SEND_TO_MISSING_NODES, &[])
            .unwrap();
        reference.load("dist_missing_send_diff", &beam).unwrap();
        let expected = reference.call("dist_missing_send_diff", "run", &[]);
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let actual = vm
            .eval_scheduled("dist_missing_send_diff", "run", &[], 2)
            .unwrap();
        assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual.term));
    }

    #[test]
    fn dist_state_starts_empty_with_connection_caches() {
        let state = DistState::new(11, Pid::new(1, 2), 0);
        assert!(state.output.is_empty());
        assert_eq!(state.pending_bytes, 0);
        assert_eq!(state.incoming_cache.get(0), None);
        assert_eq!(state.outgoing_cache.out(0), None);
    }

    fn heap_term(heap: &mut arinsal_term::VecHeap, term: &OwnedTerm) -> Term {
        from_owned(term, heap).unwrap()
    }

    /// Queue a signal as a send without a process does.
    fn queue(state: &mut DistState, control: Term, message: Option<Term>) {
        dsig_send_no_proc_locked(state, control, message).unwrap();
    }

    /// Take the next output buffer and finalize it as the output path does.
    fn pop_wire(state: &mut DistState) -> Vec<u8> {
        let mut packet = state.output.pop_front().unwrap();
        erts_encode_ext_dist_header_finalize(
            &mut packet,
            &mut state.outgoing_cache,
            state.flags,
            &mut 0,
        );
        packet.to_vec()
    }

    #[test]
    fn dist_output_encodes_distribution_header_and_send_control() {
        arinsal_difftest::start_test_allocators();
        let mut state = DistState::new(11, Pid::new(1, 2), node_tables::DFLAG_DIST_DEFAULT);
        let mut heap = arinsal_term::VecHeap::new();
        let control_owned = OwnedTerm::tuple(vec![
            OwnedTerm::Int(2),
            OwnedTerm::Atom("from@host".into()),
            OwnedTerm::Atom("to@host".into()),
        ]);
        let control = heap_term(&mut heap, &control_owned);
        let message = heap_term(&mut heap, &OwnedTerm::Int(9));
        queue(&mut state, control, Some(message));
        let packet = pop_wire(&mut state);
        assert_eq!(&packet[..3], &[131, 68, 2]);
        let mut cache = arinsal_etf::AtomCache::new();
        let decoded = arinsal_etf::decode_dist_packet(&packet, &mut cache).unwrap();
        let terms = arinsal_etf::decode_dist_payload(&decoded).unwrap();
        assert_eq!(terms[0], control_owned);
        assert_eq!(terms[1], OwnedTerm::Int(9));
        // The second signal finds both atoms in the connection's cache: no atom text.
        queue(&mut state, control, Some(message));
        let again = pop_wire(&mut state);
        assert!(again.len() < packet.len());
        let decoded = arinsal_etf::decode_dist_packet(&again, &mut cache).unwrap();
        assert_eq!(
            arinsal_etf::decode_dist_payload(&decoded).unwrap()[0],
            control_owned
        );
    }

    #[test]
    fn dist_output_without_header_flags_is_pass_through() {
        arinsal_difftest::start_test_allocators();
        let mut state = DistState::new(11, Pid::new(1, 2), 0);
        let mut heap = arinsal_term::VecHeap::new();
        let control = heap_term(
            &mut heap,
            &OwnedTerm::tuple(vec![OwnedTerm::Int(2), OwnedTerm::Atom("a".into())]),
        );
        let message = heap_term(&mut heap, &OwnedTerm::Int(9));
        queue(&mut state, control, Some(message));
        let packet = pop_wire(&mut state);
        assert_eq!(
            packet,
            vec![112, 131, 104, 2, 97, 2, 119, 1, b'a', 131, 97, 9]
        );
    }

    #[test]
    fn dist_pending_signal_is_finalized_with_the_connection_flags() {
        arinsal_difftest::start_test_allocators();
        let mut heap = arinsal_term::VecHeap::new();
        let control = heap_term(
            &mut heap,
            &OwnedTerm::tuple(vec![OwnedTerm::Int(2), OwnedTerm::Atom("a".into())]),
        );
        let mut packet = node_tables::encode_pending(control, None, dsig_from(None)).unwrap();
        assert_eq!(
            erts_encode_ext_dist_header_finalize(
                &mut packet,
                &mut Default::default(),
                node_tables::DFLAG_DIST_DEFAULT,
                &mut 0
            ),
            DistHeaderFinalize::Done
        );
        assert_eq!(
            packet.to_vec(),
            vec![131, 68, 0, 104, 2, 97, 2, 119, 1, b'a']
        );
    }

    #[test]
    fn dist_queue_accounts_for_pending_bytes() {
        arinsal_difftest::start_test_allocators();
        let mut state = DistState::new(12, Pid::new(1, 0), 0);
        let mut heap = arinsal_term::VecHeap::new();
        let control = heap_term(&mut heap, &OwnedTerm::tuple(vec![OwnedTerm::Int(2)]));
        queue(&mut state, control, None);
        assert_eq!(
            state.pending_bytes,
            state.output.front().unwrap().size() as u64
        );
    }

    #[test]
    fn dist_get_size_option_accepts_only_booleans() {
        arinsal_difftest::start_test_allocators();
        assert_eq!(
            boolean_value(Term::atom(arinsal_term::atoms::TRUE)),
            Some(true)
        );
        assert_eq!(
            boolean_value(Term::atom(arinsal_term::atoms::FALSE)),
            Some(false)
        );
        assert_eq!(boolean_value(Term::atom(arinsal_term::atoms::OK)), None);
    }

    #[test]
    fn dist_cached_round_trip_costs_by_payload_size() {
        arinsal_difftest::start_test_allocators();
        use std::time::Instant;

        for size in [0_usize, 32, 128, 1024] {
            let message = OwnedTerm::Binary(vec![0x5a; size]);
            let control = OwnedTerm::tuple(vec![
                OwnedTerm::Int(2),
                OwnedTerm::Pid {
                    node: "peer@localhost".into(),
                    id: 17,
                    serial: 3,
                    creation: 4,
                },
                OwnedTerm::Pid {
                    node: "local@localhost".into(),
                    id: 29,
                    serial: 5,
                    creation: 4,
                },
            ]);
            let mut outgoing = arinsal_etf::AtomCache::new();
            let first =
                arinsal_etf::encode_dist_packet_terms(&[&control, &message], &mut outgoing, None);
            let mut input = arinsal_etf::AtomCache::new();
            let _ = arinsal_etf::decode_dist_packet(&first, &mut input).unwrap();
            let iterations = 200;
            let encode_started = Instant::now();
            for _ in 0..iterations {
                let _packet = arinsal_etf::encode_dist_packet_terms(
                    &[&control, &message],
                    &mut outgoing,
                    None,
                );
            }
            let encode_ns = encode_started.elapsed().as_nanos() / iterations;
            let packet =
                arinsal_etf::encode_dist_packet_terms(&[&control, &message], &mut outgoing, None);
            let _decoded = arinsal_etf::decode_dist_packet(&packet, &mut input).unwrap();
            let decode_started = Instant::now();
            for _ in 0..iterations {
                let decoded = arinsal_etf::decode_dist_packet(&packet, &mut input).unwrap();
                assert_eq!(arinsal_etf::decode_dist_payload(&decoded).unwrap().len(), 2);
            }
            let decode_ns = decode_started.elapsed().as_nanos() / iterations;
            eprintln!("dist payload={size} bytes encode_ns={encode_ns} decode_ns={decode_ns}");
            assert!(!first.is_empty());
        }
    }
}
