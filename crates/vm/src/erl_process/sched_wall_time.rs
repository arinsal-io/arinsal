//! Scheduler wall-time requests of erl_process.c.
//!
//! Port of erts/emulator/beam/erl_process.c (ErtsSchedWallTimeReq, reply_sched_wall_time,
//! erts_sched_wall_time_request), OTP-29.1.1.

use crate::process::Message;
use crate::utils::uint_words;
use arinsal_term::{HeapAlloc, Term, TermBuilder};
use std::sync::atomic::AtomicUsize;

mod raw;

/// The request shared by `reply_sched_wall_time` on every regular scheduler.
// Port of erts/emulator/beam/erl_process.c (ErtsSchedWallTimeReq), OTP-29.1.1.
struct ErtsSchedWallTimeReq {
    refc: AtomicUsize,
    set: bool,
    enable: bool,
    proc: crate::ProcRef,
    ref_ids: [u32; 3],
    req_sched: usize,
    want_dirty_cpu: bool,
    want_dirty_io: bool,
}

#[inline]
fn wall_time_row_words(snapshot: crate::SchedulerWallTimeSnapshot) -> usize {
    4 + uint_words(snapshot.working_ns / 1_000) + uint_words(snapshot.total_ns / 1_000)
}

fn bld_wall_time_row<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    snapshot: crate::SchedulerWallTimeSnapshot,
) -> Term {
    let working = builder.int_from_u64(snapshot.working_ns / 1_000);
    let total = builder.int_from_u64(snapshot.total_ns / 1_000);
    builder.tuple3(
        Term::make_small(i64::from(snapshot.scheduler)),
        working,
        total,
    )
}

/// Builds one scheduler's reply via `erts_alloc_message_heap` and queues it directly.
// Port of erts/emulator/beam/erl_process.c:1209 (reply_sched_wall_time), OTP-29.1.1.
fn reply_sched_wall_time(esdp: &crate::ErtsSchedulerData, request: &ErtsSchedWallTimeReq) {
    if request.set {
        esdp.set_wall_time_enabled(request.enable);
    }

    const REF_WORDS: usize = 3; // ERTS_REF_THING_SIZE
    let current = (esdp.scheduler_id() == Some(request.req_sched))
        .then(|| request.proc.ptr().as_non_null().as_ptr());
    let from = Term::atom(arinsal_term::atoms::SYSTEM);
    let queue = |node, locks| {
        let _ = crate::erts_queue_message(esdp, &request.proc, locks, node);
    };

    if request.set {
        Message::alloc_message_heap(
            &request.proc,
            current,
            from,
            REF_WORDS,
            |hp| Term::local_ref(hp, request.ref_ids),
            queue,
        );
    } else if !esdp.scheduler_wall_time_enabled() {
        let sz = REF_WORDS + 3;
        Message::alloc_message_heap(
            &request.proc,
            current,
            from,
            sz,
            |hp| {
                let reference = Term::local_ref(hp, request.ref_ids);
                TermBuilder::new(hp).tuple2(reference, Term::atom(arinsal_term::atoms::UNDEFINED))
            },
            queue,
        );
    } else {
        let snapshot = esdp.scheduler_wall_time_snapshot();
        if esdp.scheduler_id() == Some(request.req_sched)
            && (request.want_dirty_cpu || request.want_dirty_io)
        {
            let dirty = esdp.dirty_scheduler_wall_time_snapshots(request.want_dirty_io);
            let sz = REF_WORDS
                + 3
                + (2 + wall_time_row_words(snapshot))
                + dirty
                    .iter()
                    .map(|row| 2 + wall_time_row_words(*row))
                    .sum::<usize>();
            Message::alloc_message_heap(
                &request.proc,
                current,
                from,
                sz,
                |hp| {
                    let reference = Term::local_ref(hp, request.ref_ids);
                    let mut builder = TermBuilder::new(hp);
                    let mut list = Term::NIL;
                    for row in dirty.into_iter().rev() {
                        let row_term = bld_wall_time_row(&mut builder, row);
                        list = builder.cons(row_term, list);
                    }
                    let row_term = bld_wall_time_row(&mut builder, snapshot);
                    list = builder.cons(row_term, list);
                    builder.tuple2(reference, list)
                },
                queue,
            );
        } else {
            let sz = REF_WORDS + 3 + wall_time_row_words(snapshot);
            Message::alloc_message_heap(
                &request.proc,
                current,
                from,
                sz,
                |hp| {
                    let reference = Term::local_ref(hp, request.ref_ids);
                    let mut builder = TermBuilder::new(hp);
                    let row_term = bld_wall_time_row(&mut builder, snapshot);
                    builder.tuple2(reference, row_term)
                },
                queue,
            );
        }
    }
}

/// Requests one `reply_sched_wall_time` per normal scheduler and returns the reference the
/// replies carry, or `THE_NON_VALUE` for a read while accounting is off. The calling BIF traps
/// to its gatherer.
// Port of erts/emulator/beam/erl_process.c:1382 (erts_sched_wall_time_request), OTP-29.1.1.
pub(crate) fn erts_sched_wall_time_request(
    p: &mut crate::CP<'_>,
    esdp: &crate::ErtsSchedulerData,
    set: bool,
    enable: bool,
    want_dirty_cpu: bool,
    want_dirty_io: bool,
) -> Term {
    if !set && !esdp.scheduler_wall_time_enabled() {
        return Term::NON_VALUE;
    }

    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
    let ref_ids = reference
        .local_ref_numbers()
        .expect("erts_make_ref returns an ordinary local reference");
    let request = ErtsSchedWallTimeReq {
        refc: AtomicUsize::new(esdp.scheduler_count()),
        set,
        enable,
        proc: crate::erts_current_proc_ref(esdp),
        ref_ids,
        req_sched: esdp
            .scheduler_id()
            .expect("scheduler wall-time request runs on a normal scheduler"),
        want_dirty_cpu,
        want_dirty_io,
    };
    raw::request_replies(esdp, request);
    reference
}
