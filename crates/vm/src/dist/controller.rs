//! The `erts_internal:dist_ctrl_*` BIFs a distribution controller calls: get and put data,
//! the data notification, the input handler, options and statistics, and the trap exports
//! `init_dist` creates.
//!
//! Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_1, dist_ctrl_put_data_2,
//! dist_ctrl_get_data_notification_1, dist_ctrl_input_handler_2, dist_ctrl_get_opt_2,
//! dist_ctrl_set_opt_3, dist_get_stat_1, init_dist), OTP-29.1.1.

use super::command::{ERTS_PORT_REDS_DIST_CMD_RESUMED, resume_dist_senders};
use super::net_message::erts_net_message;
use super::out_queue::{
    add_obuf_sizes, de_qflags_read, erts_dist_buf_busy_limit, get_suspended_on_de,
    notify_dist_data, subtract_obuf_sizes, update_qsizes,
};
use super::spawn::transcode_spawn_notsup;
use super::{badarg, boolean, boolean_value, integer, tuple};
use crate::natives::bif::{bump_reds, erts_bif_prep_error, erts_bif_yield_ret};
use crate::{Pid, node_tables};
use arinsal_external::dist::DistHeaderFinalize;
use arinsal_term::{Term, TermKind};
use std::sync::atomic::Ordering;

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
    let Some((dep, conn_id)) = node_tables::dhandle_to_dist_entry(handle) else {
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
        // A fatal decode error already schedules teardown of the distribution controller.
        let _ = erts_net_message(&dep, conn_id, &[], binp, bytes);
        process.erts_proc_lock_main();
        bump_reds(p, 5);
    })
    .is_none()
    {
        return badarg(p);
    }
    Term::atom(arinsal_term::atoms::OK)
}

// Port of erts/emulator/beam/dist.c (dist_ctrl_get_data_notification_1), OTP-29.1.1.
pub(super) fn get_data_notification(p: &mut crate::CP<'_>, handle: Term) -> Term {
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
pub(super) fn input_handler(p: &mut crate::CP<'_>, handle: Term, handler: Term) -> Term {
    let Some((dep, conn_id)) = node_tables::dhandle_to_dist_entry(handle) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_NOTSUP);
    };
    let entry = dep.rlock();
    let own = proc_get_dist_entry(p) == dep.as_ptr();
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
pub(super) fn get_opt(p: &mut crate::CP<'_>, handle: Term, option: Term) -> Term {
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
pub(super) fn set_opt(p: &mut crate::CP<'_>, handle: Term, option: Term, value: Term) -> Term {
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
pub(super) fn get_stat(p: &mut crate::CP<'_>, handle: Term) -> Term {
    let Some((dep, conn_id)) = node_tables::dhandle_to_dist_entry(handle) else {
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
) -> Result<(node_tables::DistEntryPtr, u32), u64> {
    let own = proc_get_dist_entry(p);
    if own.is_null() {
        return Err(arinsal_term::exc::EXC_NOTSUP);
    }
    match node_tables::dhandle_to_dist_entry(handle) {
        Some((dep, conn_id)) if dep.as_ptr().cast_const() == own => Ok((dep, conn_id)),
        _ => Err(arinsal_term::exc::EXC_BADARG),
    }
}
