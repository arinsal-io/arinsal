//! `erts_dist_command`: writing the output queue of a connection to its port.
//!
//! Port of erts/emulator/beam/dist.c (erts_dist_command, dist_port_command(v),
//! erts_dist_port_not_busy), OTP-29.1.1.

use super::out_queue::{
    add_obuf_sizes, de_qflags_read, erts_dist_buf_busy_limit, erts_schedule_dist_command,
    get_suspended_on_de, subtract_obuf_sizes, update_qsizes,
};
use super::spawn::transcode_spawn_notsup;
use crate::node_tables;
use arinsal_external::dist::{
    DistHeaderFinalize, ErtsDistOutputBuf, ErtsDistOutputBufMut, ErtsDistOutputQueue,
};
use arinsal_term::Term;
use std::sync::atomic::Ordering;

/// Reductions per process resumed when a dist queue drains (dist.c).
pub(super) const ERTS_PORT_REDS_DIST_CMD_RESUMED: i64 = 5;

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
pub(super) fn dist_port_command(port: &crate::port::Port, obuf: &ErtsDistOutputBuf) -> usize {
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
pub(super) fn dist_port_commandv(port: &crate::port::Port, obuf: &ErtsDistOutputBuf) -> usize {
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
        crate::port::io::erts_deliver_port_exit(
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
            transcode_spawn_notsup(dep, &ctl);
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
            erts_dist_cmd_written(dep, size);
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
                erts_dist_cmd_written(dep, size);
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
                    let de_busy = de_qflags_read(dep) & node_tables::ERTS_DE_QFLG_BUSY != 0;
                    let mut qsize = 0;
                    update_qsizes(dep, &q, None, Some(&mut qsize), -obufsize, -ignore_obufsize);
                    obufsize = 0;
                    ignore_obufsize = 0;
                    if !busy_port(sched_flags) && de_busy && qsize < erts_dist_buf_busy_limit() {
                        get_suspended_on_de(dep, &mut q, node_tables::ERTS_DE_QFLG_BUSY)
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
                update_qsizes(dep, &q, None, None, -obufsize, -ignore_obufsize);
                obufsize = 0;
                ignore_obufsize = 0;
                // Unhandled buffers need to be put back first in the out queue.
                oq.append(&mut q.out_queue);
                q.out_queue = std::mem::take(&mut oq);
            }
            erts_schedule_dist_command(dep, port_id);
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
        update_qsizes(dep, &q, None, None, -obufsize, -ignore_obufsize);
    }
    ret(reds)
}

/// `erts_resume_processes`: returns how many were resumed.
// Port of erts/emulator/beam/erl_process.c:9413 (erts_resume_processes), OTP-29.1.1.
pub(super) fn resume_dist_senders(senders: crate::ErtsProcList) -> usize {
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
    erts_schedule_dist_command(dep, port.id());
}
