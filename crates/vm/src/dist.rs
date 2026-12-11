//! Distribution controller state and the VM side of the controller BIFs.
//!
//! Control tuples and packet framing follow `erts/emulator/beam/dist.c` in
//! OTP-29.1.1. Socket ownership remains in Erlang's distribution modules.

use crate::Pid;
use crate::Process;
use crate::monitor_link::{MonLnkDist, MonLnkDistPtr};
use crate::natives::bif::{erts_bif_prep_error, erts_bif_yield_ret};
use crate::node_tables;
use crate::process::{Message, MessageNode};
use arinsal_alloc::raw::BinaryView;
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_external::dist::{
    DistHeaderFinalize, ErtsDistOutputBuf, ErtsDistOutputBufMut, ErtsDistOutputQueue,
};
use arinsal_term::dist_ext::{ErtsDistExternal, ErtsDistExternalData};
use arinsal_term::raw::Tuple;
use arinsal_term::{
    Atom, ErtsCodePtr, TemporaryHeapFactory, Term, TermBuilder, TermKind, global_atoms,
};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicI64, Ordering};

mod dsig;
mod elink;
mod emon;
pub(crate) mod raw;
pub(crate) use dsig::{
    DsigPrep, DsigSendRes, DspLock, ErtsDSigSendContext, TERM_TO_BINARY_LOOP_FACTOR,
    dsend_continue, dsig_send_ctl, erts_dsend_export_trap_context, erts_dsig_prepare,
    erts_dsig_send,
};
pub(crate) use elink::{
    proc_exit_handle_dist_link, proc_exit_handle_link, reply_dist_unlink_ack,
    send_link_exit_noconnection,
};
pub(crate) use emon::{
    DemonitorRes, RemoteObject, demonitor_dist_proc, dist_demonitor_origin,
    erts_proc_exit_dist_demonitor, handle_dist_demonitor, insert_spawn_child_monitor,
    proc_exit_handle_dist_monitor, proc_exit_handle_target, release_origin, remote_object,
};

/// Build the `erts_dflags` global literal.
// Port of erts/emulator/beam/dist.c:1155-1185 (init_dist), OTP-29.1.1. Guarded by a `Once`
// because a VM can boot more than once in one process.
pub(crate) fn init_dist_dflags_record() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let mut build = arinsal_term::global_literal_allocate(7);
        let record = arinsal_term::TermBuilder::new(&mut build).tuple(&[
            Term::atom(arinsal_term::atoms::ERTS_DFLAGS),
            integer(node_tables::DFLAG_DIST_DEFAULT),
            integer(node_tables::DFLAG_DIST_MANDATORY),
            integer(node_tables::DFLAG_DIST_ADDABLE),
            integer(node_tables::DFLAG_DIST_REJECTABLE),
            integer(node_tables::DFLAG_DIST_STRICT_ORDER),
        ]);
        arinsal_term::set_global_dflags_record(build.register(record));
    });
}

