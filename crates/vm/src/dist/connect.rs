//! Setting up, aborting and auto-connecting a distribution connection, and the node-level
//! distribution flags, creation and atom cache state.
//!
//! Port of erts/emulator/beam/dist.c (init_dist, ErtsSetupConnDistCtrl, setup_connection_*,
//! erts_internal_create_dist_channel_3, erts_auto_connect, erts_abort_pending_connection_rwunlock,
//! erts_is_this_node_alive), OTP-29.1.1.

use super::command::{
    ERTS_PORT_REDS_DIST_CMD_RESUMED, dist_port_command, dist_port_commandv, resume_dist_senders,
};
use super::out_queue::{
    erts_schedule_dist_command, free_de_out_queues, get_suspended_on_de, notify_dist_data,
};
use super::raw;
use super::{badarg, boolean, integer, tuple};
use crate::natives::bif::{bump_reds, erts_bif_yield_ret};
use crate::{Pid, Process, node_tables};
use arinsal_term::{Atom, Term, TermBuilder, global_atoms};
use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::Ordering;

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
pub(super) fn get_dflags(p: &mut crate::CP<'_>) -> Term {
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
pub(super) fn get_creation() -> Term {
    let creation = node_tables::this_node().1;
    if creation == 0 {
        Term::atom(arinsal_term::atoms::UNDEFINED)
    } else {
        integer(u64::from(creation))
    }
}

/// `is_node_name_atom(a)`: returns `Some(atom)` when `a` is an atom naming `name@host`.
// Port of erts/emulator/beam/dist.c:815-851 (is_node_name, is_node_name_atom), OTP-29.1.1.
pub(crate) fn is_node_name_atom(term: Term) -> Option<Atom> {
    let atom = term.as_atom()?;
    let text = global_atoms().text(atom);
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
pub(super) fn new_connection(p: &mut crate::CP<'_>, node: Term) -> Term {
    let Some(node_atom) = is_node_name_atom(node) else {
        return badarg(p);
    };
    let Some((dep, conn_id)) = node_tables::new_connection(node_atom) else {
        return badarg(p);
    };
    node_tables::erts_make_dhandle(p, &dep, conn_id)
}

/// Port of erts/emulator/beam/dist.c:5693 (erts_internal_abort_pending_connection_2), OTP-29.1.1.
pub(super) fn abort_pending_connection(p: &mut crate::CP<'_>, node: Term, dhandle: Term) -> Term {
    let Some(node_atom) = node.as_atom() else {
        return badarg(p);
    };
    let Some((dep, conn_id)) = node_tables::dhandle_to_dist_entry(dhandle) else {
        return badarg(p);
    };
    if node_tables::find_dist_entry(node_atom) != Some(dep) || dep.is_this() {
        return badarg(p);
    }
    let (not_connected, reds) = abort_pending_connection_locally(&dep, conn_id);
    if reds > 0 {
        bump_reds(p, i32::try_from(reds).unwrap_or(i32::MAX));
    }
    boolean(not_connected)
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
pub(super) fn create_channel(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let caller = p
        .process()
        .self_pid()
        .expect("a distribution controller has a pid");
    let badarg_res = Term::atom(arinsal_term::atoms::BADARG);
    use crate::erl_process::process_lock::{
        ERTS_P2P_FLG_INC_REFC, ERTS_PROC_LOCK_MAIN, ERTS_PROC_LOCK_STATUS,
    };
    let Some(net_kernel) = global_atoms().get("net_kernel").and_then(|name| {
        crate::register::erts_whereis_process(
            Some(p.proc_ptr()),
            ERTS_PROC_LOCK_MAIN,
            name,
            ERTS_PROC_LOCK_STATUS,
            ERTS_P2P_FLG_INC_REFC,
        )
    }) else {
        return badarg_res;
    };
    // `true_nk = ERTS_PROC_GET_DIST_ENTRY(net_kernel) == erts_this_dist_entry` under its
    // STATUS lock.
    let true_nk = crate::proc_create::raw::erts_psd_get_ptr(
        net_kernel.psd(),
        crate::proc_create::raw::ERTS_PSD_DIST_ENTRY,
    )
    .cast::<arinsal_term::DistEntryHead>()
        == arinsal_term::erts_this_dist_entry();
    net_kernel.erts_proc_unlock(ERTS_PROC_LOCK_STATUS);
    let net_kernel = net_kernel.adopt_pid2proc_refc();
    if !true_nk {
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
            let Some(result) = crate::port::port_tab_lookup_raw(port_id, |port| {
                // erl_port.h (erts_id2port_sflgs): take the port before the entry lock.
                let _port_lock = port.lock().try_lock().unwrap_or_else(|| {
                    let process = p.process();
                    process.erts_proc_unlock_main();
                    let guard = port.guard();
                    process.erts_proc_lock_main();
                    guard
                });
                let mut entry = dep.rwlock();
                if entry.state != node_tables::ConnState::Pending
                    || !port.valid_state(crate::drv::SFLGS_INVALID_LOOKUP)
                    || port.driver().flags() & crate::port::ERL_DRV_FLAG_SOFT_BUSY == 0
                    || port.dist_entry().is_some()
                    || dep.cid() != Term::NIL
                {
                    return None;
                }
                if entry.rest.pending_nodedown {
                    return Some(Err(suspend_nodeup(p, &mut entry, args)));
                }
                let conn_id = dep.connection_id();
                port.set_distribution(true);
                port.erts_prtsd_set(crate::drv::ERTS_PRTSD_DIST_ENTRY, dep.as_ptr().cast());
                port.erts_prtsd_set(
                    crate::drv::ERTS_PRTSD_CONN_ID,
                    std::ptr::without_provenance_mut(conn_id as usize),
                );
                entry.rest.send = Some(if port.driver().has_outputv() {
                    dist_port_commandv
                } else {
                    dist_port_command
                });
                if !setup_connection_epiloge_rwunlock(
                    p.as_ptr(),
                    &dep,
                    entry,
                    port_id,
                    args[0],
                    flags,
                    creation,
                    caller,
                    net_kernel,
                ) {
                    port.set_distribution(false);
                    port.erts_prtsd_set(crate::drv::ERTS_PRTSD_DIST_ENTRY, std::ptr::null_mut());
                    port.erts_prtsd_set(crate::drv::ERTS_PRTSD_CONN_ID, std::ptr::null_mut());
                    return None;
                }
                let mut disable = crate::drv::BUSY_MSGQ_DISABLED;
                port.busy_msgq_limits(Some(&mut disable), None);
                let handle = node_tables::erts_make_dhandle(p, &dep, conn_id);
                // The controller takes the reference from erts_find_or_insert_dist_entry.
                node_tables::raw::dist_entry_into_raw(dep);
                Some(Ok(handle))
            })
            .flatten() else {
                return badarg_res;
            };
            match result {
                Ok(handle) => (arinsal_term::atoms::OK, handle),
                Err(yielded) => return yielded,
            }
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

erts_cache_aligned! {
    /// `no_caches`: the atom caches allocated by `create_cache`, for `erts_dist_cache_size`.
    // Port of erts/emulator/beam/dist.c:210 (no_caches), OTP-29.1.1.
    static NO_CACHES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
}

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
pub(super) fn delete_cache(cache: Option<Box<node_tables::ErtsDistCache>>) {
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
    if p.process()
        .proc_state()
        .read_acqb()
        .intersects(crate::psflg::EXITING)
    {
        return badarg_res;
    }
    let dep = node_tables::DistEntryPtr::from_entry(&scdcp.dep);
    let entry = dep.rwlock();
    if entry.state != node_tables::ConnState::Pending {
        return badarg_res;
    }
    let conn_id = dep.connection_id();
    if dep.cid() != Term::NIL {
        return badarg_res;
    }
    // ERTS_PROC_GET_DIST_ENTRY(c_p): net_kernel (erts_this_dist_entry) or a controller.
    if crate::proc_create::raw::has_process_dist_entry(c_p) {
        return badarg_res;
    }
    crate::proc_create::raw::set_process_dist_entry(c_p, Some(scdcp.dep));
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
        &dep,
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
        return node_tables::erts_make_dhandle(p, &dep, conn_id);
    };
    // *bpp = new_message_buffer(ERTS_DHANDLE_SIZE)
    let mut bp =
        arinsal_term::message::MessageHeapBlock::with_words(node_tables::ERTS_DHANDLE_SIZE);
    let dhandle = node_tables::erts_build_dhandle(&mut bp, &dep, conn_id);
    *bpp = Some(bp);
    dhandle
}

/// Notify the live net_kernel and release the lookup reference before connecting the entry.
// Port of erts/emulator/beam/dist.c:5385 (setup_connection_epiloge_rwunlock), OTP-29.1.1.
fn notify_dist_ctrlr(net_kernel: crate::ProcRef, ctrlr: Term, node: Term, setup_pid: Pid) -> bool {
    let mut msgq = net_kernel.erts_proc_lock_msgq();
    if net_kernel
        .proc_state()
        .read_nob()
        .intersects(crate::psflg::EXITING)
        || crate::proc_create::raw::erts_psd_get_ptr(
            net_kernel.psd(),
            crate::proc_create::raw::ERTS_PSD_DIST_ENTRY,
        )
        .cast::<arinsal_term::DistEntryHead>()
            != arinsal_term::erts_this_dist_entry()
    {
        return false;
    }

    let from = Term::atom(arinsal_term::atoms::SYSTEM);
    let mut rp_locks = 0;
    let (mut mp, mut hp) = crate::erts_alloc_message_heap(&net_kernel, &mut rp_locks, 5);
    let msg = hp.build(&mut mp, 5, |heap| {
        TermBuilder::new(heap).tuple4(
            Term::atom(arinsal_term::atoms::DIST_CTRLR),
            ctrlr,
            node,
            setup_pid.into(),
        )
    });
    crate::erts_queue_message(&net_kernel, rp_locks, mp, msg, from, Some(&mut msgq));
    drop(hp);
    true
}

/// `erts_auto_connect`: an idle entry goes pending and net_kernel gets
/// `{auto_connect, Node, DHandle}`. An entry another thread moved out of idle is left alone.
/// Without a `net_kernel` the pending connection is aborted (dist.c abort_pending_connection,
/// with schedule_con_monitor_link_seq_cleanup of its `mld`) and the result is `false`.
// Port of erts/emulator/beam/dist.c:5713 (erts_auto_connect), OTP-29.1.1.
pub(super) fn erts_auto_connect(p: &mut crate::CP<'_>, dep: &node_tables::DistEntry) -> bool {
    let mut entry = dep.rwlock();
    if entry.state != node_tables::ConnState::Idle {
        return true;
    }
    node_tables::erts_set_dist_entry_pending(dep, &mut entry);
    let conn_id = dep.connection_id();
    drop(entry);
    // `net_kernel = erts_whereis_process(proc, proc_locks, am_net_kernel, nk_locks, 0)`
    // with `nk_locks = ERTS_PROC_LOCK_MSGQ`.
    let nk_locks = crate::ERTS_PROC_LOCK_MSGQ;
    let queued = global_atoms().get("net_kernel").and_then(|name| {
        crate::register::erts_whereis_process(
            Some(p.proc_ptr()),
            crate::ERTS_PROC_LOCK_MAIN,
            name,
            nk_locks,
            0,
        )
    });
    let queued = queued.map(|net_kernel| {
        let sender = p.process();
        let mut msgq = crate::MsgqLock::from_held(net_kernel.native_abi());
        // `if (proc == net_kernel) nk_locks |= ERTS_PROC_LOCK_MAIN`.
        let mut rp_locks = if std::ptr::eq(sender, net_kernel.process()) {
            crate::ERTS_PROC_LOCK_MAIN
        } else {
            0
        };
        // {auto_connect, Node, DHandle} with the erts_build_dhandle {ConnId, MagicRef}
        // handle, in `erts_alloc_message_heap(net_kernel, &nk_locks, ..)`.
        let sz = 4 + node_tables::ERTS_DHANDLE_SIZE;
        let (mut mp, mut hp) = crate::erts_alloc_message_heap(&net_kernel, &mut rp_locks, sz);
        let msg = hp.build(&mut mp, sz, |hp| {
            let dhandle = node_tables::erts_build_dhandle(hp, dep, conn_id);
            TermBuilder::new(hp).tuple3(
                crate::atom_cache::put("auto_connect"),
                Term::atom(dep.sysname),
                dhandle,
            )
        });
        mp.message_words_mut()
            .set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
        crate::erts_queue_proc_message(sender, &net_kernel, rp_locks, mp, msg, Some(&mut msgq));
        drop(hp);
        // `erts_proc_unlock(net_kernel, nk_locks)`.
        drop(msgq);
    });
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

        raw::schedule_con_monitor_link_seq_cleanup(
            mld,
            raw::DistSeqTree::default(),
            None,
            Term::NON_VALUE,
            Term::NON_VALUE,
        );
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

/// `erts_is_this_node_alive()`: the same result as `erlang:is_alive()`. `erts_is_alive` is only
/// set once a node name is set, not when a dynamic node name is enabled; that case is the
/// persistent term `{erts_internal, dynamic_node_name}` not being `false`.
// Port of erts/emulator/beam/dist.c:5073 (erts_is_this_node_alive), OTP-29.1.1.
pub(crate) fn erts_is_this_node_alive() -> bool {
    if node_tables::is_alive() {
        return true;
    }
    let mut tmp_heap = [0u64; 3];
    let dyn_name_key = arinsal_term::raw::Uninit::from(&mut tmp_heap[..]).tuple2_at(
        Term::atom(arinsal_term::atoms::ERTS_INTERNAL),
        Term::atom(arinsal_term::atoms::DYNAMIC_NODE_NAME),
    );
    arinsal_pterm::global_store()
        .get(dyn_name_key)
        .is_some_and(|value| value != Term::atom(arinsal_term::atoms::FALSE))
}
