//! The output queue of a connection: busy limit, queue flags and sizes, and waking the
//! controller when data is queued.
//!
//! Port of erts/emulator/beam/dist.c (erts_dist_buf_busy_limit, de_qflags_*, update_qsizes,
//! get_suspended_on_de, notify_dist_data, erts_schedule_dist_command), OTP-29.1.1.

use crate::{Pid, node_tables};
use arinsal_external::dist::{ErtsDistOutputBuf, ErtsDistOutputQueue};
use arinsal_term::Term;
use std::sync::atomic::{AtomicI64, Ordering};

/// `erts_dist_buf_busy_limit`: the bytes queued on an entry that make it busy (`+zdbbl`).
// Port of erts/emulator/beam/dist.c (erts_dist_buf_busy_limit), OTP-29.1.1.
pub(crate) static ERTS_DIST_BUF_BUSY_LIMIT: AtomicI64 = AtomicI64::new(1024 * 1024);

/// `erts_dist_buf_busy_limit`.
pub(crate) fn erts_dist_buf_busy_limit() -> i64 {
    ERTS_DIST_BUF_BUSY_LIMIT.load(Ordering::Relaxed)
}

/// `de_qflags_read(dep)`: without the queue lock.
// Port of erts/emulator/beam/dist.c (de_qflags_read), OTP-29.1.1.
pub(super) fn de_qflags_read(dep: &node_tables::DistEntry) -> u32 {
    dep.qflgs.load(Ordering::Relaxed)
}

/// `de_qflags_read_set(dep, set)`: `_q` is the held `dep->qlock`. Returns the old flags.
// Port of erts/emulator/beam/dist.c (de_qflags_read_set), OTP-29.1.1.
pub(super) fn de_qflags_read_set(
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
pub(super) fn get_suspended_on_de(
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
pub(super) fn update_qsizes(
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
pub(super) fn add_obuf_sizes(obuf: &ErtsDistOutputBuf, size: &mut i64, ignore_size: &mut i64) {
    let (sz, isz) = get_obuf_sizes(obuf);
    *size += sz;
    *ignore_size += isz;
}

/// `subtract_obuf_sizes(obuf, &size, &ignore_size)`.
// Port of erts/emulator/beam/dist.c (subtract_obuf_sizes), OTP-29.1.1.
pub(super) fn subtract_obuf_sizes(obuf: &ErtsDistOutputBuf, size: &mut i64, ignore_size: &mut i64) {
    let (sz, isz) = get_obuf_sizes(obuf);
    *size -= sz;
    *ignore_size -= isz;
}

/// `clear_de_out_queues(dep)`: `tmp_out_queue`, `out_queue` and `finalized_out_queue`
/// detached in that order; `q` is the held `dep->qlock`.
// Port of erts/emulator/beam/dist.c (clear_de_out_queues), OTP-29.1.1.
pub(super) fn clear_de_out_queues(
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
pub(super) fn free_de_out_queues(dep: &node_tables::DistEntry, mut obuf: ErtsDistOutputQueue) {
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
pub(super) fn notify_dist_data(c_p: Option<&crate::CP<'_>>, pid: Pid) {
    let queue = |_: &crate::ErtsSchedulerData, rp: &crate::ProcRef, rp_locks| {
        let mp = crate::erts_alloc_message(0);
        let msg = Term::atom(arinsal_term::atoms::DIST_DATA);
        crate::erts_queue_message(
            rp,
            rp_locks,
            mp,
            msg,
            Term::atom(arinsal_term::atoms::SYSTEM),
            None,
        );
    };
    crate::erts_get_scheduler_data(|esdp| {
        debug_assert!(esdp.as_normal().is_some());
        match c_p {
            Some(c_p) if c_p.process().pid() == pid => {
                c_p.with_proc_ref(|rp| queue(esdp, rp, crate::ERTS_PROC_LOCK_MAIN));
            }
            _ => {
                crate::erl_process::erts_proc_lookup(pid, |rp| {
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
pub(super) fn erts_schedule_dist_command(dep: &node_tables::DistEntry, id: Term) {
    if !dep.dist_cmd_scheduled.swap(true, Ordering::SeqCst) {
        crate::port::port_tab_lookup_raw(id, |port| {
            port.schedule_dist_cmd(&dep.dist_cmd);
        });
    }
}