/// Port of erts/emulator/beam/dist.c:5543 (erts_internal_get_dflags_0), OTP-29.1.1.
fn get_dflags(p: &mut crate::CP<'_>) -> Term {
    let mask = !node_tables::test_remove_dflags(None);
    if mask == u64::MAX {
        return arinsal_term::global_dflags_record();
    }
    tuple(
        p,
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
fn get_creation() -> Term {
    let creation = node_tables::this_node().1;
    if creation == 0 {
        Term::atom(arinsal_term::atoms::UNDEFINED)
    } else {
        integer(u64::from(creation))
    }
}

/// `is_node_name_atom(a)`: returns `Some(atom)` when `a` is an atom naming `name@host`.
// Port of erts/emulator/beam/dist.c:815-851 (is_node_name, is_node_name_atom), OTP-29.1.1.
fn is_node_name_atom(term: Term) -> Option<Atom> {
    let atom = term.as_atom()?;
    let text = global_atoms().text(atom)?;
    let bytes = text.as_bytes();
    let mut pos = 0;
    let mut c = 0u8;
    while pos < bytes.len() {
        c = bytes[pos];
        pos += 1;
        if !(c == b'-' || c == b'_' || c.is_ascii_alphanumeric()) {
            break;
        }
    }
    if c != b'@' || pos < 2 || pos == bytes.len() {
        return None;
    }
    if bytes[pos..].contains(&b'@') {
        return None;
    }
    Some(atom)
}

/// Port of erts/emulator/beam/dist.c:5588 (erts_internal_new_connection_1), OTP-29.1.1.
fn new_connection(p: &mut crate::CP<'_>, node: Term) -> Term {
    let Some(node_atom) = is_node_name_atom(node) else {
        return badarg(p);
    };
    let Some((dep, conn_id)) = node_tables::new_connection(node_atom) else {
        return badarg(p);
    };
    node_tables::erts_make_dhandle(p, &dep, conn_id)
}

/// Port of erts/emulator/beam/dist.c:5693 (erts_internal_abort_pending_connection_2), OTP-29.1.1.
fn abort_pending_connection(p: &mut crate::CP<'_>, node: Term, dhandle: Term) -> Term {
    let Some(node_atom) = node.as_atom() else {
        return badarg(p);
    };
    let Some((dep, conn_id)) = parse_dhandle(dhandle) else {
        return badarg(p);
    };
    if !node_tables::find_dist_entry(node_atom).is_some_and(|found| found.ptr_eq(&dep))
        || dep.is_this()
    {
        return badarg(p);
    }
    let (not_connected, reds) = abort_pending_connection_locally(&dep, conn_id);
    if reds > 0 {
        bump_reds(p, i32::try_from(reds).unwrap_or(i32::MAX));
    }
    boolean(not_connected)
}

/// Resolve a `{ConnId, MagicRef}` dhandle to its `(DistEntryRef, ConnId)`.
// Port of erts/emulator/beam/erl_node_tables.c:382 (erts_dhandle_to_dist_entry), OTP-29.1.1.
fn parse_dhandle(term: Term) -> Option<(node_tables::DistEntryRef, u32)> {
    node_tables::dhandle_to_dist_entry(term)
}

/// The argument of `setup_connection_distctrl`.
// Port of erts/emulator/beam/dist.c:5108 (ErtsSetupConnDistCtrl), OTP-29.1.1.
pub(crate) struct SetupConnDistCtrl {
    dep: node_tables::DistEntryRef,
    node: Term,
    dflags: u64,
    creation: u32,
    setup_pid: Pid,
    net_kernel: crate::ProcRef,
}

// Port of erts/emulator/beam/dist.c:5127 (erts_internal_create_dist_channel_3), OTP-29.1.1:
// failures are returned as the atoms `badarg` / `system_limit`, which erlang:setnode/3 raises.
fn create_channel(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let caller = p
        .process()
        .self_pid()
        .expect("a distribution controller has a pid");
    let badarg_res = Term::atom(arinsal_term::atoms::BADARG);
    // `net_kernel` must be the true net_kernel (ERTS_PROC_GET_DIST_ENTRY == this entry).
    let Some(net_kernel) = global_atoms()
        .get("net_kernel")
        .and_then(|name| crate::register::erts_whereis_process(name, crate::ProcRef::clone))
    else {
        return badarg_res;
    };
    if !node_tables::is_alive() {
        return badarg_res;
    }
    // Node name...
    let Some(node_atom) = is_node_name_atom(args[0]) else {
        return badarg_res;
    };
    // Distribution controller...
    let port_controller = if args[1].is_port() {
        Some(args[1])
    } else if args[1].is_pid() {
        None
    } else {
        return badarg_res;
    };
    let Ok(options) = arinsal_term::raw::Tuple2::try_from(args[2]) else {
        return badarg_res;
    };
    let (flags_term, creation_term) = options.pair();
    // Dist flags... Creation...
    let (Some(flags), Some(creation)) = (
        arinsal_arith::big::term_to_uint(flags_term),
        arinsal_arith::big::term_to_uint(creation_term).and_then(|v| u32::try_from(v).ok()),
    ) else {
        return badarg_res;
    };
    if flags & node_tables::DFLAG_DIST_MANDATORY != node_tables::DFLAG_DIST_MANDATORY {
        return badarg_res;
    }
    // erts_find_or_insert_dist_entry
    let dep = node_tables::find_or_insert_dist_entry(node_atom);
    if dep.is_this() {
        return badarg_res;
    }
    let (res_tag, res) = match port_controller {
        None => {
            let Some(ctrlr) = Pid::from_term(args[1]) else {
                return badarg_res;
            };
            {
                let mut entry = dep.rwlock();
                if entry.rest.pending_nodedown {
                    return suspend_nodeup(p, &mut entry, args);
                }
            }
            let scdc = SetupConnDistCtrl {
                dep,
                node: args[0],
                dflags: flags,
                creation,
                setup_pid: caller,
                net_kernel,
            };
            if ctrlr == caller {
                let res = setup_connection_distctrl(
                    p.as_ptr(),
                    Some(crate::process::RpcArg::SetupConnDistCtrl(scdc)),
                    None,
                    None,
                );
                // BUMP_REDS(BIF_P, 5)
                bump_reds(p, 5);
                if res == Term::atom(arinsal_term::atoms::BADARG) {
                    return badarg_res;
                }
                (arinsal_term::atoms::OK, res)
            } else {
                let Some(res) = crate::process::erts_proc_sig_send_rpc_request(
                    p.as_ptr(),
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
            let mut entry = dep.rwlock();
            if entry.state != node_tables::ConnState::Pending {
                return badarg_res;
            }
            // erts_id2port_sflgs(.., ERTS_PORT_SFLGS_INVALID_LOOKUP): a live port, not
            // exiting, whose driver has ERL_DRV_FLAG_SOFT_BUSY and no distribution entry; the
            // driver's `outputv` or `output` becomes `dep->send`.
            let send = crate::port::erts_port()
                .lookup_raw(port_id, |pp| {
                    let ok = pp.accepts_signals()
                        && pp.driver().flags() & crate::port::ERL_DRV_FLAG_SOFT_BUSY != 0
                        && pp.dist_entry().is_none();
                    ok.then(|| -> DistSend {
                        if pp.driver().has_outputv() {
                            dist_port_commandv
                        } else {
                            dist_port_command
                        }
                    })
                })
                .flatten();
            let Some(send) = send else {
                return badarg_res;
            };
            if dep.cid() != Term::NIL {
                return badarg_res;
            }
            if entry.rest.pending_nodedown {
                return suspend_nodeup(p, &mut entry, args);
            }
            let conn_id = dep.connection_id();
            // dist.c:5297-5300: the DISTRIBUTION flag, then ERTS_PRTSD_DIST_ENTRY and
            // ERTS_PRTSD_CONN_ID.
            crate::port::erts_port().lookup_raw(port_id, |port| {
                port.set_distribution(true);
                port.set_dist_entry(Some(dep.clone()), conn_id);
            });
            entry.rest.send = Some(send);
            if !setup_connection_epiloge_rwunlock(
                p.as_ptr(),
                &dep,
                entry,
                args[1],
                args[0],
                flags,
                creation,
                caller,
                net_kernel,
            ) {
                // dist.c:5316-5318.
                crate::port::erts_port().lookup_raw(port_id, |port| {
                    port.set_distribution(false);
                    port.set_dist_entry(None, 0);
                });
                return badarg_res;
            }
            (
                arinsal_term::atoms::OK,
                node_tables::erts_make_dhandle(p, &dep, conn_id),
            )
        }
    };
    tuple(p, vec![Term::atom(res_tag), res])
}

// Port of erts/emulator/beam/dist.c (erts_internal_create_dist_channel_3, suspend),
// OTP-29.1.1.
fn suspend_nodeup(
    p: &mut crate::CP<'_>,
    entry: &mut node_tables::DeWriteLock<'_>,
    args: &[Term],
) -> Term {
    debug_assert!(entry.rest.suspended_nodeup.is_none());
    p.process().erts_suspend();
    entry.rest.suspended_nodeup = Some(crate::SuspendedProcess::retain(&p.proc_ptr()));
    erts_bif_yield_ret(
        p,
        crate::bif_table::BIF_ERTS_INTERNAL_CREATE_DIST_CHANNEL_3,
        args,
    )
}

use crate::natives::bif::bump_reds;

/// `no_caches`: the atom caches allocated by `create_cache`, for `erts_dist_cache_size`.
// Port of erts/emulator/beam/dist.c:210 (no_caches), OTP-29.1.1.
static NO_CACHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `dep->cache`: a fresh atom cache for the connection being set up.
// Port of erts/emulator/beam/dist.c (create_cache), OTP-29.1.1.
fn create_cache(dep: &node_tables::DistEntry, entry: &mut node_tables::DeWriteLock<'_>) {
    debug_assert_eq!(dep.cid(), Term::NIL);
    debug_assert!(entry.cache.is_none());
    entry.cache = Some(Box::default());
    NO_CACHES.fetch_add(1, Ordering::Relaxed);
}

/// `delete_cache(cache)`: free a connection's atom cache taken off its entry.
// Port of erts/emulator/beam/dist.c (delete_cache), OTP-29.1.1.
fn delete_cache(cache: Option<Box<node_tables::ErtsDistCache>>) {
    if let Some(cache) = cache {
        drop(cache);
        debug_assert!(NO_CACHES.load(Ordering::Relaxed) > 0);
        NO_CACHES.fetch_sub(1, Ordering::Relaxed);
    }
}

/// `erts_dist_cache_size()`: the bytes of all allocated atom caches.
// Port of erts/emulator/beam/dist.c (erts_dist_cache_size), OTP-29.1.1.
pub(crate) fn erts_dist_cache_size() -> usize {
    NO_CACHES.load(Ordering::SeqCst) * std::mem::size_of::<node_tables::ErtsDistCache>()
}

/// Commit a pending connection to controller `ctrlr`: notify net_kernel, then connect the entry,
/// output what was queued while pending and send the nodeup messages. `false` (`success == 0`)
/// when net_kernel is gone. The entry lock is released.
// Port of erts/emulator/beam/dist.c:5385 (setup_connection_epiloge_rwunlock), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn setup_connection_epiloge_rwunlock(
    c_p: *mut Process,
    dep: &node_tables::DistEntry,
    mut entry: node_tables::DeWriteLock<'_>,
    ctrlr: Term,
    node: Term,
    flags: u64,
    creation: u32,
    setup_pid: Pid,
    net_kernel: crate::ProcRef,
) -> bool {
    // Notify net_kernel about the new dist controller...
    if !notify_dist_ctrlr(net_kernel, ctrlr, node, setup_pid) {
        return false;
    }
    entry.rest.creation = creation;
    debug_assert!(ctrlr.is_port() || ctrlr.is_pid());
    debug_assert_eq!(entry.state, node_tables::ConnState::Pending);
    if flags & arinsal_external::dist::DFLAG_DIST_HDR_ATOM_CACHE != 0 {
        create_cache(dep, &mut entry);
    }
    node_tables::erts_set_dist_entry_connected(dep, &mut entry, ctrlr, flags);
    let conn_id = dep.connection_id();
    // The signals queued while pending stay in `dep->out_queue` as encoded;
    // erts_encode_ext_dist_header_finalize transcodes them when they are output.
    let mut notify_proc = None;
    if dep.total_qsize.load(Ordering::Relaxed) != 0 {
        if dep.cid().is_port() {
            erts_schedule_dist_command(dep, dep.cid());
        } else if dep.notify.load(Ordering::Acquire) && dep.notify.swap(false, Ordering::SeqCst) {
            notify_proc = Pid::from_term(dep.cid());
        }
    }
    drop(entry);
    if let Some(handler) = notify_proc {
        notify_dist_data(Some(&crate::CP::bif_p(c_p.cast())), handler);
    }
    node_tables::inc_no_nodes();
    let node_type = Term::atom(if flags & node_tables::DFLAG_PUBLISHED != 0 {
        arinsal_term::atoms::VISIBLE
    } else {
        arinsal_term::atoms::HIDDEN
    });
    node_tables::send_nodes_mon_msgs(
        Term::atom(arinsal_term::atoms::NODEUP),
        node,
        conn_id,
        node_type,
        Term::NIL,
    );
    true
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
    let p = &mut crate::CP::bif_p(c_p.cast());
    if p.process().proc_state().load(Ordering::Acquire) & crate::psflg::EXITING != 0 {
        return badarg_res;
    }
    let entry = scdcp.dep.rwlock();
    if entry.state != node_tables::ConnState::Pending {
        return badarg_res;
    }
    let conn_id = scdcp.dep.connection_id();
    if scdcp.dep.cid() != Term::NIL {
        return badarg_res;
    }
    // ERTS_PROC_GET_DIST_ENTRY(c_p): net_kernel (erts_this_dist_entry) or a controller.
    if crate::proc_create::raw::has_process_dist_entry(c_p) {
        return badarg_res;
    }
    crate::proc_create::raw::set_process_dist_entry(c_p, Some(scdcp.dep.clone()));
    // Only for distribution ports.
    entry.rest.send = None;
    if let Some(redsp) = redsp {
        *redsp = 5;
    }
    let ctrlr = p
        .pid()
        .to_term()
        .expect("a process executing a distribution request has a representable pid");
    let connected = setup_connection_epiloge_rwunlock(
        c_p,
        &scdcp.dep,
        entry,
        ctrlr,
        scdcp.node,
        scdcp.dflags,
        scdcp.creation,
        scdcp.setup_pid,
        scdcp.net_kernel,
    );
    if !connected {
        crate::proc_create::raw::set_process_dist_entry(c_p, None);
        return badarg_res;
    }
    let Some(bpp) = bpp else {
        // called directly...
        return node_tables::erts_make_dhandle(p, &scdcp.dep, conn_id);
    };
    // *bpp = new_message_buffer(ERTS_DHANDLE_SIZE)
    let mut bp =
        arinsal_term::message::MessageHeapBlock::with_words(node_tables::ERTS_DHANDLE_SIZE);
    let dhandle = node_tables::erts_build_dhandle(&mut bp, &scdcp.dep, conn_id);
    *bpp = Some(bp);
    dhandle
}

/// Notify the live net_kernel and release the lookup reference before connecting the entry.
// Port of erts/emulator/beam/dist.c:5385 (setup_connection_epiloge_rwunlock), OTP-29.1.1.
fn notify_dist_ctrlr(net_kernel: crate::ProcRef, ctrlr: Term, node: Term, setup_pid: Pid) -> bool {
    let mut msgq = net_kernel.erts_proc_lock_msgq();
    if net_kernel.proc_state().load(Ordering::Relaxed) & crate::psflg::EXITING != 0
        || crate::proc_create::raw::erts_psd_get_ptr(
            net_kernel.psd(),
            crate::proc_create::raw::ERTS_PSD_DIST_ENTRY,
        )
        .addr()
            != arinsal_term::this_node_dist_entry_addr()
    {
        return false;
    }

    let from = Term::atom(arinsal_term::atoms::SYSTEM);
    Message::alloc_message_heap(
        &net_kernel,
        None,
        from,
        5,
        |heap| {
            TermBuilder::new(heap).tuple4(
                Term::atom(arinsal_term::atoms::DIST_CTRLR),
                ctrlr,
                node,
                setup_pid.into(),
            )
        },
        |message, locks| {
            let message = arinsal_term::erl_proc_sig_queue::ErtsSignalRun::new(message, 1);
            net_kernel.queue_messages(from, message, Some(&mut msgq), locks, None);
        },
    );
    true
}

// Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_1), OTP-29.1.1.
pub(crate) fn get_data(p: &mut crate::CP<'_>, handle: Term) -> Term {
    // Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_1): the buffer is finalized for
    // the connection's flags when taken (erts_encode_ext_dist_header_finalize); senders
    // suspended on the busy queue resume once it is below half the busy limit.
    // `initial_reds = ERTS_BIF_REDS_LEFT(BIF_P)`; the call returns with
    // `BIF_RET2(res, initial_reds - reds)`.
    let initial_reds = i64::from(p.heap().abi.fcalls);
    let mut reds = initial_reds;
    let (dep, conn_id) = match proc_dist_entry_dhandle(p, handle) {
        Ok(found) => found,
        Err(exc) => return erts_bif_prep_error(p, exc),
    };
    // `obufsize` / `ignore_obufsize`: bytes removed from the queue, subtracted from
    // `total_qsize` / `qsize` before returning; negative when the finalize grew the buffer.
    let (mut obufsize, mut ignore_obufsize) = (0i64, 0i64);
    let guard = dep.rlock();
    let entry = &guard;
    if dep.connection_id() != conn_id {
        drop(guard);
        return badarg(p);
    }
    if entry.state == node_tables::ConnState::Exiting {
        return Term::atom(arinsal_term::atoms::NONE);
    }
    debug_assert_eq!(
        Some(dep.cid()),
        p.process().self_pid().and_then(Pid::to_term)
    );
    let taken = entry.rest.tmp_out_queue.with(|tmp_out_queue| {
        if tmp_out_queue.is_empty() && dep.total_qsize.load(Ordering::Acquire) > 0 {
            *tmp_out_queue = std::mem::take(&mut dep.qlock().out_queue);
        }
        let mut obuf = tmp_out_queue.front_mut()?;
        add_obuf_sizes(&obuf, &mut obufsize, &mut ignore_obufsize);
        let finalize = entry.with_out_cache(|cache| obuf.finalize(cache, entry.dflags, &mut reds));
        subtract_obuf_sizes(&obuf, &mut obufsize, &mut ignore_obufsize);
        if reds < 0 {
            return Some(None);
        }
        let packet = tmp_out_queue
            .pop_front()
            .expect("the front buffer was finalized");
        Some(Some((finalize, packet)))
    });
    let (finalize, mut packet) = match taken {
        None => return Term::atom(arinsal_term::atoms::NONE),
        Some(Some(taken)) => taken,
        Some(None) => {
            // Finalize needs to be restarted.
            drop(guard);
            if obufsize != 0 {
                let q = dep.qlock();
                update_qsizes(&dep, &q, None, None, -obufsize, -ignore_obufsize);
            }
            // ERTS_BIF_YIELD1(BIF_TRAP_EXPORT(BIF_dist_ctrl_get_data_1), BIF_P, BIF_ARG_1).
            return erts_bif_yield_ret(
                p,
                crate::bif_table::BIF_ERLANG_DIST_CTRL_GET_DATA_1,
                &[handle],
            );
        }
    };
    dep.out.fetch_add(1, Ordering::Relaxed);
    let sized = entry.rest.opts.with(|opts| *opts) & node_tables::ERTS_DIST_CTRL_OPT_GET_SIZE != 0;
    drop(guard);
    if let DistHeaderFinalize::SpawnNotSupported(ctl) = finalize {
        transcode_spawn_notsup(&dep, &ctl);
    }
    let size = packet.size();
    // The returned binaries take over the references held in the I/O vector.
    let elems = packet.take_iov();
    let mut hsz = (2 + ERL_REFC_BITS_SIZE) * elems.len();
    if sized {
        hsz += 3;
    }
    let mut hp = arinsal_term::HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = arinsal_term::TermBuilder::new(&mut hp);
    let mut parts = Vec::with_capacity(elems.len());
    for elem in elems {
        let (bin, base, len) = elem.into_parts();
        parts.push(builder.wrap_refc_bitstring(bin, base, 0, len * 8));
    }
    let list = builder.list_from_slice(&parts);
    add_obuf_sizes(&packet, &mut obufsize, &mut ignore_obufsize);
    let resume = {
        let mut q = dep.qlock();
        let mut qsize = 0;
        update_qsizes(
            &dep,
            &q,
            None,
            Some(&mut qsize),
            -obufsize,
            -ignore_obufsize,
        );
        if qsize >= erts_dist_buf_busy_limit() / 2
            || de_qflags_read(&dep) & node_tables::ERTS_DE_QFLG_BUSY == 0
        {
            Default::default()
        } else {
            get_suspended_on_de(&dep, &mut q, node_tables::ERTS_DE_QFLG_BUSY)
        }
    };
    let resumed = resume_dist_senders(resume);
    reds -= resumed as i64 * ERTS_PORT_REDS_DIST_CMD_RESUMED;
    let result = if sized {
        let size = Term::small(size as i64).expect("a packet size is a small");
        builder.tuple2(size, list)
    } else {
        list
    };
    drop(hp);
    drop(packet);
    bump_reds(p, i32::try_from(initial_reds - reds).unwrap_or(i32::MAX));
    result
}

/// Reductions per process resumed when a dist queue drains (dist.c).
const ERTS_PORT_REDS_DIST_CMD_RESUMED: i64 = 5;

/// `ERL_REFC_BITS_SIZE` (erl_bits.h): the heap words of a BinRef and its SubBits.
pub(crate) const ERL_REFC_BITS_SIZE: usize = 3 + 5;

/// `dist_ctrl_put_data_trap`: `erts_internal:dist_ctrl_put_data/2`, which flattens an I/O
/// list and calls `dist_ctrl_put_data/2` again with a binary.
// Port of erts/emulator/beam/dist.c:193 (dist_ctrl_put_data_trap), OTP-29.1.1.
static DIST_CTRL_PUT_DATA_TRAP: crate::export::ExportPtr = crate::export::ExportPtr::new();

/// `dmonitor_node_trap`: `erlang:dmonitor_node/3`, which `monitor_node/3` traps to when the
/// connection must be set up first.
// Port of erts/emulator/beam/dist.c:1146 (dmonitor_node_trap), OTP-29.1.1.
static DMONITOR_NODE_TRAP: crate::export::ExportPtr = crate::export::ExportPtr::new();

/// `dmonitor_node_trap = trap_function(am_dmonitor_node, 3)`.
pub(crate) fn dmonitor_node_trap() -> &'static arinsal_term::ExportEntry {
    DMONITOR_NODE_TRAP.get()
}

/// The trap exports `init_dist` puts, in its order, then its hidden `spawn_request_yield`.
// Port of erts/emulator/beam/dist.c:1146-1152 (init_dist), OTP-29.1.1.
pub(crate) fn init_dist_trap_exports() {
    crate::export::export_put_into(&DMONITOR_NODE_TRAP, "erlang", "dmonitor_node", 3);
    crate::export::export_put_into(
        &DIST_CTRL_PUT_DATA_TRAP,
        "erts_internal",
        "dist_ctrl_put_data",
        2,
    );
    crate::natives::erl_bif_dist::init_trap_exports();
}

// Port of erts/emulator/beam/dist.c (dist_ctrl_put_data_2), OTP-29.1.1.
pub(crate) fn put_data(p: &mut crate::CP<'_>, handle: Term, data: Term) -> Term {
    if data.classify() == TermKind::List {
        let trap = DIST_CTRL_PUT_DATA_TRAP.get();
        return crate::natives::bif::erts_bif_prep_trap_ret(p, trap, &[handle, data]);
    }
    let Some((dep, conn_id)) = parse_dhandle(handle) else {
        return badarg(p);
    };
    let self_id = p.process().self_pid().and_then(Pid::to_term);
    if Some(dep.input_handler.load(Ordering::Relaxed)) != self_id.map(Term::word) {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_NOTSUP);
    }
    dep.in_.fetch_add(1, Ordering::Relaxed);
    if data.classify() != TermKind::Bitstring {
        if data == Term::NIL {
            return Term::atom(arinsal_term::atoms::OK);
        }
        return badarg(p);
    }
    let pinned = arinsal_term::raw::erts_pin_bitstring(data);
    if !pinned.size.is_multiple_of(8) {
        return badarg(p);
    }
    let binp = if pinned.offset.is_multiple_of(8) {
        arinsal_term::raw::pinned_bitstring_binary(&data)
    } else {
        None
    };
    if arinsal_term::erl_bits::with_aligned_bytes(data, |bytes| {
        let process = p.process();
        process.erts_proc_unlock_main();
        // erts_net_message: an empty binary is a tick.
        if !bytes.is_empty() {
            net_message_bytes(&dep, conn_id, binp, bytes);
        }
        process.erts_proc_lock_main();
        bump_reds(p, 5);
    })
    .is_none()
    {
        return badarg(p);
    }
    Term::atom(arinsal_term::atoms::OK)
}

/// `erts_net_message` of the bytes of one packet: `erts_prepare_dist_ext` (a closed or
/// replaced connection drops the packet), the header decode and fragment reassembly, then
/// the signal. Decode failures take the connection down.
// Port of erts/emulator/beam/dist.c (erts_net_message) and external.c
// (erts_prepare_dist_ext), OTP-29.1.1.
fn net_message_bytes(
    dep: &node_tables::DistEntry,
    connection_id: u32,
    bin: Option<BinaryView<'_>>,
    bytes: &[u8],
) {
    use arinsal_external::external_dist::{
        ErtsPrepDistExt, erts_decode_dist_ext_size, erts_prepare_dist_ext,
    };
    use raw::{DistFragment, DistSeqNode};
    let mut ede_data = ErtsDistExternalData::zeroed();
    let (mut ede, frag_cont) =
        match erts_prepare_dist_ext(&mut ede_data, bytes, bin, dep, connection_id) {
            // Connection not alive; ignore signal.
            ErtsPrepDistExt::Closed => return,
            ErtsPrepDistExt::Failed => return erts_kill_dist_connection(dep, connection_id),
            ErtsPrepDistExt::Success(ede) => (ede, false),
            ErtsPrepDistExt::FragCont(ede) => (ede, true),
        };
    let mld = ede.mld();
    if !frag_cont {
        let Ok(ctl_len) = usize::try_from(erts_decode_dist_ext_size(&mut ede, true, false)) else {
            return erts_kill_dist_connection(dep, connection_id);
        };
        if ede.data().seq_id == 0 {
            return erts_net_message(
                dep,
                connection_id,
                DistInput::Stack(ctl_len, ede),
                mld.expect("ede.mld of a pending or connected entry"),
            );
        }

        // dist.c:2114–2133 publishes the node under the read lock, then fills its tail.
        let Some(seq) = DistSeqNode::allocate(ctl_len, &ede) else {
            return erts_kill_dist_connection(dep, connection_id);
        };
        let entry = dep.rlock();
        if entry.state != node_tables::ConnState::Connected
            || dep.connection_id() != ede.connection_id
            || !entry.rest.sequences.with(|sequences| sequences.insert(seq))
        {
            DistSeqNode::free_message_buffer(seq);
            drop(entry);
            return erts_kill_dist_connection(dep, connection_id);
        }
        drop(entry);

        if DistSeqNode::copy_first_fragment(seq, &ede) {
            return;
        }
        // The first fragment was also the last. Reacquire the lock and look it up.
    }

    let fragment = {
        let entry = dep.rlock();
        if entry.state != node_tables::ConnState::Connected
            || dep.connection_id() != ede.connection_id
        {
            DistFragment::DataError
        } else {
            entry
                .rest
                .sequences
                .with(|sequences| sequences.finish_fragment(ede.data(), frag_cont))
        }
    };
    match fragment {
        DistFragment::Complete { ctl_len, external } => erts_net_message(
            dep,
            connection_id,
            DistInput::Fragmented { ctl_len, external },
            mld.expect("ede.mld of a pending or connected entry"),
        ),
        DistFragment::Pending => {}
        DistFragment::DataError => erts_kill_dist_connection(dep, connection_id),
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

/// `DIST_CTL_DEFAULT_SIZE`: words of the stack heap a control message is decoded into.
// Port of erts/emulator/beam/dist.c, OTP-29.1.1.
const DIST_CTL_DEFAULT_SIZE: usize = 64;

/// `erts_net_message(prt, dep, conn_id, ...)`: one complete distribution signal from either
/// input path (the port controller or `erlang:dist_ctrl_put_data/2`). The control message is
/// decoded into a temporary heap; a message, an exit reason or a monitor-exit reason in the
/// payload is passed on still encoded (`ErtsDistExternal`) and decoded by the receiver. An
/// invalid signal takes the connection down (`invalid_message` / `decode_error` /
/// `data_error`: `erts_kill_dist_connection`).
// Port of erts/emulator/beam/dist.c (erts_net_message), OTP-29.1.1.
fn erts_net_message(
    dep: &node_tables::DistEntry,
    connection_id: u32,
    packet: DistInput<'_>,
    mld: MonLnkDistPtr,
) {
    if net_message(dep, connection_id, packet, mld).is_none() {
        erts_kill_dist_connection(dep, connection_id);
    }
}

/// The body of [`erts_net_message`]; `None` is `erts_net_message`'s `-1`: an invalid signal.
// Port of erts/emulator/beam/dist.c (erts_net_message), OTP-29.1.1.
fn net_message(
    dep: &node_tables::DistEntry,
    conn_id: u32,
    mut edep: DistInput<'_>,
    mld: MonLnkDistPtr,
) -> Option<()> {
    use arinsal_external::external_dist::erts_decode_dist_ext;
    // `DeclareTmpHeapNoproc(ctl_default, DIST_CTL_DEFAULT_SIZE)`; the decoded control terms
    // live in `factory` until the signal has been dispatched.
    let mut ctl_default = [const { MaybeUninit::<u64>::uninit() }; DIST_CTL_DEFAULT_SIZE];
    let mut factory;
    let arg = match &mut edep {
        DistInput::Stack(ctl_len, edep) => {
            let ctl_len = *ctl_len;
            factory = if ctl_len > DIST_CTL_DEFAULT_SIZE {
                TemporaryHeapFactory::with_alloc_block(ctl_len, ErtsAlcType::DCTRL_BUF)
            } else {
                TemporaryHeapFactory::tmp_init(&mut ctl_default[..ctl_len], ErtsAlcType::DCTRL_BUF)
            };
            erts_decode_dist_ext(
                &mut arinsal_term::HeapReservation::new(&mut factory, ctl_len),
                edep,
                true,
            )
        }
        DistInput::Fragmented { ctl_len, external } => raw::decode_control(external, *ctl_len),
    }?;
    let mut edep = Some(edep);
    let result = dispatch_dist_control(dep, conn_id, arg, &mut edep, mld);
    if result.is_none() {
        // dist.c erts_net_message `invalid_message`: format the decoded control before
        // its temporary heap or reassembly fragment is released on the way to `data_error`.
        let mut text = b"Invalid distribution message: ".to_vec();
        arinsal_arith::printf_term::erts_printf_t(&mut text, arg, 200);
        crate::utils::send_error_to_logger_bytes_nogl(&text);
    }
    result
}

// Port of erts/emulator/beam/dist.c (erts_net_message, control dispatch), OTP-29.1.1.
fn dispatch_dist_control(
    dep: &node_tables::DistEntry,
    conn_id: u32,
    arg: Term,
    edep: &mut Option<DistInput<'_>>,
    mld: MonLnkDistPtr,
) -> Option<()> {
    // `tuple_val(arg)`: the header is separate, so `get(i)` reads erts' `tuple[i + 1]`.
    let tuple = Tuple::try_from(arg).ok()?;
    let arity = tuple.arity();
    let op = tuple.get(0)?.as_small()?;
    const FLG_PRIO: u64 = 1 << 0;
    const FLG_TOKEN: u64 = 1 << 1;
    const FLG_ALIAS: u64 = 1 << 2;
    const FLG_NAME: u64 = 1 << 3;
    const FLG_EXIT: u64 = 1 << 4;
    // `is_external_pid(from) && dep == external_pid_dist_entry(from)`.
    let dep_pid = |term: Term| ctl_external_pid(term).filter(|sysname| *sysname == dep.sysname);
    let sched = crate::erl_process::erts_scheduler();
    let mut take_edep = || edep.take().expect("undispatched distribution input");
    match op {
        // DOP_LINK {1, From, To}
        1 => {
            if arity != 3 {
                return None;
            }
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            dep_pid(from)?;
            if ctl_external_pid(to).is_some() && !ctl_is_this_node(to) {
                return None;
            }
            elink::incoming_link(mld, from, to)?;
        }
        // DOP_UNLINK: the new link protocol is mandatory as of OTP 26.
        4 => return None,
        // DOP_GROUP_LEADER {7, Leader, Member}.
        // Port of erts/emulator/beam/dist.c:2872 (erts_net_message), OTP-29.1.1.
        7 => {
            if arity != 3 {
                return None;
            }
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            if !ctl_is_pid(from) || !ctl_is_pid(to) {
                return None;
            }
            if let Some(to) = ctl_internal_pid(to) {
                crate::erl_proc_sig_queue::erts_proc_sig_send_group_leader(
                    None,
                    to,
                    from,
                    Term::NIL,
                );
            }
        }
        // DOP_UNLINK_ID {35, Id, From, To}, DOP_UNLINK_ID_ACK {36, Id, From, To}
        35 | 36 => {
            if arity != 4 {
                return None;
            }
            let id = ctl_u64(tuple.get(1)?)?;
            if op == 35 && id == 0 {
                return None;
            }
            let from = tuple.get(2)?;
            dep_pid(from)?;
            // erts tests `erts_this_dist_entry == external_pid_dist_entry(from)` here, which
            // never holds for a pid of `dep`; an external `to` is an invalid message.
            let to = ctl_internal_pid(tuple.get(3)?)?;
            elink::incoming_unlink(dep, conn_id, id, from, to, op == 36);
        }
        // DOP_MONITOR_P {19, Watcher, Watched, Ref}, DOP_DEMONITOR_P {20, ..}
        19 | 20 => {
            if arity != 4 {
                return None;
            }
            let (watcher, watched, reference) = (tuple.get(1)?, tuple.get(2)?, tuple.get(3)?);
            if op == 19 {
                dep_pid(watcher)?;
                if !ctl_is_ref(reference) {
                    return None;
                }
                emon::incoming_monitor(mld, watcher, watched, reference)?;
            } else {
                if !ctl_is_ref(reference) {
                    return None;
                }
                dep_pid(watcher)?;
                emon::incoming_demonitor(mld, watcher, watched, reference)?;
            }
        }
        // DOP_REG_SEND {6, From, '', ToName}, DOP_REG_SEND_TT {16, From, '', ToName, Token}
        6 | 16 => {
            if (op == 16 && arity != 5) || (op == 6 && arity != 4) {
                return None;
            }
            let (from, to) = (tuple.get(1)?, tuple.get(3)?);
            if !ctl_is_pid(from) {
                return None;
            }
            let name = to.as_atom()?;
            crate::register::erts_whereis_process(name, |rp| {
                let token = if op == 16 {
                    tuple.get(4).expect("DOP_REG_SEND_TT has arity 5")
                } else {
                    Term::NIL
                };
                crate::process::erts_queue_dist_message(sched, rp, take_edep(), token, from);
            });
        }
        // DOP_SEND {2, '', To}, DOP_SEND_SENDER {22, From, To}, DOP_SEND_TT {12, '', To, Token},
        // DOP_SEND_SENDER_TT {23, From, To, Token}
        2 | 22 | 12 | 23 => {
            let tt = matches!(op, 12 | 23);
            if arity != if tt { 4 } else { 3 } {
                return None;
            }
            let token = if tt { tuple.get(3)? } else { Term::NIL };
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            if !ctl_is_pid(to) {
                return None;
            }
            // `erts_proc_lookup(to)`: an external pid names no local process.
            if let Some(pid) = ctl_internal_pid(to) {
                sched.with_proc_lookup_raw(pid, |rp| {
                    if rp.proc_state().load(Ordering::Acquire) & crate::psflg::EXITING == 0 {
                        crate::process::erts_queue_dist_message(
                            sched,
                            rp,
                            take_edep(),
                            token,
                            from,
                        );
                    }
                });
            }
        }
        // DOP_ALIAS_SEND {33, From, Alias}, DOP_ALIAS_SEND_TT {34, From, Alias, Token}
        33 | 34 => {
            if arity != if op == 34 { 4 } else { 3 } {
                return None;
            }
            let token = if op == 34 { tuple.get(3)? } else { Term::NIL };
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            if !ctl_is_ref(to) {
                return None;
            }
            erts_proc_sig_send_dist_altact_msg(from, to, take_edep(), token, false);
        }
        // DOP_ALTACT_SIG_SEND {37, Flags, SenderPid, To} | {37, Flags, SenderPid, To, Token}
        37 => {
            if arity < 4 {
                return None;
            }
            let flags = ctl_altact_flags(tuple.get(1)?)?;
            let from = tuple.get(2)?;
            if !ctl_is_pid(from) {
                return None;
            }
            let mut to = tuple.get(3)?;
            let token = if flags & FLG_TOKEN == 0 {
                Term::NIL
            } else if arity < 5 {
                return None;
            } else {
                tuple.get(4)?
            };
            if flags & FLG_ALIAS != 0 {
                if !ctl_is_ref(to) || flags & FLG_NAME != 0 {
                    return None;
                }
            } else if flags & FLG_NAME != 0 {
                let name = to.as_atom()?;
                match crate::register::whereis_proc(None, name) {
                    Some(pid) => to = Term::from(pid),
                    // No such process registered; drop message.
                    None => return Some(()),
                }
            } else if !ctl_is_pid(to) {
                return None;
            }
            let prio = flags & FLG_PRIO != 0;
            if flags & FLG_EXIT != 0 {
                // erts_proc_sig_send_dist_exit(dep, from, to, edep, ede_hfrag, THE_NON_VALUE,
                // token, prio).
                crate::process::erts_proc_sig_send_dist_exit(
                    dep.sysname,
                    from,
                    to,
                    Some(take_edep()),
                    Term::NON_VALUE,
                    token,
                    prio,
                );
            } else {
                erts_proc_sig_send_dist_altact_msg(from, to, take_edep(), token, prio);
            }
        }
        // DOP_MONITOR_P_EXIT {21, Watched, Watcher, Ref, Reason},
        // DOP_PAYLOAD_MONITOR_P_EXIT {28, Watched, Watcher, Ref}:
        // erts_proc_sig_send_dist_monitor_down.
        21 | 28 => {
            if arity != if op == 28 { 4 } else { 5 } {
                return None;
            }
            let (watched, watcher, reference) = (tuple.get(1)?, tuple.get(2)?, tuple.get(3)?);
            if !ctl_is_ref(reference) {
                return None;
            }
            let watched_pid = ctl_external_pid(watched);
            if watched_pid.is_none() && watched.as_atom().is_none() {
                return None;
            }
            let Some(watcher) = ctl_internal_pid(watcher) else {
                if ctl_external_pid(watcher).is_some() && ctl_is_this_node(watcher) {
                    // Monitored process not alive.
                    return Some(());
                }
                return None;
            };
            if !sched.erts_proc_lookup(watcher) {
                return Some(());
            }
            // erts_proc_sig_send_dist_monitor_down(dep, ref, watched, watcher, edep, hfrag,
            // reason): `{Name, Node}` for a name, then send_gen_exit_signal with
            // ERTS_SIG_Q_OP_MONITOR_DOWN; the watcher finds the origin half by reference.
            let reason = if op == 21 {
                tuple.get(4)?
            } else {
                Term::NON_VALUE
            };
            crate::process::erts_proc_sig_send_dist_monitor_down(
                dep.sysname,
                reference,
                watched,
                watcher.into(),
                Some(take_edep()),
                reason,
            );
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
                return None;
            }
            let token = if matches!(op, 13 | 25) {
                tuple.get(3)?
            } else {
                Term::NIL
            };
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            dep_pid(from)?;
            let to = ctl_internal_pid(to)?;
            if !sched.erts_proc_lookup(to) {
                return Some(());
            }
            // erts_proc_sig_send_dist_link_exit(dep, from, to, edep, hfrag, reason, token).
            let reason = match op {
                3 => tuple.get(3)?,
                13 => tuple.get(4)?,
                _ => Term::NON_VALUE,
            };
            crate::process::erts_proc_sig_send_dist_link_exit(
                dep.sysname,
                from,
                to.into(),
                Some(take_edep()),
                reason,
                token,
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
                return None;
            }
            let token = if matches!(op, 18 | 27) {
                tuple.get(3)?
            } else {
                Term::NIL
            };
            let (from, to) = (tuple.get(1)?, tuple.get(2)?);
            dep_pid(from)?;
            let Some(to) = ctl_internal_pid(to) else {
                if ctl_external_pid(to).is_some() && ctl_is_this_node(to) {
                    // Old incarnation of this node.
                    return Some(());
                }
                return None;
            };
            if !sched.erts_proc_lookup(to) {
                return Some(());
            }
            // erts_proc_sig_send_dist_exit(dep, from, to, edep, hfrag, reason, token, 0).
            let reason = match op {
                8 => tuple.get(3)?,
                18 => tuple.get(4)?,
                _ => Term::NON_VALUE,
            };
            crate::process::erts_proc_sig_send_dist_exit(
                dep.sysname,
                from,
                to.into(),
                Some(take_edep()),
                reason,
                token,
                false,
            );
        }
        // DOP_SPAWN_REQUEST {29, ReqId, From, GroupLeader, {M,F,Arity}, Opts},
        // DOP_SPAWN_REQUEST_TT {30, .., Token}; the argument list stays encoded in the payload
        // and is decoded on the child's heap in erts_internal:dist_spawn_init/1.
        29 | 30 => {
            if arity != if op == 30 { 7 } else { 6 } {
                return None;
            }
            let token = if op == 30 { tuple.get(6)? } else { Term::NIL };
            handle_spawn_request(conn_id, tuple, token, edep, mld)?;
        }
        // DOP_SPAWN_REPLY {31, ReqId, To, Flags, Result}, DOP_SPAWN_REPLY_TT {32, .., Token}.
        31 | 32 => {
            if arity != if op == 32 { 6 } else { 5 } {
                return None;
            }
            let token = if op == 32 { tuple.get(5)? } else { Term::NIL };
            dist_spawn_reply(dep, tuple, token, mld)?;
        }
        _ => return None,
    }
    Some(())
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
    from: Term,
    to: Term,
    edep: DistInput<'_>,
    token: Term,
    prio: bool,
) {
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
        return;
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
        DistInput::Stack(_, edep) => crate::process::MessageNode::new_dist_altact(
            sigtag::make_tag(sigtag::OP_ALTACT_MSG, sigtag::TYPE_DIST, extra),
            node,
            &words[..extra_hsz],
            arinsal_external::external_dist::erts_make_dist_ext_copy(&edep),
        ),
    };
    crate::proc_queue_signal(
        None,
        from,
        pid,
        &mut Some(signal),
        false,
        sigtag::OP_ALTACT_MSG,
    );
}

/// The key of a reference with numbers `ids` (in ETF order).
/// The `switch (code)` after `erts_dsig_send_exit_tt` / `erts_dsig_send_m_exit` in the dist
/// exit handlers, whose context `erts_dsig_prepare` made with the exiting process and
/// `ctx.reds = reds * TERM_TO_BINARY_LOOP_FACTOR`: a yield or a continuation forces the exit
/// to yield (`reds_consumed = reds`), a continuation keeps its context in `dist_state`, a too
/// large signal kills the connection; otherwise `reds_consumed = reds - ctx.reds /
/// TERM_TO_BINARY_LOOP_FACTOR`.
// Port of erts/emulator/beam/erl_process.c (erts_proc_exit_handle_dist_monitor,
// erts_proc_exit_handle_dist_link), OTP-29.1.1.
pub(crate) fn proc_exit_dist_send_result(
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

/// `erts_auto_connect`: an idle entry goes pending and net_kernel gets
/// `{auto_connect, Node, DHandle}`. An entry another thread moved out of idle is left alone.
/// Without a `net_kernel` the pending connection is aborted (dist.c abort_pending_connection,
/// with schedule_con_monitor_link_seq_cleanup of its `mld`) and the result is `false`.
// Port of erts/emulator/beam/dist.c:5713 (erts_auto_connect), OTP-29.1.1.
fn erts_auto_connect(p: &mut crate::CP<'_>, dep: &node_tables::DistEntry) -> bool {
    let mut entry = dep.rwlock();
    if entry.state != node_tables::ConnState::Idle {
        return true;
    }
    node_tables::erts_set_dist_entry_pending(dep, &mut entry);
    let conn_id = dep.connection_id();
    drop(entry);
    let sender = p.process();
    let esdp_queue = |esdp: &crate::ErtsSchedulerData| {
        // `net_kernel = erts_whereis_process(proc, proc_locks, am_net_kernel, nk_locks, 0)`
        // with `nk_locks = ERTS_PROC_LOCK_MSGQ`.
        global_atoms().get("net_kernel").and_then(|name| {
            crate::register::erts_whereis_process(name, |net_kernel| {
                let mut msgq = net_kernel.erts_proc_lock_msgq();
                // `if (proc == net_kernel) nk_locks |= ERTS_PROC_LOCK_MAIN`.
                let current = std::ptr::eq(sender, &**net_kernel).then(|| p.as_ptr());
                // {auto_connect, Node, DHandle} with the erts_build_dhandle {ConnId, MagicRef}
                // handle, in `erts_alloc_message_heap(net_kernel, &nk_locks, ..)`.
                Message::alloc_message_heap(
                    net_kernel,
                    current,
                    sender.pid().into(),
                    4 + node_tables::ERTS_DHANDLE_SIZE,
                    |hp| {
                        let dhandle = node_tables::erts_build_dhandle(hp, dep, conn_id);
                        TermBuilder::new(hp).tuple3(
                            crate::atom_cache::put("auto_connect"),
                            Term::atom(dep.sysname),
                            dhandle,
                        )
                    },
                    |mp, locks| {
                        crate::erts_queue_proc_message(
                            esdp,
                            sender,
                            net_kernel,
                            locks | crate::ERTS_PROC_LOCK_MSGQ,
                            mp,
                            Some(&mut msgq),
                        );
                    },
                );
            })
        })
    };
    let queued = crate::erts_proc_sched_data_ref(sender, esdp_queue)
        .expect("a distribution sender runs on a scheduler");
    if queued.is_none() {
        abort_pending_connection_locally(dep, conn_id);
        return false;
    }
    true
}

/// Abort a pending connection while holding `dep->rwmtx`, release the lock, schedule
/// monitor/link/sequence cleanup, and resume any suspended senders.
///
/// Returns `(was_connected, reds)`.
// Port of erts/emulator/beam/dist.c:5627 (erts_abort_pending_connection_rwunlock), OTP-29.1.1.
pub(crate) fn erts_abort_pending_connection_rwunlock(
    dep: &node_tables::DistEntry,
    mut entry: node_tables::DeWriteLock<'_>,
) -> (bool, i64) {
    let was_connected = entry.state == node_tables::ConnState::Connected;
    if entry.state == node_tables::ConnState::Pending {
        let mld = entry.mld.take();
        let cache = entry.cache.take();
        let (obuf, resume_procs) = {
            let mut q = dep.qlock();
            let obuf = std::mem::take(&mut q.out_queue);
            debug_assert!(entry.rest.tmp_out_queue.get_mut().is_empty());
            debug_assert!(entry.rest.finalized_out_queue.get_mut().is_empty());
            let resume_procs = get_suspended_on_de(dep, &mut q, node_tables::ERTS_DE_QFLGS_ALL);
            (obuf, resume_procs)
        };
        dep.notify.store(false, Ordering::Release);
        dep.dist_cmd_scheduled.store(false, Ordering::Relaxed);
        entry.rest.send = None;
        node_tables::erts_set_dist_entry_not_connected(dep, &mut entry);
        drop(entry);

        schedule_con_monitor_link_seq_cleanup(mld, raw::DistSeqTree::default(), None);
        let resumed = resume_dist_senders(resume_procs) as i64;
        // delete_cache(cache).
        delete_cache(cache);
        free_de_out_queues(dep, obuf);
        return (was_connected, resumed * ERTS_PORT_REDS_DIST_CMD_RESUMED);
    }
    drop(entry);
    (was_connected, 0)
}

/// Abort a pending connection matching `conn_id` and release its links, monitors and spawn requests.
///
/// Returns `(not_connected, reds)`.
// Port of erts/emulator/beam/dist.c:5681 (abort_pending_connection), OTP-29.1.1.
pub(crate) fn abort_pending_connection_locally(
    dep: &node_tables::DistEntry,
    conn_id: u32,
) -> (bool, i64) {
    let entry = dep.rwlock();
    if dep.connection_id() == conn_id {
        let (was_connected, reds) = erts_abort_pending_connection_rwunlock(dep, entry);
        return (!was_connected, reds);
    }
    drop(entry);
    (true, 0)
}

/// `net_kernel` exited: kill every distribution controller port, abort the pending
/// connections and drop net_kernel's own `no_nodes` count; the node goes not-alive once the
/// last controller is gone.
// Port of erts/emulator/beam/dist.c:922 (erts_do_net_exits, `dep == erts_this_dist_entry`
// branch and the final dec_no_nodes), OTP-29.1.1.
pub(crate) fn net_kernel_exited(p: &mut crate::CP<'_>, reason: Term) {
    let reason_term = if reason == Term::atom(arinsal_term::atoms::NO_NETWORK) {
        Term::atom(arinsal_term::atoms::NO_NETWORK)
    } else {
        Term::atom(arinsal_term::atoms::NET_KERNEL_TERMINATED)
    };
    // The controllers of the hidden and visible (connected or exiting) entries and the
    // pending entries, under the read lock of erts_dist_table_rwmtx.
    let (dist_ctrl, pending) = {
        let table = node_tables::erts_dist_table_rlock();
        let no_dist_ctrl =
            table.count(node_tables::DeList::Hidden) + table.count(node_tables::DeList::Visible);
        let mut dist_ctrl = Vec::with_capacity(usize::try_from(no_dist_ctrl).unwrap_or(0));
        for list in [node_tables::DeList::Hidden, node_tables::DeList::Visible] {
            table.walk(list, |tdep| dist_ctrl.push(tdep.cid()));
        }
        let no_pending = table.count(node_tables::DeList::Pending);
        let mut pending = Vec::with_capacity(usize::try_from(no_pending).unwrap_or(0));
        table.walk(node_tables::DeList::Pending, |tdep| {
            pending.push(node_tables::DistEntryRef::from_live(tdep));
        });
        (dist_ctrl, pending)
    };
    for cid in dist_ctrl {
        if cid.is_port() {
            // erts_port_exit(NULL, ERTS_PORT_SIG_FLG_FORCE_SCHED, prt, ...): a port that is
            // gone needs no exit.
            crate::port::exit_port(p, cid, reason_term);
        } else if let Some(pid) = Pid::from_term(cid) {
            schedule_kill_dist_ctrl_proc(pid);
        }
    }
    for dep in pending {
        let conn_id = dep.connection_id();
        abort_pending_connection_locally(&dep, conn_id);
    }
    node_tables::set_nodedown_reason(reason_term);
    node_tables::dec_no_nodes();
}

/// `erts_net_message(prt, dep, conn_id, hbuf, hlen, bin, buf, len)` of a distribution port's
/// output (`driver_output_binary` / `driver_output2`): `bin` is the Binary `buf` lies in, or
/// `None` (NULL) for a buffer the caller owns.
// Port of erts/emulator/beam/io.c (driver_output: erts_net_message), OTP-29.1.1.
pub(crate) fn ingest_port_data(
    dep: &node_tables::DistEntry,
    conn_id: u32,
    bin: Option<BinaryView<'_>>,
    buf: &[u8],
) {
    dep.in_.fetch_add(1, Ordering::Relaxed);
    // A zero-length body is a distribution tick (packet header length 0).
    if !buf.is_empty() {
        net_message_bytes(dep, conn_id, bin, buf);
    }
}

/// Distribution input over the current packet or reassembled in a message heap buffer.
#[expect(
    clippy::large_enum_variant,
    reason = "erts_net_message keeps `ede` with its whole atom translation table on the stack"
)]
pub(crate) enum DistInput<'dep> {
    /// `ede` on the stack and its control size (`ctl_len`).
    Stack(usize, arinsal_term::dist_ext::ErtsDistExternalStack<'dep>),
    Fragmented {
        ctl_len: usize,
        external: arinsal_term::dist_ext::DistExtFragment,
    },
}

impl DistInput<'_> {
    /// The entry borrowed by input or retained by the sequence's external copy.
    pub(crate) fn dist_entry(&self) -> &node_tables::DistEntry {
        node_tables::raw::dist_entry_of_head(match self {
            Self::Stack(_, edep) => edep.dep().expect("distribution input has an entry"),
            Self::Fragmented { external, .. } => {
                external.dep().expect("distribution sequence has an entry")
            }
        })
    }
}

/// `erts_do_net_exits(dep, reason)` for the exit of an `F_DISTRIBUTION` process: net_kernel
/// (`dep == erts_this_dist_entry`) takes the node down, a process controller its
/// connection.
// Port of erts/emulator/beam/dist.c (erts_do_net_exits), OTP-29.1.1.
pub(crate) fn erts_do_net_exits(
    p: &mut crate::CP<'_>,
    dep: &node_tables::DistEntryRef,
    reason: Term,
) {
    if node_tables::erts_this_dist_entry().is_some_and(|this| this.ptr_eq(dep)) {
        net_kernel_exited(p, reason)
    } else {
        erts_do_net_exits_ctrl(dep, reason)
    }
}

/// `erts_do_net_exits(dep, reason)` called from a distribution controller (port or
/// process) that exits: the connection goes down with `reason` (`{shutdown, R}` of a
/// process controller unwrapped to `R`), links and monitors over it are taken down, the
/// suspended senders resumed and the node monitors told `nodedown` (`connection_closed` for
/// `normal`).
// Port of erts/emulator/beam/dist.c:922 (erts_do_net_exits, "Call from distribution
// controller (port/process)"), OTP-29.1.1.
pub(crate) fn erts_do_net_exits_ctrl(dep: &node_tables::DistEntryRef, mut reason: Term) {
    dep.dist_cmd_scheduled.store(true, Ordering::SeqCst);
    let mut guard = dep.rwlock();
    let entry = &mut guard;
    let cid = dep.cid();
    if cid.is_port() {
        if dep.dist_cmd.is_scheduled() {
            // erts_port_task_abort(prt, &dep->dist_cmd).
            crate::port::erts_port().lookup_raw(cid, |port| {
                port.abort_task(&dep.dist_cmd);
            });
        }
    } else {
        debug_assert!(cid.is_pid());
        // Supervised distribution controllers may exit "normally" with {shutdown,Reason}.
        if let Ok(tpl) = arinsal_term::raw::Tuple::try_from(reason)
            && tpl.arity() == 2
            && tpl.get(0) == Some(Term::atom(arinsal_term::atoms::SHUTDOWN))
            && let Some(inner) = tpl.get(1)
        {
            reason = inner;
        }
    }
    let (dist, seq, flags, cache, suspendees, obuf) = {
        if entry.state == node_tables::ConnState::Exiting {
            debug_assert!(de_qflags_read(dep) & node_tables::ERTS_DE_QFLG_EXIT != 0);
        } else {
            debug_assert_eq!(entry.state, node_tables::ConnState::Connected);
            entry.state = node_tables::ConnState::Exiting;
            let q = dep.qlock();
            debug_assert!(de_qflags_read(dep) & node_tables::ERTS_DE_QFLG_EXIT == 0);
            de_qflags_read_set(dep, &q, node_tables::ERTS_DE_QFLG_EXIT);
        }
        let dist = entry.mld.take();
        let seq = std::mem::take(entry.rest.sequences.get_mut());
        let flags = entry.dflags;
        dep.input_handler.store(Term::NIL.word(), Ordering::Relaxed);
        let cache = entry.cache.take();
        let (obuf, suspendees) = {
            let mut q = dep.qlock();
            dep.in_.store(0, Ordering::Relaxed);
            dep.out.store(0, Ordering::Relaxed);
            let obuf = clear_de_out_queues(entry, &mut q);
            let suspendees = get_suspended_on_de(dep, &mut q, node_tables::ERTS_DE_QFLGS_ALL);
            (obuf, suspendees)
        };
        dep.notify.store(false, Ordering::Release);
        dep.dist_cmd_scheduled.store(false, Ordering::Relaxed);
        entry.rest.send = None;
        node_tables::erts_set_dist_entry_not_connected(dep, entry);
        entry.rest.pending_nodedown = true;
        (dist, seq, flags, cache, suspendees, obuf)
    };
    drop(guard);
    let nodedown_reason = if reason == Term::atom(arinsal_term::atoms::NORMAL) {
        Term::atom(arinsal_term::atoms::CONNECTION_CLOSED)
    } else {
        reason
    };
    let visible = flags & node_tables::DFLAG_PUBLISHED != 0;
    // Port of dist.c:494-541: copy the non-immediate reason into its cleanup fragment after
    // releasing `dep->rwmtx`.
    let nodedown = DistNodeDown {
        dep: dep.clone(),
        visible,
        reason: arinsal_term::message::HeapFragmentTerm::new(nodedown_reason),
    };
    schedule_con_monitor_link_seq_cleanup(dist, seq, Some(nodedown));
    resume_dist_senders(suspendees);
    // delete_cache(cache).
    delete_cache(cache);
    free_de_out_queues(dep, obuf);
    // Port of erts/emulator/beam/dist.c:1114 (erts_do_net_exits: dec_no_nodes).
    node_tables::dec_no_nodes();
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
    reason: arinsal_term::message::HeapFragmentTerm,
}

// Port of erts/emulator/beam/dist.c (schedule_con_monitor_link_seq_cleanup), OTP-29.1.1.
fn schedule_con_monitor_link_seq_cleanup(
    dist: Option<MonLnkDistPtr>,
    seq: raw::DistSeqTree,
    nodedown: Option<DistNodeDown>,
) {
    if dist.is_none() && nodedown.is_none() && seq.is_empty() {
        return;
    }
    let scheduler = crate::erl_process::erts_scheduler();
    let sched = crate::erts_get_scheduler_id();
    debug_assert_ne!(
        sched, 0,
        "con_monitor_link_seq_cleanup runs on a normal scheduler"
    );
    use ErtsConMonLnkSeqCleanupState::{Links, NodeMonitors};
    let (state, connection_id) = match &dist {
        Some(dist) => (Links(MonLnkListYieldState::default()), dist.connection_id),
        None => (NodeMonitors, 0),
    };
    let cleanup = raw::CmlCleanup::new(ErtsConMonLnkSeqCleanup {
        state,
        connection_id,
        dist: dist.map(MonLnkDistPtr::mark_dead),
        seq,
        nodedown,
    });
    scheduler.erts_schedule_misc_aux_work(sched, move || {
        con_monitor_link_seq_cleanup(sched, cleanup);
    });
}

// Port of erts/emulator/beam/dist.c (con_monitor_link_seq_cleanup), OTP-29.1.1.
fn con_monitor_link_seq_cleanup(sched: usize, mut cleanup: raw::CmlCleanup) {
    let scheduler = crate::erl_process::erts_scheduler();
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
                    .links_foreach_delete_yielding(cursor, reds, |link, _| {
                        elink::link_connection_down(link)
                    }),
                Monitors(MonLnkListYieldState::default()),
            ),
            Monitors(cursor) => (
                cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .monitors_foreach_delete_yielding(cursor, reds, |monitor, _| {
                        emon::monitor_connection_down(monitor)
                    }),
                OnameMonitors(None),
            ),
            OnameMonitors(cursor) => (
                cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .name_monitors_foreach_delete_yielding(cursor, reds, |monitor, _| {
                        emon::monitor_connection_down(monitor)
                    }),
                PendSpawnExitMonitors(None),
            ),
            PendSpawnExitMonitors(cursor) => {
                let remaining = cleanup_state
                    .dist
                    .as_mut()
                    .expect("detached mld")
                    .pend_spawn_exit_foreach_delete_yielding(cursor, reds, |monitor, _| {
                        emon::dist_pend_spawn_exit_connection_down(scheduler, monitor)
                    });
                if remaining > 0 {
                    cleanup_state.dist.take().expect("detached mld").release();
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
                    let node_type = Term::atom(if visible {
                        arinsal_term::atoms::VISIBLE
                    } else {
                        arinsal_term::atoms::HIDDEN
                    });
                    node_tables::send_nodes_mon_msgs(
                        Term::atom(arinsal_term::atoms::NODEDOWN),
                        Term::atom(dep.sysname),
                        cleanup_state.connection_id,
                        node_type,
                        reason.term(),
                    );
                    let waiter = {
                        let entry = dep.rwlock();
                        entry.rest.pending_nodedown = false;
                        entry.rest.suspended_nodeup.take()
                    };
                    drop(reason);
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
        con_monitor_link_seq_cleanup(sched, cleanup);
    });
}

/// `erts_kill_dist_connection(dep, conn_id)`: a connected entry of that connection goes
/// `EXITING`; a port controller gets the dist command task, which terminates the port
/// (`killed`) and so runs `erts_do_net_exits`.
// Port of erts/emulator/beam/dist.c (erts_kill_dist_connection, kill_connection),
// OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_kill_dist_connection(
    dep: &arinsal_term::DistEntryHead,
    connection_id: u32,
) {
    let dep = node_tables::raw::dist_entry_of_head(dep);
    let mut entry = dep.rwlock();
    if dep.connection_id() != connection_id || entry.state != node_tables::ConnState::Connected {
        return;
    }
    entry.state = node_tables::ConnState::Exiting;
    {
        let q = dep.qlock();
        debug_assert!(de_qflags_read(dep) & node_tables::ERTS_DE_QFLG_EXIT == 0);
        de_qflags_read_set(dep, &q, node_tables::ERTS_DE_QFLG_EXIT);
    }
    let cid = dep.cid();
    if cid.is_port() {
        erts_schedule_dist_command(dep, cid);
    } else if let Some(pid) = Pid::from_term(cid) {
        schedule_kill_dist_ctrl_proc(pid);
    }
}
const _: arinsal_external::ErtsKillDistConnectionFn = erts_kill_dist_connection;

/// `info_dist_entry(to, arg, dep, visible, connected)`: one entry of `distribution_info`.
// Port of erts/emulator/beam/dist.c (info_dist_entry), OTP-29.1.1.
fn info_dist_entry(
    to: &mut impl std::io::Write,
    dep: &node_tables::DistEntry,
    visible: bool,
    connected: bool,
) -> libc::c_int {
    use crate::erl_printf::{erts_printf_buf, erts_println, printf_t};
    let header = if visible && connected {
        "=visible_node:"
    } else if connected {
        "=hidden_node:"
    } else {
        "=not_connected:"
    };
    // dist_entry_channel_no(dep): atom_val(dep->sysname).
    erts_println!(to, "{header}{}", dep.sysname.0);
    let sysname = printf_t(Term::atom(dep.sysname), -1);
    let cid = dep.cid();
    if connected && cid == Term::NIL {
        erts_printf_buf(
            to,
            b"Error: Not connected node still registered as connected:",
        );
        erts_printf_buf(to, &sysname);
        erts_printf_buf(to, b"\n");
        return 0;
    }
    if !connected && cid != Term::NIL {
        erts_printf_buf(to, b"Error: Connected node not registered as connected:");
        erts_printf_buf(to, &sysname);
        erts_printf_buf(to, b"\n");
        return 0;
    }
    erts_printf_buf(to, b"Name: ");
    erts_printf_buf(to, &sysname);
    erts_printf_buf(to, b"\n");
    // erts reads `dep->mld` with no lock.
    let mld = dep.rw_unlocked().mld.as_deref();
    if !connected && cid == Term::NIL {
        if mld.is_some() {
            erts_printf_buf(to, b"Error: Got links/monitors to not connected node:");
            erts_printf_buf(to, &sysname);
            erts_printf_buf(to, b"\n");
        }
        return 0;
    }
    erts_printf_buf(to, b"Controller: ");
    erts_printf_buf(to, &printf_t(cid, -1));
    erts_printf_buf(to, b"\n");
    erts_print_node_info(to, dep.sysname);
    if let Some(mld) = mld {
        print_monitor_info(to, mld);
        print_link_info(to, mld);
    }
    0
}

/// `print_monitor_info(to, arg, dep)`: `doit_print_monitor_info` on each monitor half the
/// connection holds.
// Port of erts/emulator/beam/dist.c (print_monitor_info, doit_print_monitor_info), OTP-29.1.1.
fn print_monitor_info(to: &mut impl std::io::Write, mld: &MonLnkDist) {
    use crate::erl_printf::{erts_printf_buf, printf_t};
    use crate::proc_create::{MonitorInfo, OriginMonitor};
    mld.monitors_foreach::<MonitorInfo, OriginMonitor, ()>(|mon| {
        if !mon.is_target() {
            erts_printf_buf(to, b"Remotely monitored by: ");
            erts_printf_buf(to, &printf_t(mon.other(), -1));
            erts_printf_buf(to, b" ");
            erts_printf_buf(to, &printf_t(mon.watcher(), -1));
            erts_printf_buf(to, b"\n");
        } else {
            erts_printf_buf(to, b"Remote monitoring: ");
            erts_printf_buf(to, &printf_t(mon.other(), -1));
            erts_printf_buf(to, b" ");
            match mon.port_name() {
                Some(name) => {
                    erts_printf_buf(to, b"{");
                    erts_printf_buf(to, &printf_t(Term::atom(name), -1));
                    erts_printf_buf(to, b", ");
                    let nodename = arinsal_term::Atom(mon.dist().nodename());
                    erts_printf_buf(to, &printf_t(Term::atom(nodename), -1));
                    erts_printf_buf(to, b"}\n");
                }
                None => {
                    erts_printf_buf(to, &printf_t(mon.target(), -1));
                    erts_printf_buf(to, b"\n");
                }
            }
        }
    });
}

/// `print_link_info(to, arg, dep)`: `doit_print_link_info` on each link half the connection
/// holds.
// Port of erts/emulator/beam/dist.c (print_link_info, doit_print_link_info), OTP-29.1.1.
fn print_link_info(to: &mut impl std::io::Write, mld: &MonLnkDist) {
    use crate::erl_printf::{erts_printf_buf, printf_t};
    mld.links_foreach(|lnk| {
        erts_printf_buf(to, b"Remote link: ");
        erts_printf_buf(to, &printf_t(lnk.other_half_item(), -1));
        erts_printf_buf(to, b" ");
        erts_printf_buf(to, &printf_t(lnk.other(), -1));
        erts_printf_buf(to, b"\n");
    });
}

/// `erts_print_node_info(to, arg, sysname, NULL, NULL)`: the creations of the node table
/// entries named `sysname`.
// Port of erts/emulator/beam/erl_node_tables.c (erts_print_node_info, print_node), OTP-29.1.1.
fn erts_print_node_info(to: &mut impl std::io::Write, sysname: arinsal_term::Atom) {
    use crate::erl_printf::{erts_print, erts_printf_buf};
    let mut no_sysname = 0;
    for (name, creation) in arinsal_term::node_table_entries() {
        if name == sysname {
            if no_sysname == 0 {
                erts_printf_buf(to, b"Creation:");
            }
            erts_print!(to, " {creation}");
            no_sysname += 1;
        }
    }
    if no_sysname != 0 {
        erts_printf_buf(to, b"\n");
    }
}

/// `distribution_info(to, arg)`: `erlang:system_info(dist)`, the connected, pending and
/// not-connected entries walked on the dist table lists.
// Port of erts/emulator/beam/dist.c (distribution_info), OTP-29.1.1.
pub(crate) fn distribution_info(to: &mut impl std::io::Write) -> libc::c_int {
    use crate::erl_printf::{erts_printf_buf, printf_t};
    use node_tables::DeList;
    let this_dep = node_tables::erts_this_dist_entry();
    let (this, _) = arinsal_term::this_node();
    erts_printf_buf(to, b"=node:");
    erts_printf_buf(to, &printf_t(Term::atom(this), -1));
    erts_printf_buf(to, b"\n");
    if this == arinsal_term::atoms::NONAME {
        erts_printf_buf(to, b"=no_distribution\n");
        return 0;
    }
    // erts walks the lists with no lock: the crash dump and `system_info(dist)` both run with
    // every other managed thread blocked.
    let table = node_tables::erts_dist_table_read(false);
    table.walk(DeList::Visible, |dep| {
        info_dist_entry(to, dep, true, true);
    });
    table.walk(DeList::Hidden, |dep| {
        info_dist_entry(to, dep, false, true);
    });
    table.walk(DeList::Pending, |dep| {
        info_dist_entry(to, dep, false, false);
    });
    table.walk(DeList::NotConnected, |dep| {
        if !this_dep
            .as_ref()
            .is_some_and(|this| std::ptr::eq(&**this, dep))
        {
            info_dist_entry(to, dep, false, false);
        }
    });
    0
}

/// `kill_dist_ctrl_proc`: a `kill` exit signal from the init process (`erts_init_process_id`)
/// to the process controller `pid`; its exit then runs `erts_do_net_exits` for the connection.
// Port of erts/emulator/beam/dist.c:897-903 (kill_dist_ctrl_proc), OTP-29.1.1.
fn kill_dist_ctrl_proc(pid: Pid) {
    let init = arinsal_term::ptab::erts_init_process_id();
    crate::process::erts_proc_sig_send_exit(
        None,
        init,
        pid.into(),
        Term::atom(arinsal_term::atoms::KILL),
        Term::NIL,
        false,
        false,
    );
}

/// `schedule_kill_dist_ctrl_proc`: [`kill_dist_ctrl_proc`] as misc aux work of the calling
/// normal scheduler (scheduler 1 from any other thread).
// Port of erts/emulator/beam/dist.c:905-917 (schedule_kill_dist_ctrl_proc), OTP-29.1.1.
fn schedule_kill_dist_ctrl_proc(pid: Pid) {
    let sched_ix = match crate::erts_get_scheduler_id() {
        0 => 1,
        id => id,
    };
    crate::erl_process::erts_scheduler()
        .erts_schedule_misc_aux_work(sched_ix, move || kill_dist_ctrl_proc(pid));
}

/// `ERTS_DIST_SPAWN_FLAG_LINK` (dist.h:185) in the flags of DOP_SPAWN_REPLY.
const DIST_SPAWN_FLAG_LINK: u64 = 1 << 0;
/// `ERTS_DIST_SPAWN_FLAG_MONITOR` (dist.h:186) in the flags of DOP_SPAWN_REPLY.
const DIST_SPAWN_FLAG_MONITOR: u64 = 1 << 1;

/// Handle DOP_SPAWN_REPLY / DOP_SPAWN_REPLY_TT on connection `handle`: queue one
/// `ERTS_SIG_Q_OP_DIST_SPAWN_REPLY` to the parent, or clean up when the parent is gone.
///
/// Port of erts/emulator/beam/dist.c:3017-3124 (DOP_SPAWN_REPLY), OTP-29.1.1.
fn dist_spawn_reply(
    dep: &node_tables::DistEntry,
    tuple: Tuple<'_>,
    token: Term,
    mld: MonLnkDistPtr,
) -> Option<()> {
    let (reference, parent, flags_term, result) =
        (tuple.get(1)?, tuple.get(2)?, tuple.get(3)?, tuple.get(4)?);
    let Some(parent_pid) = ctl_internal_pid(parent) else {
        if ctl_external_pid(parent).is_some() && ctl_is_this_node(parent) {
            // Old incarnation of this node.
            return Some(());
        }
        return None;
    };
    let parent = parent_pid;
    if !ctl_is_internal_ref(reference) {
        if ctl_is_ref(reference) && ctl_is_this_node(reference) {
            // Old incarnation of this node.
            return Some(());
        }
        return None;
    }
    let flags = flags_term
        .as_small()
        .and_then(|flags| u64::try_from(flags).ok())?;
    if flags >= 1 << 27 {
        return None;
    }
    let remote_child = ctl_external_pid(result);
    if remote_child.is_none() && result.as_atom().is_none() {
        return None;
    }
    let (mut link, uninserted) = if remote_child.is_some() && flags & DIST_SPAWN_FLAG_LINK != 0 {
        let (proc_half, dist_half) = crate::monitor_link::Link::create_external(
            crate::monitor_link::node_type::LINK_DIST_PROC,
            parent.into(),
            result,
        );
        (Some(proc_half), dist_half.dist_insert(mld).err())
    } else {
        (None, None)
    };

    if erts_proc_sig_send_dist_spawn_reply(
        Term::atom(dep.sysname),
        parent,
        reference,
        result,
        &mut link,
        token,
    ) {
        // `erts_proc_sig_send_link_exit_noconnection(&ldp->dist)` of the uninserted half.
        if let Some(dist_half) = uninserted {
            elink::send_link_exit_noconnection(dist_half);
        }
    } else {
        if remote_child.is_some() && flags & DIST_SPAWN_FLAG_MONITOR != 0 {
            spawn_reply_demonitor(mld, parent, result, reference);
        }
        if let Some(link) = link {
            if let Some(dist_half) = uninserted {
                crate::monitor_link::Link::release_both(link, dist_half);
            } else {
                let deleted = link.dist_delete_other();
                link.release_external(deleted);
            }
        }
        if flags & DIST_SPAWN_FLAG_LINK != 0 {
            dist_pend_spawn_exit_save_child_result(result, reference, mld);
        }
    }
    Some(())
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_dist_spawn_reply),
// OTP-29.1.1.
fn erts_proc_sig_send_dist_spawn_reply(
    from: Term,
    parent: Pid,
    reference: Term,
    result: Term,
    link: &mut Option<crate::monitor_link::Link>,
    token: Term,
) -> bool {
    let mut node = Some(MessageNode::new_dist_spawn_reply(
        from,
        reference,
        result,
        link.take(),
        token,
    ));
    // Ordered against signals from the spawned process; a failed spawn is ordered from the
    // spawn service (erl_proc_sig_queue.c:3337-3352).
    let ordered_from = if result.as_atom().is_some() {
        crate::atom_cache::put("spawn_service")
    } else {
        result
    };
    let force_flush = result == Term::atom(arinsal_term::atoms::NOCONNECTION);
    if crate::proc_queue_signal(
        None,
        ordered_from,
        parent,
        &mut node,
        force_flush,
        arinsal_term::message::sigtag::OP_DIST_SPAWN_REPLY,
    ) {
        true
    } else {
        let node = node.expect("rejected dist spawn reply");
        *link = MessageNode::take_dist_spawn_reply_link_of(node.raw_header().cast());
        false
    }
}

/// Send the exit for an abandoned spawn-link over the pending monitor's connection.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_dist_spawn_reply,
// erts_dsig_send_exit_tt), OTP-29.1.1.
pub(crate) fn spawn_reply_abandoned(p: &mut crate::CP<'_>, dist: &MonLnkDist, result: Term) {
    if monitor_dist_entry(result).is_none_or(|dep| dep.sysname.0 != dist.nodename()) {
        return;
    }
    let mut ctx = ErtsDSigSendContext::default();
    if elink::dsig_prepare_no_proc(&mut ctx, dist.nodename(), dist.connection_id, true) {
        let code = elink::erts_dsig_send_exit_tt(
            &mut ctx,
            p,
            result,
            Term::atom(arinsal_term::atoms::ABANDONED),
        );
        debug_assert_eq!(code, DsigSendRes::Ok);
    }
}

/// A `DOP_SPAWN_REQUEST[_TT]` queued toward a pending connection whose peer turned out not to
/// support distributed spawn: decode its control message and answer the spawning process with
/// `notsup`.
// Port of erts/emulator/beam/external.c (transcode_dist_obuf: transcode_decode_ctl_msg,
// erts_proc_sig_send_dist_spawn_reply(dep->sysname, ref, pid, NULL, am_notsup, token)),
// OTP-29.1.1.
fn transcode_spawn_notsup(dep: &node_tables::DistEntry, ctl: &[u8]) {
    use arinsal_external::external_dec_size::{B2tSizeState, ValidatedBytes, decoded_size};
    use arinsal_external::external_dec_term::erts_decode_ext;
    // transcode_decode_ctl_msg: `hsz = decoded_size(buf_start, buf_end, 0, NULL)` and
    // `dec_term(NULL, &factory, buf_start, &ctl_msg, NULL, 0)`. This node encoded the control
    // message, so both succeed (erts ASSERTs it).
    let mut sc = B2tSizeState::default();
    let mut reds = i64::MAX;
    let hsz = decoded_size(ctl, &mut sc, &mut reds)
        .ok()
        .flatten()
        .expect("decoded_size of a locally encoded control message");
    let body = ValidatedBytes::of(sc.validation, ctl).expect("the size pass accepted ctl");
    let mut factory = TemporaryHeapFactory::with_alloc_block(hsz, ErtsAlcType::TMP);
    let ctl_msg = erts_decode_ext(
        &mut arinsal_term::HeapReservation::new(&mut factory, hsz),
        body,
        0,
    )
    .map(|(ctl_msg, _)| ctl_msg);
    let Some(tuple) = ctl_msg.and_then(|ctl| arinsal_term::raw::Tuple::try_from(ctl).ok()) else {
        return;
    };
    let (Some(reference), Some(parent)) = (tuple.get(1), tuple.get(2).and_then(ctl_internal_pid))
    else {
        return;
    };
    let notsup = atom_term("notsup");
    let token = tuple.get(6).unwrap_or(Term::NIL);
    erts_proc_sig_send_dist_spawn_reply(
        Term::atom(dep.sysname),
        parent,
        reference,
        notsup,
        &mut None,
        token,
    );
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
fn dist_pend_spawn_exit_save_child_result(result: Term, reference: Term, dist: MonLnkDistPtr) {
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
        let (origin, target) = crate::proc_create::ProcessMonitor::create(
            crate::monitor_link::node_type::MONITOR_DIST_PROC,
            reference,
            Term::atom(arinsal_term::atoms::UNDEFINED),
            result,
            Term::NIL,
            None,
        );
        origin.set_dist(dist);
        drop(origin);
        new_mdp = Some(target);
    }
    if let Some(proc) = resume
        && let Some(scheduler) = crate::erl_process::erts_scheduler_if_started()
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
pub(crate) fn spawn_request_abandon(p: &mut crate::CP<'_>, id: Term) -> bool {
    use crate::monitor_link::node_flag;
    let Some(flags) = p.process().monitors().get(id).map(|omon| omon.flags()) else {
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
        if let Some(mut omon) = p.monitors_mut().get_mut(id) {
            omon.update_flags(node_flag::SPAWN_ABANDONED, node_flag::PRIO_ML);
        }
    } else if let Some(origin) = p.monitors_mut().remove(id) {
        // We don't need it anymore; remove it.
        emon::release_origin(origin);
    }
    if flags & node_flag::PRIO_ML != 0 {
        {
            let (heap, _, psd) = p.rootset_mut();
            Process::prio_item_deleted(
                &mut heap.abi.sig_qs,
                psd,
                crate::receive::PrioItemType::Monitor,
            );
        };
    }
    true
}

/// The reply tag in the shared data `info` of a pending-spawn monitor (`mdep->u.name`).
pub(crate) fn spawn_reply_tag_of(info: crate::proc_create::ProcessMonitorRef<'_>) -> Term {
    info.reply_tag()
        .unwrap_or(Term::atom(arinsal_term::atoms::SPAWN_REPLY))
}

/// The `{Tag, Ref, error, Reason}` message of a pending-spawn monitor whose connection went
/// down. `state` is `c_p->state`.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c:4864-4900 (convert_to_down_message for a
/// spawn-pending monitor), OTP-29.1.1.
pub(crate) fn spawn_down_message(
    p: &mut crate::CP<'_>,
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
        let tag = arinsal_term::copy_term(tag, heap);
        let reference = arinsal_term::copy_term(reference, heap);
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
    match crate::process::erts_alloc_message_heap(p.process(), state, hsz) {
        None => crate::erts_alloc_message_term(build(p.heap_mut(), tag, reference, reason)),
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
    let dist = spawn_target(view).dist();
    let id = view.reference_term();
    dist.with_pend_spawn_exit(|tree: &mut crate::proc_create::MonitorTree| tree.remove(id))
        .flatten()
}

/// Handle a spawn reply that reaches its parent while the parent is exiting: a monitored child
/// is demonitored and a linked child gets the parent's exit reason, or `abandoned`.
///
/// Port of erts/emulator/beam/erl_proc_sig_queue.c:5927 (handle_dist_spawn_reply_exiting),
/// OTP-29.1.1.
pub(crate) fn handle_dist_spawn_reply_exiting(
    p: &mut crate::CP<'_>,
    signal: MessageNode,
    pectxt: &mut crate::proc_create::ErtsProcExitContext,
) -> i32 {
    use crate::monitor_link::node_flag;
    let node = signal.raw_header().cast();
    let data = MessageNode::dist_spawn_reply_data_of(node);
    let (reference, result) = (data.reference, data.result);
    let Some(omon) = pectxt.pend_spawn_monitors.remove(reference) else {
        // May happen when the connection concurrently closed.
        drop(signal);
        return 3;
    };
    let mut cnt = 4;
    let flags = omon.view().flags();
    // `None`: the connection closed or is closing.
    let target = dist_pend_spawn_exit_delete(&omon);
    if result.as_atom().is_none() {
        if flags & node_flag::SPAWN_MONITOR != 0 && target.is_some() {
            cnt += 1;
            erts_proc_exit_dist_demonitor(
                p.process(),
                node_tables::external_dist_entry(result).as_ref(),
                spawn_target(omon.view()).dist().connection_id,
                reference,
                result,
            );
        }
        if let Some(link) = MessageNode::take_dist_spawn_reply_link_of(node) {
            cnt += 1;
            // erts_proc_exit_handle_link: the link exit carries the actual reason, unless the
            // operation was abandoned.
            if flags & node_flag::SPAWN_ABANDONED != 0 {
                let abandoned = Term::atom(arinsal_term::atoms::ABANDONED);
                Process::erts_proc_exit_handle_link(
                    link,
                    &mut crate::proc_create::ErtsProcExitContext::new(p.as_ptr(), abandoned),
                    -1,
                );
            } else {
                Process::erts_proc_exit_handle_link(link, pectxt, -1);
            }
        }
    }
    match target {
        Some(target) => crate::proc_create::ProcessMonitor::release_both(omon, target),
        None => drop(omon),
    }
    drop(signal);
    cnt
}

/// DOP_DEMONITOR of a child spawned for a parent that no longer takes the reply.
// Port of erts/emulator/beam/dist.c:3092-3101 (erts_dsig_send_demonitor), OTP-29.1.1.
fn spawn_reply_demonitor(mld: MonLnkDistPtr, parent: Pid, child: Term, reference: Term) {
    let mut ctx = ErtsDSigSendContext::default();
    if elink::dsig_prepare_no_proc(&mut ctx, mld.nodename(), mld.connection_id, false) {
        let code = emon::erts_dsig_send_demonitor(
            &mut ctx,
            None,
            local_pid_term(parent),
            child,
            reference,
        );
        debug_assert_eq!(code, DsigSendRes::Ok);
    }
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
    let dist = target.dist();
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

/// One pending-spawn monitor of an exiting parent: drop one without a link, send the link
/// exit to a child whose pid is known, or suspend the parent until the spawn reply or the
/// loss of the connection and keep the monitor in `pectxt.wait_pend_spawn_monitor`. Returns
/// the reductions it used.
/// The suspend is recorded under `dist->mtx`, so a reply cannot slip between test and
/// suspend.
// Port of erts/emulator/beam/erl_process.c:13647-13780 (proc_exit_handle_pend_spawn_monitors)
// with dist.c:641 (erts_dist_pend_spawn_exit_delete) and dist.c:758-790
// (erts_dist_pend_spawn_exit_parent_wait), OTP-29.1.1.
pub(crate) fn proc_exit_handle_pend_spawn_monitors(
    omon: crate::proc_create::ProcessMonitor,
    pectxt: &mut crate::proc_create::ErtsProcExitContext,
    reds: isize,
) -> i32 {
    use crate::monitor_link::node_flag;
    let p = &mut crate::CP::bif_p(pectxt.c_p.cast());
    let flags = omon.view().flags();
    if flags & node_flag::SPAWN_LINK == 0 {
        // Just cleanup.
        match dist_pend_spawn_exit_delete(&omon) {
            Some(target) => crate::proc_create::ProcessMonitor::release_both(omon, target),
            None => drop(omon),
        }
        return 0;
    }
    let process = p.proc_ptr();
    let id = omon.view().reference_term();
    let target = spawn_target(omon.view());
    let dist = target.dist();
    // erts_dist_pend_spawn_exit_parent_wait: > 0 the child pid is in the monitor, 0 the
    // connection is not alive, < 0 suspended.
    let code = dist.with_pend_spawn_exit(|tree: &mut crate::proc_create::MonitorTree| {
        if !is_pending(target.target()) {
            Ok(tree.remove(id))
        } else {
            // `mdp->u.target.other.ptr = c_p; erts_suspend(c_p, ...)`.
            process.erts_suspend();
            let waiter = crate::SuspendedProcess::retain(&process);
            let old = raw::swap_spawn_waiter(target, Some(waiter));
            debug_assert!(old.is_none(), "one suspend per pending-spawn wait");
            Err(())
        }
    });
    let target_half = match code {
        Some(Err(())) => {
            pectxt.wait_pend_spawn_monitor = Some(omon);
            pectxt.yield_ = true;
            return reds as i32;
        }
        Some(Ok(target_half)) => target_half,
        // Connection closing; cleanup.
        None => {
            drop(omon);
            return 0;
        }
    };
    let item = spawn_target(omon.view()).target();
    let mut reds_consumed = 0;
    // An atom: the spawn failed; `am_pending`: dropped without a result.
    if ctl_external_pid(item).is_some() {
        let reason = if flags & node_flag::SPAWN_ABANDONED != 0 {
            Term::atom(arinsal_term::atoms::ABANDONED)
        } else {
            pectxt.reason
        };
        reds_consumed =
            elink::proc_exit_send_exit_tt(p, item, Some(dist.connection_id), reason, reds, pectxt);
    }
    match target_half {
        Some(target) => crate::proc_create::ProcessMonitor::release_both(omon, target),
        None => drop(omon),
    }
    reds_consumed
}

// Port of erts/emulator/beam/dist.c:2885-3011 (erts_net_message, DOP_SPAWN_REQUEST /
// DOP_SPAWN_REQUEST_TT), OTP-29.1.1.
fn handle_spawn_request(
    conn_id: u32,
    tuple: Tuple<'_>,
    token: Term,
    edep: &mut Option<DistInput<'_>>,
    mld: MonLnkDistPtr,
) -> Option<()> {
    use crate::natives::erl_process::{
        CreateError, ErlSpawnOpts, ParseResult, erts_parse_spawn_opts,
    };
    let (ref_term, from_term, gl, mfa_term, opts) = (
        tuple.get(1)?,
        tuple.get(2)?,
        tuple.get(3)?,
        tuple.get(4)?,
        tuple.get(5)?,
    );
    if !ctl_is_ref(ref_term) || ctl_is_internal_ref(ref_term) {
        return None;
    }
    ctl_external_pid(from_term)?;
    if !ctl_is_pid(gl) {
        return None;
    }
    let mfa = Tuple::try_from(mfa_term).ok()?;
    if mfa.arity() != 3 {
        return None;
    }
    let (Some(module), Some(function), Some(arity)) = (
        mfa.get(0).and_then(Term::as_atom),
        mfa.get(1).and_then(Term::as_atom),
        mfa.get(2).and_then(Term::as_small),
    ) else {
        return None;
    };
    // Keep `edep` alive until the reply is encoded: for a fragmented signal, the control
    // terms (`ref_term`, `from_term`, `gl`, `mfa_term`, `opts`, `token`) live inside `edep`'s
    // heap fragment (`ede_hfrag`). On success `edep` moves into the main-locked child's queue
    // and stays alive there until `schedule_spawn(child)` runs after the reply is sent.
    let mut so = ErlSpawnOpts::new();
    let (child_to_schedule, error_atom, link, monitor) =
        match erts_parse_spawn_opts(&mut so, opts, None, false) {
            ParseResult::NotList => return None,
            ParseResult::BadOpt => (None, arinsal_term::atoms::BADOPT, false, false),
            ParseResult::Ok => {
                so.mref = ref_term;
                so.mfa = Some((module, function, arity as usize));
                so.opts = opts;
                let link = so.link;
                let monitor_tag = so.monitor.as_ref().and_then(|monitor| monitor.tag);
                let monitor = so.monitor.is_some();
                let monitor_origin = monitor.then(|| {
                    (
                        crate::proc_create::DistOrigin::new(from_term, ref_term, mld),
                        monitor_tag,
                    )
                });
                match crate::process::spawn_mfa_unscheduled(
                    mfa_term,
                    &so,
                    edep,
                    token,
                    link.then_some(mld),
                    monitor_origin,
                    from_term,
                    gl,
                ) {
                    Ok(child) => (Some(child), arinsal_term::atoms::OK, link, monitor),
                    Err(CreateError::SystemLimit) => {
                        (None, arinsal_term::atoms::SYSTEM_LIMIT, false, false)
                    }
                    Err(CreateError::Badarg) => return None,
                }
            }
        };
    // The child stays main-locked by this thread until the reply is sent (erl_create_process
    // sends the dist spawn reply before `erts_proc_unlock(p, locks & ERTS_PROC_LOCK_MAIN)`).
    let result = child_to_schedule.as_ref().map_or_else(
        || Term::atom(error_atom),
        |child| local_pid_term(child.pid()),
    );
    let flags = if child_to_schedule.is_some() {
        (i64::from(monitor) << 1) | i64::from(link)
    } else {
        0
    };
    // Port of erts/emulator/beam/dist.c:1875-1898 (erts_dsig_send_spawn_reply), OTP-29.1.1.
    // `so->mld` is `ede.mld`.
    let mut ctx = ErtsDSigSendContext::default();
    if elink::dsig_prepare_no_proc(&mut ctx, mld.nodename(), conn_id, false) {
        let flags = Term::small(flags).expect("spawn reply flags are a small");
        let code = erts_dsig_send_spawn_reply(&mut ctx, ref_term, from_term, flags, result, token);
        debug_assert_eq!(code, DsigSendRes::Ok);
    }
    // erl_create_process: `schedule_process(p, state, 0)` whatever the reply's outcome.
    if let Some(child) = child_to_schedule {
        crate::process::schedule_spawn(child);
    }
    Some(())
}

/// `erts_dsig_send_spawn_reply`: `DOP_SPAWN_REPLY`, or `DOP_SPAWN_REPLY_TT` with a seq_trace
/// token.
// Port of erts/emulator/beam/dist.c (erts_dsig_send_spawn_reply), OTP-29.1.1.
fn erts_dsig_send_spawn_reply(
    ctx: &mut ErtsDSigSendContext,
    reference: Term,
    to: Term,
    flags: Term,
    result: Term,
    token: Term,
) -> DsigSendRes {
    if token == Term::NIL {
        ctx.set_ctl(31, &[reference, to, flags, result]);
    } else {
        ctx.set_ctl(32, &[reference, to, flags, result, token]);
    }
    ctx.set_msg(None);
    erts_dsig_send(ctx, None)
}

/// The `is_external_pid` arm of `link_opt` for a pid of another node: `erts_dsig_prepare` with
/// the scheduler's distribution state, then `erts_dsig_send_link`.
// Port of erts/emulator/beam/bif.c (link_opt: is_external_pid) and dist.c
// (erts_dsig_send_link), OTP-29.1.1.
pub(crate) fn link_remote(
    p: &mut crate::CP<'_>,
    dep: &node_tables::DistEntryRef,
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
    dep: &node_tables::DistEntryRef,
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
    dep: &node_tables::DistEntryRef,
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
    dep: node_tables::DistEntryRef,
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
        &dep,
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

/// `erts_is_this_node_alive()`: the same result as `erlang:is_alive()`. `erts_is_alive` is only
/// set once a node name is set, not when a dynamic node name is enabled; that case is the
/// persistent term `{erts_internal, dynamic_node_name}` not being `false`.
// Port of erts/emulator/beam/dist.c:5073 (erts_is_this_node_alive), OTP-29.1.1.
pub(crate) fn erts_is_this_node_alive() -> bool {
    if node_tables::is_alive() {
        return true;
    }
    let mut tmp_heap = [0u64; 3];
    let dyn_name_key = arinsal_term::tuple2_at(
        tmp_heap.as_mut_ptr(),
        Term::atom(arinsal_term::atoms::ERTS_INTERNAL),
        Term::atom(arinsal_term::atoms::DYNAMIC_NODE_NAME),
    );
    arinsal_pterm::global_store()
        .get(dyn_name_key)
        .is_some_and(|value| value != Term::atom(arinsal_term::atoms::FALSE))
}

/// The distribution entry of an external pid of another node, as `monitor` in bif.c takes it.
// Port of erts/emulator/beam/bif.c (monitor, is_external_pid), OTP-29.1.1.
pub(crate) fn monitor_dist_entry(term: Term) -> Option<node_tables::DistEntryRef> {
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
pub(crate) fn copy_to_proc_heap(p: &mut crate::CP<'_>, term: Term) -> Term {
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
fn atom_term(name: &str) -> Term {
    Term::atom(
        global_atoms()
            .intern(name)
            .expect("a control message atom fits the atom table"),
    )
}

/// `erts_dist_buf_busy_limit`: the bytes queued on an entry that make it busy (`+zdbbl`).
// Port of erts/emulator/beam/dist.c (erts_dist_buf_busy_limit), OTP-29.1.1.
pub(crate) static ERTS_DIST_BUF_BUSY_LIMIT: AtomicI64 = AtomicI64::new(1024 * 1024);

/// `erts_dist_buf_busy_limit`.
pub(crate) fn erts_dist_buf_busy_limit() -> i64 {
    ERTS_DIST_BUF_BUSY_LIMIT.load(Ordering::Relaxed)
}

/// `de_qflags_read(dep)`: without the queue lock.
// Port of erts/emulator/beam/dist.c (de_qflags_read), OTP-29.1.1.
pub(crate) fn de_qflags_read(dep: &node_tables::DistEntry) -> u32 {
    dep.qflgs.load(Ordering::Relaxed)
}

/// `de_qflags_read_set(dep, set)`: `_q` is the held `dep->qlock`. Returns the old flags.
// Port of erts/emulator/beam/dist.c (de_qflags_read_set), OTP-29.1.1.
pub(crate) fn de_qflags_read_set(
    dep: &node_tables::DistEntry,
    _q: &node_tables::DistOutQueue,
    set: u32,
) -> u32 {
    let qflgs = dep.qflgs.load(Ordering::Relaxed);
    dep.qflgs.store(qflgs | set, Ordering::Relaxed);
    qflgs
}

/// `de_qflags_read_unset(dep, unset)`: `_q` is the held `dep->qlock`. Returns the old flags.
// Port of erts/emulator/beam/dist.c (de_qflags_read_unset), OTP-29.1.1.
fn de_qflags_read_unset(
    dep: &node_tables::DistEntry,
    _q: &node_tables::DistOutQueue,
    unset: u32,
) -> u32 {
    let qflgs = dep.qflgs.load(Ordering::Relaxed);
    dep.qflgs.store(qflgs & !unset, Ordering::Relaxed);
    qflgs
}

/// `get_suspended_on_de(dep, unset_qflgs)`: clears `unset_qflgs` and takes the suspended
/// senders, unless an exit has been scheduled (no resume then).
// Port of erts/emulator/beam/dist.c (get_suspended_on_de), OTP-29.1.1.
pub(crate) fn get_suspended_on_de(
    dep: &node_tables::DistEntry,
    q: &mut node_tables::DistOutQueue,
    unset_qflgs: u32,
) -> crate::ErtsProcList {
    let qflgs = de_qflags_read_unset(dep, q, unset_qflgs) & !unset_qflgs;
    if qflgs & node_tables::ERTS_DE_QFLG_EXIT != 0 {
        // No resume when exit has been scheduled.
        return Default::default();
    }
    std::mem::take(&mut q.suspended)
}

/// `update_qsizes(dep, empty_fillp, qsizep, add_total_qsize, ignore_qsize)`: `_q` is the held
/// `dep->qlock`, so read/modify/write of each field need not be atomic.
// Port of erts/emulator/beam/dist.c (update_qsizes), OTP-29.1.1.
pub(crate) fn update_qsizes(
    dep: &node_tables::DistEntry,
    _q: &node_tables::DistOutQueue,
    mut empty_fillp: Option<&mut bool>,
    qsizep: Option<&mut i64>,
    add_total_qsize: i64,
    ignore_qsize: i64,
) {
    if let Some(empty_fillp) = &mut empty_fillp {
        **empty_fillp = false;
    }
    if add_total_qsize != 0 {
        let qsize = dep.total_qsize.load(Ordering::Relaxed) + add_total_qsize;
        if let Some(empty_fillp) = empty_fillp
            && qsize == add_total_qsize
        {
            *empty_fillp = true;
        }
        dep.total_qsize.store(qsize, Ordering::Relaxed);
    }
    let add_qsize = add_total_qsize - ignore_qsize;
    if add_qsize != 0 {
        let qsize = dep.qsize.load(Ordering::Relaxed) + add_qsize;
        if let Some(qsizep) = qsizep {
            *qsizep = qsize;
        }
        dep.qsize.store(qsize, Ordering::Relaxed);
    } else if let Some(qsizep) = qsizep {
        *qsizep = dep.qsize.load(Ordering::Relaxed);
    }
    debug_assert!({
        let tqsize = dep.total_qsize.load(Ordering::Relaxed);
        let qsize = dep.qsize.load(Ordering::Relaxed);
        tqsize >= 0 && qsize >= 0 && tqsize >= qsize
    });
}

/// `get_obuf_sizes(obuf, &size, &ignore_size)`.
// Port of erts/emulator/beam/dist.c (get_obuf_sizes), OTP-29.1.1.
fn get_obuf_sizes(obuf: &ErtsDistOutputBuf) -> (i64, i64) {
    let sz = obuf.size_obuf() as i64;
    (sz, if obuf.ignore_busy() { sz } else { 0 })
}

/// `add_obuf_sizes(obuf, &size, &ignore_size)`.
// Port of erts/emulator/beam/dist.c (add_obuf_sizes), OTP-29.1.1.
pub(crate) fn add_obuf_sizes(obuf: &ErtsDistOutputBuf, size: &mut i64, ignore_size: &mut i64) {
    let (sz, isz) = get_obuf_sizes(obuf);
    *size += sz;
    *ignore_size += isz;
}

/// `subtract_obuf_sizes(obuf, &size, &ignore_size)`.
// Port of erts/emulator/beam/dist.c (subtract_obuf_sizes), OTP-29.1.1.
fn subtract_obuf_sizes(obuf: &ErtsDistOutputBuf, size: &mut i64, ignore_size: &mut i64) {
    let (sz, isz) = get_obuf_sizes(obuf);
    *size -= sz;
    *ignore_size -= isz;
}

/// `clear_de_out_queues(dep)`: `tmp_out_queue`, `out_queue` and `finalized_out_queue`
/// detached in that order; `q` is the held `dep->qlock`.
// Port of erts/emulator/beam/dist.c (clear_de_out_queues), OTP-29.1.1.
fn clear_de_out_queues(
    entry: &mut node_tables::DeWriteLock<'_>,
    q: &mut node_tables::DistOutQueue,
) -> ErtsDistOutputQueue {
    q.out_queue.append(entry.rest.finalized_out_queue.get_mut());
    let mut tmp = std::mem::take(entry.rest.tmp_out_queue.get_mut());
    tmp.append(&mut q.out_queue);
    tmp
}

/// `free_de_out_queues(dep, obuf)`: frees the detached buffers and takes their sizes off the
/// entry's queue sizes.
// Port of erts/emulator/beam/dist.c (free_de_out_queues), OTP-29.1.1.
fn free_de_out_queues(dep: &node_tables::DistEntry, mut obuf: ErtsDistOutputQueue) {
    let (mut obufsize, mut ignore_obufsize) = (0, 0);
    while let Some(fobuf) = obuf.pop_front() {
        add_obuf_sizes(&fobuf, &mut obufsize, &mut ignore_obufsize);
        drop(fobuf);
    }
    if obufsize != 0 {
        let q = dep.qlock();
        update_qsizes(dep, &q, None, None, -obufsize, -ignore_obufsize);
    }
}

/// `notify_dist_data`: an empty `dist_data` message from the system to the controller `pid`;
/// `c_p` is the sending process, if any, holding MAIN.
// Port of erts/emulator/beam/dist.c:3191 (notify_dist_data), OTP-29.1.1.
pub(crate) fn notify_dist_data(c_p: Option<&crate::CP<'_>>, pid: Pid) {
    let queue = |esdp: &crate::ErtsSchedulerData, rp: &crate::ProcRef, rp_locks| {
        let mut mp = crate::erts_alloc_message_term(Term::atom(arinsal_term::atoms::DIST_DATA));
        mp.set_from(Term::atom(arinsal_term::atoms::SYSTEM));
        crate::erts_queue_message(esdp, rp, rp_locks, mp);
    };
    crate::erts_get_scheduler_data(|esdp| {
        debug_assert!(esdp.as_normal().is_some());
        match c_p {
            Some(c_p) if c_p.process().pid() == pid => {
                c_p.with_proc_ref(|rp| queue(esdp, rp, crate::ERTS_PROC_LOCK_MAIN));
            }
            _ => {
                crate::erl_process::erts_proc_lookup(esdp, pid, |rp| {
                    queue(esdp, rp.proc_ref(), 0);
                });
            }
        }
    })
    .expect("notify_dist_data runs on a normal scheduler");
}

/// `erts_schedule_dist_command(prt, dep)`: the `ERTS_PORT_TASK_DIST_CMD` task of the
/// connection's port `id` that writes the entry's queues, at most one scheduled at a time
/// (`dep->dist_cmd_scheduled`, handle in `dep->dist_cmd`).
// Port of erts/emulator/beam/dist.c (erts_schedule_dist_command), OTP-29.1.1.
pub(crate) fn erts_schedule_dist_command(dep: &node_tables::DistEntry, id: Term) {
    if !dep.dist_cmd_scheduled.swap(true, Ordering::SeqCst) {
        crate::port::erts_port().lookup_raw(id, |port| {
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

/// `dep->send`: how `erts_dist_command` writes one output buffer to the connection port,
/// chosen in `setnode_3` by the driver's callbacks. Returns the bytes written.
// Port of erts/emulator/beam/dist.h (DistEntry.send), OTP-29.1.1.
pub(crate) type DistSend = fn(&crate::port::Port, &ErtsDistOutputBuf) -> usize;

/// `dist_port_command`: the buffer's I/O vector flattened into one temporary buffer for a
/// driver with only an `output` callback, called with `prt->caller = NIL`.
// Port of erts/emulator/beam/dist.c (dist_port_command), OTP-29.1.1.
fn dist_port_command(port: &crate::port::Port, obuf: &ErtsDistOutputBuf) -> usize {
    // erts_alloc(ERTS_ALC_T_TMP, size) and the copy of each `iov` element; the callback's
    // buffer has its guard byte after the data.
    let mut bufp = obuf.to_vec();
    let size = bufp.len();
    bufp.push(0);
    port.clear_caller();
    port.call_output(&mut bufp[..size]);
    size
}

/// `dist_port_commandv`: the buffer's I/O vector, its binaries referenced, to the driver's
/// `outputv` with `prt->caller = NIL`.
// Port of erts/emulator/beam/dist.c (dist_port_commandv), OTP-29.1.1.
fn dist_port_commandv(port: &crate::port::Port, obuf: &ErtsDistOutputBuf) -> usize {
    let size = obuf.size();
    if size > i32::MAX as usize {
        crate::natives::node::erts_exit_dump(&format!(
            "Absurdly large distribution output data buffer ({size} bytes) passed.\n"
        ));
    }
    let parts: smallvec::SmallVec<[_; 15]> = obuf.iov_with_binaries().collect();
    crate::drv::mem::with_dist_iovec(&parts, size, |ev| {
        port.clear_caller();
        port.call_outputv(ev);
    });
    size
}

/// `erts_dist_command(prt, initial_reds)`: the connection port's task. An exiting entry
/// terminates the port (`killed`). Otherwise the out queue is taken from the entry (under
/// `qlock`) and the finalized queue with it: the finalized queue is written first unless the
/// port is busy; the out queue is finalized and written buffer by buffer, and when the port
/// is (or becomes) busy only finalized into the finalized queue. Unhandled buffers go back
/// first in the out queue and the task is scheduled again when the reductions run out; when
/// everything queued has been written and the port is not busy, senders suspended on the
/// busy entry are resumed. The bytes taken off the queues are subtracted from `qsize` and
/// `total_qsize` (`update_qsizes`). Returns the reductions used, `initial_reds - reds`.
// Port of erts/emulator/beam/dist.c (erts_dist_command), OTP-29.1.1.
/// One buffer written to the distribution port: `erts_atomic64_inc_nob(&dep->out)` and
/// `esdp->io.out += size` on the scheduler running the port task.
// Port of erts/emulator/beam/dist.c:4057-4059, 4132-4134 (erts_dist_command), OTP-29.1.1.
#[inline]
fn erts_dist_cmd_written(dep: &node_tables::DistEntry, size: usize) {
    dep.out.fetch_add(1, Ordering::Relaxed);
    crate::erts_get_scheduler_data(|esdp| esdp.io.add_out(size as u64))
        .expect("erts_dist_command runs on a scheduler");
}

pub(crate) fn dist_cmd(port: &crate::port::Port, initial_reds: i32) -> i32 {
    let port_id = port.id();
    let initial = i64::from(initial_reds);
    let mut reds = initial - ERTS_PORT_REDS_DIST_CMD_START;
    let ret = |reds: i64| {
        (initial - reds.max(i64::from(i32::MIN / 2))).clamp(0, i64::from(i32::MAX)) as i32
    };
    let Some(dep) = port.dist_entry() else {
        return ret(reds);
    };
    dep.dist_cmd_scheduled.store(false, Ordering::SeqCst);
    let (flags, state, send) = {
        let entry = dep.rlock();
        (entry.dflags, entry.state, entry.rest.send)
    };
    if state == node_tables::ConnState::Exiting {
        crate::port::erts_deliver_port_exit(
            *port,
            port_id,
            Term::atom(arinsal_term::atoms::KILLED),
            false,
            true,
        );
        reds -= ERTS_PORT_REDS_DIST_CMD_EXIT;
        return ret(reds);
    }
    debug_assert_ne!(state, node_tables::ConnState::Pending);
    // Both queues leave the entry while they are passed to the port, so that a failing port
    // command cannot free buffers still in them.
    let mut oq = std::mem::take(&mut dep.qlock().out_queue);
    let mut foq =
        dep.with_port_controller(|_, finalized_out_queue| finalized_out_queue.with(std::mem::take));
    // `obufsize` / `ignore_obufsize`: bytes removed from the queues, subtracted from
    // `total_qsize` / `qsize` before returning; negative when a finalize grew a buffer.
    let (mut obufsize, mut ignore_obufsize) = (0i64, 0i64);
    let mut sched_flags = port.sched_flags();
    let busy_port = |flags: u32| flags & crate::drv::port_task::PTS_FLG_BUSY_PORT != 0;
    let exit_port = |flags: u32| flags & crate::drv::port_task::PTS_FLG_EXIT != 0;
    // erts_encode_ext_dist_header_finalize(ob, dep, flags, reds) with the connection's
    // output cache; `false` when finalize needs to be restarted (`reds < 0`).
    let finalize = |ob: &mut ErtsDistOutputBufMut<'_>, reds: &mut i64| -> bool {
        let result = dep.with_port_controller(|cache, _| match cache {
            Some(cache) => cache
                .out_arr
                .with(|out_arr| ob.finalize(Some(out_arr), flags, reds)),
            None => ob.finalize(None, flags, reds),
        });
        if let DistHeaderFinalize::SpawnNotSupported(ctl) = result {
            transcode_spawn_notsup(&dep, &ctl);
        }
        *reds >= 0
    };
    // finalize_only: the out queue's buffers are finalized now and written when the port is
    // no longer busy. Returns whether to preempt.
    let finalize_only = |oq: &mut ErtsDistOutputQueue,
                         foq: &mut ErtsDistOutputQueue,
                         reds: &mut i64,
                         obufsize: &mut i64,
                         ignore_obufsize: &mut i64|
     -> bool {
        oq.prefix_while(|mut ob| {
            add_obuf_sizes(&ob, obufsize, ignore_obufsize);
            let done = finalize(&mut ob, reds);
            subtract_obuf_sizes(&ob, obufsize, ignore_obufsize);
            done
        })
        .append_to(foq);
        *reds <= 0
    };
    let mut preempted = reds < 0;
    if !preempted && !busy_port(sched_flags) && !foq.is_empty() {
        let mut preempt = false;
        while let Some(fob) = foq.front_mut() {
            add_obuf_sizes(&fob, &mut obufsize, &mut ignore_obufsize);
            let size = send.expect("a connected port has dep->send")(port, &fob);
            erts_dist_cmd_written(&dep, size);
            reds -= erts_port_reds_dist_cmd_data(size);
            drop(foq.pop_front());
            sched_flags = port.sched_flags();
            preempt = reds < 0 || exit_port(sched_flags);
            if busy_port(sched_flags) || preempt {
                break;
            }
        }
        preempted = preempt;
    }
    if !preempted {
        if busy_port(sched_flags) {
            if !oq.is_empty() {
                preempted = finalize_only(
                    &mut oq,
                    &mut foq,
                    &mut reds,
                    &mut obufsize,
                    &mut ignore_obufsize,
                );
            }
        } else {
            let mut preempt = false;
            let mut to_finalize_only = false;
            while !preempt && let Some(mut ob) = oq.front_mut() {
                add_obuf_sizes(&ob, &mut obufsize, &mut ignore_obufsize);
                if !finalize(&mut ob, &mut reds) {
                    // Finalize needs to be restarted.
                    subtract_obuf_sizes(&ob, &mut obufsize, &mut ignore_obufsize);
                    preempt = true;
                    break;
                }
                let size = send.expect("a connected port has dep->send")(port, &ob);
                erts_dist_cmd_written(&dep, size);
                reds -= erts_port_reds_dist_cmd_data(size);
                drop(oq.pop_front());
                sched_flags = port.sched_flags();
                preempt = reds <= 0 || exit_port(sched_flags);
                if busy_port(sched_flags) && !oq.is_empty() && !preempt {
                    to_finalize_only = true;
                    break;
                }
            }
            if to_finalize_only {
                preempted = finalize_only(
                    &mut oq,
                    &mut foq,
                    &mut reds,
                    &mut obufsize,
                    &mut ignore_obufsize,
                );
            } else if preempt && !oq.is_empty() {
                // Preempt if not all buffers have been handled.
                preempted = true;
            } else {
                // Everything that was buffered when we started has been written to the port.
                // If the port isn't busy but the entry is, and not too much is queued on the
                // entry, the entry leaves the busy state and the suspended senders resume.
                let suspendees = {
                    let mut q = dep.qlock();
                    let de_busy = de_qflags_read(&dep) & node_tables::ERTS_DE_QFLG_BUSY != 0;
                    let mut qsize = 0;
                    update_qsizes(
                        &dep,
                        &q,
                        None,
                        Some(&mut qsize),
                        -obufsize,
                        -ignore_obufsize,
                    );
                    obufsize = 0;
                    ignore_obufsize = 0;
                    if !busy_port(sched_flags) && de_busy && qsize < erts_dist_buf_busy_limit() {
                        get_suspended_on_de(&dep, &mut q, node_tables::ERTS_DE_QFLG_BUSY)
                    } else {
                        Default::default()
                    }
                };
                let resumed = resume_dist_senders(suspendees);
                reds -= resumed as i64 * ERTS_PORT_REDS_DIST_CMD_RESUMED;
            }
        }
    }
    if preempted {
        if exit_port(sched_flags) {
            // The port died during the port command: the buffers taken go. What was
            // buffered on the entry after we began has been cleaned up when the port
            // terminated.
            oq.append(&mut foq);
            while let Some(fob) = oq.pop_front() {
                add_obuf_sizes(&fob, &mut obufsize, &mut ignore_obufsize);
            }
        } else {
            if !oq.is_empty() {
                let mut q = dep.qlock();
                update_qsizes(&dep, &q, None, None, -obufsize, -ignore_obufsize);
                obufsize = 0;
                ignore_obufsize = 0;
                // Unhandled buffers need to be put back first in the out queue.
                oq.append(&mut q.out_queue);
                q.out_queue = std::mem::take(&mut oq);
            }
            erts_schedule_dist_command(&dep, port_id);
        }
    }
    // done:
    dep.with_port_controller(|_, finalized_out_queue| {
        finalized_out_queue.with(|finalized_out_queue| {
            debug_assert!(finalized_out_queue.is_empty());
            *finalized_out_queue = foq;
        });
    });
    if obufsize != 0 {
        let q = dep.qlock();
        update_qsizes(&dep, &q, None, None, -obufsize, -ignore_obufsize);
    }
    ret(reds)
}

/// `erts_resume_processes`: returns how many were resumed.
// Port of erts/emulator/beam/erl_process.c:9413 (erts_resume_processes), OTP-29.1.1.
fn resume_dist_senders(senders: crate::ErtsProcList) -> usize {
    if senders.is_empty() {
        return 0;
    }
    crate::erl_process::erts_scheduler().erts_resume_processes(senders)
}

/// `erts_dist_port_not_busy(prt)`: the connection's port left the busy state (io.c
/// set_busy_port); the dist command task writes the finalized queue and resumes the senders
/// suspended on the entry once everything is written.
// Port of erts/emulator/beam/dist.c (erts_dist_port_not_busy), OTP-29.1.1.
pub(crate) fn erts_dist_port_not_busy(port: &crate::port::Port) {
    let dep = port
        .dist_entry()
        .expect("a distribution port has its dist entry");
    erts_schedule_dist_command(&dep, port.id());
}

/// The two atoms of a named process destination.
// Port of erts/emulator/beam/bif.c (do_send, arity-two atom tuple), OTP-29.1.1.
pub(crate) fn name_node_tuple(target: Term) -> Option<(Atom, Atom)> {
    let (name, node) = arinsal_term::raw::Tuple2::try_from(target).ok()?.pair();
    Some((name.as_atom()?, node.as_atom()?))
}

// Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_notification_1), OTP-29.1.1.
fn get_data_notification(p: &mut crate::CP<'_>, handle: Term) -> Term {
    let (dep, conn_id) = match proc_dist_entry_dhandle(p, handle) {
        Ok(found) => found,
        Err(exc) => return erts_bif_prep_error(p, exc),
    };
    let caller = p
        .process()
        .self_pid()
        .expect("a distribution controller has a pid");
    // The caller is the only one that can consume from this queue and the only one that
    // can set the notify field.
    let receiver = {
        let entry = dep.rlock();
        if dep.connection_id() != conn_id {
            drop(entry);
            return badarg(p);
        }
        debug_assert_eq!(Pid::from_term(dep.cid()), Some(caller));
        if dep.notify.load(Ordering::Relaxed) {
            // Already requested.
            None
        } else if dep.total_qsize.load(Ordering::Acquire) > 0 {
            // Notify ourselves.
            Some(caller)
        } else {
            // Empty queue; set the notify field.
            dep.notify.swap(true, Ordering::SeqCst);
            (dep.total_qsize.load(Ordering::SeqCst) > 0 && dep.notify.swap(false, Ordering::SeqCst))
                .then_some(caller)
        }
    };
    if let Some(receiver) = receiver {
        notify_dist_data(Some(p), receiver);
    }
    Term::atom(arinsal_term::atoms::OK)
}

// Port of erts/emulator/beam/dist.c (dist_ctrl_input_handler_2), OTP-29.1.1.
fn input_handler(p: &mut crate::CP<'_>, handle: Term, handler: Term) -> Term {
    let Some((dep, conn_id)) = parse_dhandle(handle) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_NOTSUP);
    };
    let entry = dep.rlock();
    let own = proc_get_dist_entry(p) == std::ptr::from_ref::<node_tables::DistEntry>(&dep);
    if !own && !dep.cid().is_port() {
        drop(entry);
        return badarg(p);
    }
    if !handler.is_pid() || dep.connection_id() != conn_id {
        drop(entry);
        return badarg(p);
    }
    dep.input_handler.store(handler.word(), Ordering::Relaxed);
    drop(entry);
    Term::atom(arinsal_term::atoms::OK)
}

// Port of erts/emulator/beam/dist.c (dist_ctrl_get_opt_2), OTP-29.1.1.
fn get_opt(p: &mut crate::CP<'_>, handle: Term, option: Term) -> Term {
    let (dep, conn_id) = match proc_dist_entry_dhandle(p, handle) {
        Ok(found) => found,
        Err(exc) => return erts_bif_prep_error(p, exc),
    };
    let entry = dep.rlock();
    if dep.connection_id() != conn_id || option != crate::atom_cache::put("get_size") {
        drop(entry);
        return badarg(p);
    }
    boolean(entry.rest.opts.with(|opts| *opts) & node_tables::ERTS_DIST_CTRL_OPT_GET_SIZE != 0)
}

// Port of erts/emulator/beam/dist.c (dist_ctrl_set_opt_3), OTP-29.1.1.
fn set_opt(p: &mut crate::CP<'_>, handle: Term, option: Term, value: Term) -> Term {
    let (dep, conn_id) = match proc_dist_entry_dhandle(p, handle) {
        Ok(found) => found,
        Err(exc) => return erts_bif_prep_error(p, exc),
    };
    let entry = dep.rlock();
    if dep.connection_id() != conn_id || option != crate::atom_cache::put("get_size") {
        drop(entry);
        return badarg(p);
    }
    let previous = entry.rest.opts.with(|opts| {
        let previous = *opts & node_tables::ERTS_DIST_CTRL_OPT_GET_SIZE != 0;
        match boolean_value(value) {
            Some(true) => *opts |= node_tables::ERTS_DIST_CTRL_OPT_GET_SIZE,
            Some(false) => *opts &= !node_tables::ERTS_DIST_CTRL_OPT_GET_SIZE,
            None => return None,
        }
        Some(previous)
    });
    drop(entry);
    match previous {
        Some(previous) => boolean(previous),
        None => badarg(p),
    }
}

// Port of erts/emulator/beam/dist.c (dist_get_stat_1), OTP-29.1.1.
fn get_stat(p: &mut crate::CP<'_>, handle: Term) -> Term {
    let Some((dep, conn_id)) = parse_dhandle(handle) else {
        return badarg(p);
    };
    let (read, write, pend) = {
        let entry = dep.rlock();
        if dep.connection_id() != conn_id {
            drop(entry);
            return badarg(p);
        }
        (
            dep.in_.load(Ordering::Relaxed),
            dep.out.load(Ordering::Relaxed),
            dep.total_qsize.load(Ordering::Relaxed),
        )
    };
    tuple(
        p,
        vec![
            Term::atom(arinsal_term::atoms::OK),
            integer(read),
            integer(write),
            integer(u64::try_from(pend).unwrap_or(0)),
        ],
    )
}

/// `ERTS_PROC_GET_DIST_ENTRY(c_p)`: the entry of the connection `c_p` controls, null when
/// none.
// Port of erts/emulator/beam/erl_process.h (ERTS_PROC_GET_DIST_ENTRY), OTP-29.1.1.
fn proc_get_dist_entry(p: &crate::CP<'_>) -> *const node_tables::DistEntry {
    crate::proc_create::raw::erts_psd_get_ptr(
        p.process().psd(),
        crate::proc_create::raw::ERTS_PSD_DIST_ENTRY,
    )
    .cast_const()
    .cast()
}

/// The head of the `dist_ctrl_*` BIFs of the controlling process: `EXC_NOTSUP` when the
/// caller controls no connection, `BADARG` when `handle` is not a dhandle of that entry.
// Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_1, dist_ctrl_get_opt_2, ...:
// `dep = ERTS_PROC_GET_DIST_ENTRY(BIF_P)`, `erts_dhandle_to_dist_entry(...) != dep`),
// OTP-29.1.1.
fn proc_dist_entry_dhandle(
    p: &crate::CP<'_>,
    handle: Term,
) -> Result<(node_tables::DistEntryRef, u32), u64> {
    let own = proc_get_dist_entry(p);
    if own.is_null() {
        return Err(arinsal_term::exc::EXC_NOTSUP);
    }
    match parse_dhandle(handle) {
        Some((dep, conn_id)) if std::ptr::from_ref::<node_tables::DistEntry>(&dep) == own => {
            Ok((dep, conn_id))
        }
        _ => Err(arinsal_term::exc::EXC_BADARG),
    }
}

fn tuple(p: &mut crate::CP<'_>, values: Vec<Term>) -> Term {
    TermBuilder::new(p.heap_mut()).tuple(&values)
}

fn boolean(value: bool) -> Term {
    Term::atom(if value {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    })
}
fn boolean_value(term: Term) -> Option<bool> {
    match term.as_atom()? {
        arinsal_term::atoms::TRUE => Some(true),
        arinsal_term::atoms::FALSE => Some(false),
        _ => None,
    }
}
fn integer(value: u64) -> Term {
    Term::small(value as i64).expect("controller statistic fits small int")
}
/// `BIF_ERROR(BIF_P, BADARG)` of a BIF helper: `THE_NON_VALUE` with `freason = BADARG`.
// Port of erts/emulator/beam/bif.h (BIF_ERROR), OTP-29.1.1.
fn badarg(p: &mut crate::CP<'_>) -> Term {
    erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG)
}

/// `node/0`: `erts_this_node->sysname`.
// Port of erts/emulator/beam/dist.c (node_0), OTP-29.1.1.
pub(crate) extern "C" fn node_0(
    _c_p: *mut arinsal_beamasm::ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(crate::natives::node::node_0_term()))
}

/// `node/1`.
// Port of erts/emulator/beam/dist.c (node_1), OTP-29.1.1.
pub(crate) extern "C" fn node_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [term] = crate::bif_table::bif_args::<1>(reg);
    // Port of erts/emulator/beam/dist.c:6219-6225 (node_1): BIF_ERROR(BIF_P, BADARG) for a
    // term that is not a node container. `i_bif` calls this with no `c_p->current`.
    crate::native_hooks::from_raw(match crate::natives::node::node(term) {
        Some(name) => crate::native_hooks::raw(name),
        None => crate::natives::bif::bif_badarg(c_p).tagged_word(),
    })
}

/// `erlang:dist_get_stat/1`.
// Port of erts/emulator/beam/dist.c:4489 (dist_get_stat_1), OTP-29.1.1.
pub(crate) extern "C" fn dist_get_stat_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(get_stat(p, handle).word())
}

/// `erlang:dist_ctrl_get_opt/2`.
// Port of erts/emulator/beam/dist.c:4452 (dist_ctrl_get_opt_2), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_get_opt_2(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle, option] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(get_opt(p, handle, option).word())
}

/// `erlang:dist_ctrl_set_opt/3`.
// Port of erts/emulator/beam/dist.c:4408 (dist_ctrl_set_opt_3), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_set_opt_3(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle, option, value] = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(set_opt(p, handle, option, value).word())
}

/// `erts_internal:get_dflags/0`.
// Port of erts/emulator/beam/dist.c:5543 (erts_internal_get_dflags_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_get_dflags_0(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(get_dflags(p).word())
}

/// `erts_internal:get_creation/0`.
// Port of erts/emulator/beam/dist.c:5571 (erts_internal_get_creation_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_get_creation_0(
    _c_p: *mut arinsal_beamasm::ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(get_creation().word())
}

/// `erts_internal:new_connection/1`.
// Port of erts/emulator/beam/dist.c:5588 (erts_internal_new_connection_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_new_connection_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [node] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(new_connection(p, node).word())
}

/// `erts_internal:abort_pending_connection/2`.
// Port of erts/emulator/beam/dist.c:5693 (erts_internal_abort_pending_connection_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_abort_pending_connection_2(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [node, dhandle] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(abort_pending_connection(p, node, dhandle).word())
}

/// `erts_internal:create_dist_channel/3`.
// Port of erts/emulator/beam/dist.c:5127 (erts_internal_create_dist_channel_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_create_dist_channel_3(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<3>(reg);
    crate::native_hooks::from_raw(create_channel(p, &args).word())
}

/// `net_kernel:dflag_unicode_io/1`.
// Port of erts/emulator/beam/dist.c:6670 (net_kernel_dflag_unicode_io_1), OTP-29.1.1.
pub(crate) extern "C" fn net_kernel_dflag_unicode_io_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [pid] = crate::bif_table::bif_args::<1>(reg);
    if pid.is_pid() {
        return crate::native_hooks::from_raw(Term::atom(arinsal_term::atoms::TRUE).word());
    }
    if pid.classify() != TermKind::Pid {
        return crate::natives::bif::bif_badarg(c_p);
    }
    let Some(dep) = node_tables::external_dist_entry(pid) else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    if dep.is_this() {
        return crate::native_hooks::from_raw(Term::atom(arinsal_term::atoms::TRUE).word());
    }
    let unicode_io = dep.rlock().dflags & node_tables::DFLAG_UNICODE_IO != 0;
    crate::native_hooks::from_raw(
        Term::atom(if unicode_io {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        })
        .word(),
    )
}

/// `erlang:dist_ctrl_input_handler/2`.
// Port of erts/emulator/beam/dist.c:4532 (dist_ctrl_input_handler_2), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_input_handler_2(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle, handler] = crate::bif_table::bif_args::<2>(reg);
    crate::native_hooks::from_raw(input_handler(p, handle, handler).word())
}

/// `erlang:dist_ctrl_get_data_notification/1`.
// Port of erts/emulator/beam/dist.c:4272 (dist_ctrl_get_data_notification_1), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_get_data_notification_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(get_data_notification(p, handle).word())
}

/// `print_suspended_on_de(to, to_arg, dep)`: the processes suspended on the entries of one
/// list that are held by pointer, which are the FREE ones (`!is_internal_pid(curr->u.pid)`).
// Port of erts/emulator/beam/dist.c (print_suspended_on_de), OTP-29.1.1.
fn print_suspended_on_de(
    to: &mut impl std::io::Write,
    tables: &node_tables::DistTables,
    list: node_tables::DeList,
) {
    tables.walk(list, |dep| {
        for curr in dep.out_queue_blocked().suspended.iter() {
            if let crate::erl_process::proc_list::ErtsProcListU::P(p) = &curr.u {
                crate::r#break::print_process_info(to, p.ptr(), 0);
            }
        }
    });
}

/// `erts_dist_print_procs_suspended_on_de(to, to_arg)`: hidden entries, then visible ones,
/// walked with no dist lock: the caller (break.c process_info) blocks thread progress or
/// crash dumps.
// Port of erts/emulator/beam/dist.c (erts_dist_print_procs_suspended_on_de), OTP-29.1.1.
pub(crate) fn erts_dist_print_procs_suspended_on_de(to: &mut impl std::io::Write) {
    let tables = node_tables::erts_dist_table_read(false);
    print_suspended_on_de(to, &tables, node_tables::DeList::Hidden);
    print_suspended_on_de(to, &tables, node_tables::DeList::Visible);
}

#[cfg(test)]
mod external_dist_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_external::dist::erts_encode_ext_dist_header_finalize;

    /// `dep->dflags` and `dep->cache` of a connection the output tests encode for.
    struct TestConn {
        flags: u64,
        cache: node_tables::ErtsDistCache,
    }

    impl TestConn {
        fn new(flags: u64) -> Self {
            Self {
                flags,
                cache: node_tables::ErtsDistCache::default(),
            }
        }
    }
    use arinsal_etf::OwnedTerm;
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
        crate::fixture_code::load(&mut vm, &beam).unwrap();
        let actual = vm
            .eval_scheduled("dist_missing_send_diff", "run", &[], 2)
            .unwrap();
        assert_eq!(expected, arinsal_difftest::CallResult::Ok(actual.term));
    }

    #[test]
    fn create_cache_starts_empty() {
        let mut cache = node_tables::ErtsDistCache::default();
        assert!(
            cache
                .in_arr
                .get_mut()
                .iter()
                .all(|atom| atom.is_non_value())
        );
        assert_eq!(cache.out_arr.get_mut().out(0), None);
    }

    fn heap_term(heap: &mut arinsal_term::VecHeap, term: &OwnedTerm) -> Term {
        arinsal_term::from_owned(term, heap).unwrap()
    }

    /// What a sender sets on its context: the control tuple `control` rebuilt in
    /// `ctx->ctl_heap`, and the payload.
    fn prepare(ctx: &mut ErtsDSigSendContext, control: Term, message: Option<Term>) {
        let arity = arinsal_term::erl_term::tuple_arity(control).unwrap();
        let elements: Vec<Term> = (0..arity)
            .map(|ix| arinsal_term::erl_term::tuple_element(control, ix).unwrap())
            .collect();
        ctx.set_ctl(elements[0].as_small().unwrap(), &elements[1..]);
        ctx.set_msg(message);
    }

    /// Encode a signal as a send without a process does: its output buffers.
    fn queue(state: &TestConn, control: Term, message: Option<Term>) -> ErtsDistOutputBuf {
        let mut ctx = ErtsDSigSendContext::default();
        prepare(&mut ctx, control, message);
        let acmp = arinsal_external::dist::ErtsAtomCacheMap::default();
        let acmp =
            (state.flags & arinsal_external::dist::DFLAG_DIST_HDR_ATOM_CACHE != 0).then_some(&acmp);
        let mut obufs = ctx.encode_no_proc(state.flags, acmp);
        let obuf = obufs.pop_front().unwrap();
        assert!(obufs.is_empty());
        obuf
    }

    /// Finalize an output buffer as the output path does.
    fn pop_wire(state: &mut TestConn, mut packet: ErtsDistOutputBuf) -> Vec<u8> {
        erts_encode_ext_dist_header_finalize(
            &mut packet,
            Some(state.cache.out_arr.get_mut()),
            state.flags,
            &mut 0,
        );
        packet.to_vec()
    }

    #[test]
    fn dist_output_encodes_distribution_header_and_send_control() {
        crate::boot::test_init_atoms();
        let mut state = TestConn::new(node_tables::DFLAG_DIST_DEFAULT);
        let mut heap = arinsal_term::VecHeap::new();
        let control_owned = OwnedTerm::tuple(vec![
            OwnedTerm::Int(2),
            OwnedTerm::Atom("from@host".into()),
            OwnedTerm::Atom("to@host".into()),
        ]);
        let control = heap_term(&mut heap, &control_owned);
        let message = heap_term(&mut heap, &OwnedTerm::Int(9));
        let obuf = queue(&state, control, Some(message));
        let packet = pop_wire(&mut state, obuf);
        assert_eq!(&packet[..3], &[131, 68, 2]);
        let mut cache = arinsal_etf::AtomCache::new();
        let decoded = arinsal_etf::decode_dist_packet(&packet, &mut cache).unwrap();
        let terms = arinsal_etf::decode_dist_payload(&decoded).unwrap();
        assert_eq!(terms[0], control_owned);
        assert_eq!(terms[1], OwnedTerm::Int(9));
        // The second signal finds both atoms in the connection's cache: no atom text.
        let obuf = queue(&state, control, Some(message));
        let again = pop_wire(&mut state, obuf);
        assert!(again.len() < packet.len());
        let decoded = arinsal_etf::decode_dist_packet(&again, &mut cache).unwrap();
        assert_eq!(
            arinsal_etf::decode_dist_payload(&decoded).unwrap()[0],
            control_owned
        );
    }

    #[test]
    fn dist_output_without_header_flags_is_pass_through() {
        crate::boot::test_init_atoms();
        let mut state = TestConn::new(0);
        let mut heap = arinsal_term::VecHeap::new();
        let control = heap_term(
            &mut heap,
            &OwnedTerm::tuple(vec![OwnedTerm::Int(2), OwnedTerm::Atom("a".into())]),
        );
        let message = heap_term(&mut heap, &OwnedTerm::Int(9));
        let obuf = queue(&state, control, Some(message));
        let packet = pop_wire(&mut state, obuf);
        assert_eq!(
            packet,
            vec![112, 131, 104, 2, 97, 2, 119, 1, b'a', 131, 97, 9]
        );
    }

    #[test]
    fn dist_pending_signal_is_finalized_with_the_connection_flags() {
        crate::boot::test_init_atoms();
        let mut heap = arinsal_term::VecHeap::new();
        let control = heap_term(
            &mut heap,
            &OwnedTerm::tuple(vec![OwnedTerm::Int(2), OwnedTerm::Atom("a".into())]),
        );
        let mut ctx = ErtsDSigSendContext::default();
        prepare(&mut ctx, control, None);
        let mut obufs = ctx.encode_no_proc(node_tables::DFLAG_PENDING_DFLAGS, None);
        let mut packet = obufs.pop_front().unwrap();
        assert!(obufs.is_empty());
        assert_eq!(
            erts_encode_ext_dist_header_finalize(
                &mut packet,
                Some(&mut Default::default()),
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

    /// `update_qsizes` / `free_de_out_queues`: `total_qsize` counts every buffer by
    /// `size_obuf`, `qsize` leaves out the `ignore_busy` ones, and both return to zero when
    /// the queue is freed.
    #[test]
    fn dist_queue_sizes_keep_ignore_busy_out_of_qsize() {
        crate::nif_test_support::start_nif_test_scheduler();
        let sysname = global_atoms().intern("dist_queue_sizes@localhost").unwrap();
        let dep = node_tables::find_or_insert_dist_entry(sysname);
        let mut heap = arinsal_term::VecHeap::new();
        let control = heap_term(&mut heap, &OwnedTerm::tuple(vec![OwnedTerm::Int(2)]));
        let encode = |ignore_busy: bool| {
            let mut ctx = ErtsDSigSendContext::default();
            prepare(&mut ctx, control, None);
            ctx.ignore_busy = ignore_busy;
            ctx.encode_no_proc(0, None)
        };
        let mut counted = encode(false);
        let mut ignored = encode(true);
        let counted_buf = counted.front_mut().unwrap();
        let ignored_buf = ignored.front_mut().unwrap();
        assert!(!counted_buf.ignore_busy());
        assert!(ignored_buf.ignore_busy());
        // size_obuf: buffer record + ErlIOVec + data + an iov and binv slot per element.
        assert_eq!(
            counted_buf.size_obuf(),
            32 + 32 + counted_buf.size() + 24 * (counted_buf.iovec().len() + 1)
        );
        let (mut size, mut ignore) = (0, 0);
        add_obuf_sizes(&counted_buf, &mut size, &mut ignore);
        add_obuf_sizes(&ignored_buf, &mut size, &mut ignore);
        let counted_size = counted_buf.size_obuf() as i64;
        {
            let mut q = dep.qlock();
            let (mut empty_fill, mut qsize) = (false, 0);
            update_qsizes(
                &dep,
                &q,
                Some(&mut empty_fill),
                Some(&mut qsize),
                size,
                ignore,
            );
            assert!(empty_fill);
            assert_eq!(qsize, counted_size);
            q.out_queue.append(&mut counted);
            q.out_queue.append(&mut ignored);
        }
        assert_eq!(dep.total_qsize.load(Ordering::Relaxed), size);
        assert_eq!(dep.qsize.load(Ordering::Relaxed), size - ignore);
        let obuf = std::mem::take(&mut dep.qlock().out_queue);
        free_de_out_queues(&dep, obuf);
        assert_eq!(dep.total_qsize.load(Ordering::Relaxed), 0);
        assert_eq!(dep.qsize.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn dist_get_size_option_accepts_only_booleans() {
        crate::boot::test_init_atoms();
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
        crate::boot::test_init_atoms();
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
