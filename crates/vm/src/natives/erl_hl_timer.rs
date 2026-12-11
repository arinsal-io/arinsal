//! The BIF timer BIFs of erl_hl_timer.c.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (send_after_3, send_after_4, start_timer_3,
//! start_timer_4, cancel_timer_1, cancel_timer_2, read_timer_1, read_timer_2,
//! access_bif_timer, access_sched_local_btm, try_access_sched_remote_btm,
//! bif_timer_access_request, no_timer_result, parse_bif_timer_options), OTP-29.1.1.
//! Each BIF is `bif_table[].f`, called with `(c_p, reg, I)`. A timer is created on the wheel of
//! the scheduler the caller runs on, reached through the process (`erts_proc_sched_data(c_p)`);
//! a timer on another scheduler's wheel is accessed by a request to that scheduler, the
//! synchronous form then traps to `erts_internal:await_result/1` and the asynchronous form
//! gets its answer as a message.

pub(crate) mod raw;

use crate::Pid;
use crate::erl_process::timer::{access_btm, parse_timeout_pos, setup_bif_timer};
use crate::natives::bif::{badarg_ext, erts_bif_prep_error, erts_bif_prep_trap_ret};
use crate::process::Message;
use crate::twheel::TIMER_WHEEL_MSEC;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::message::MessageHeapBuilder;
use arinsal_term::{Term, TermKind, atoms, exc};

macro_rules! timer_bif {
    ($name:ident, $arity:literal, $body:expr) => {
        #[doc = concat!("`", stringify!($name), "`.")]
        pub(crate) extern "C" fn $name(
            c_p: *mut ProcessHeader,
            reg: *mut Term,
            _i: arinsal_term::ErtsCodePtr,
        ) -> Term {
            let p = &mut crate::CP::bif_p(c_p);
            let args = crate::bif_table::bif_args::<$arity>(reg);
            let body: fn(&mut crate::CP<'_>, &[Term]) -> Term = $body;
            body(p, &args)
        }
    };
}

// Port of erts/emulator/beam/erl_hl_timer.c (send_after_3), OTP-29.1.1.
timer_bif!(send_after_3, 3, |p, a| bif_timer(p, a, false));
// Port of erts/emulator/beam/erl_hl_timer.c (send_after_4), OTP-29.1.1.
timer_bif!(send_after_4, 4, |p, a| bif_timer(p, a, false));
// Port of erts/emulator/beam/erl_hl_timer.c (start_timer_3), OTP-29.1.1.
timer_bif!(start_timer_3, 3, |p, a| bif_timer(p, a, true));
// Port of erts/emulator/beam/erl_hl_timer.c (start_timer_4), OTP-29.1.1.
timer_bif!(start_timer_4, 4, |p, a| bif_timer(p, a, true));
// Port of erts/emulator/beam/erl_hl_timer.c (cancel_timer_1), OTP-29.1.1.
timer_bif!(cancel_timer_1, 1, |p, a| access_bif_timer(
    p, a[0], true, false, true
));
// Port of erts/emulator/beam/erl_hl_timer.c (cancel_timer_2), OTP-29.1.1.
timer_bif!(cancel_timer_2, 2, |p, a| {
    let Some(options) = parse_bif_timer_options(a[1], true, true, false) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    access_bif_timer(p, a[0], true, options.asynchronous, options.info)
});
// Port of erts/emulator/beam/erl_hl_timer.c (read_timer_1), OTP-29.1.1.
timer_bif!(read_timer_1, 1, |p, a| access_bif_timer(
    p, a[0], false, false, true
));
// Port of erts/emulator/beam/erl_hl_timer.c (read_timer_2), OTP-29.1.1.
timer_bif!(read_timer_2, 2, |p, a| {
    let Some(options) = parse_bif_timer_options(a[1], true, false, false) else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    access_bif_timer(p, a[0], false, options.asynchronous, true)
});

/// The options `parse_bif_timer_options` read.
#[derive(Clone, Copy, Default)]
struct TimerOptions {
    asynchronous: bool,
    info: bool,
    absolute: bool,
}

/// `parse_bif_timer_options`: each option the BIF does not take (its out pointer is NULL) is
/// a bad option, as is anything but a proper list of `{Name, Bool}`.
// Port of erts/emulator/beam/erl_hl_timer.c (parse_bif_timer_options), OTP-29.1.1.
fn parse_bif_timer_options(
    list: Term,
    takes_async: bool,
    takes_info: bool,
    takes_abs: bool,
) -> Option<TimerOptions> {
    let mut options = TimerOptions {
        info: true,
        ..TimerOptions::default()
    };
    for option in crate::signals::list(list)? {
        // SAFETY: the option is a live term of the caller's heap (a BIF argument).
        let tuple = unsafe { option.tuple_ref() }?;
        if tuple.len() != 2 {
            return None;
        }
        let value = match tuple.get(1)? {
            value if value == Term::atom(atoms::TRUE) => true,
            value if value == Term::atom(atoms::FALSE) => false,
            _ => return None,
        };
        match tuple.get(0)? {
            name if takes_async && name == Term::atom(atoms::ASYNC) => {
                options.asynchronous = value;
            }
            name if takes_info && name == Term::atom(atoms::INFO) => options.info = value,
            name if takes_abs && name == Term::atom(atoms::ABS) => options.absolute = value,
            _ => return None,
        }
    }
    Some(options)
}

/// `send_after_3,4` / `start_timer_3,4`: the options, `parse_timeout_pos`, then
/// `setup_bif_timer`.
// Port of erts/emulator/beam/erl_hl_timer.c (send_after_3, send_after_4, start_timer_3,
// start_timer_4), OTP-29.1.1.
fn bif_timer(p: &mut crate::CP<'_>, args: &[Term], wrap: bool) -> Term {
    let (time, receiver, message) = (args[0], args[1], args[2]);
    let absolute = match args.get(3) {
        Some(options) => {
            let Some(options) = parse_bif_timer_options(*options, false, false, true) else {
                return badarg_ext(p, Term::atom(atoms::BADOPT));
            };
            options.absolute
        }
        None => false,
    };
    let parsed = crate::erts_proc_sched_data(p, |_, esdp| parse_timeout_pos(esdp, time, absolute))
        .expect("BIF timer runs on a normal scheduler");
    let Some(parsed) = parsed else {
        return badarg_ext(p, Term::atom(atoms::TIME));
    };
    setup_bif_timer(
        p,
        parsed.msec < TIMER_WHEEL_MSEC,
        parsed.timeout_pos,
        parsed.short_time,
        receiver,
        message,
        wrap,
    )
}

/// `access_bif_timer`: the timer on the caller's own scheduler answers at once, as does one
/// aimed at the caller (through its tree); any other is an `ErtsBifTimerRequest` to the
/// owning scheduler, which answers by message: the synchronous form traps to
/// `erts_internal:await_result/1`.
// Port of erts/emulator/beam/erl_hl_timer.c (access_bif_timer), OTP-29.1.1.
fn access_bif_timer(
    p: &mut crate::CP<'_>,
    tref: Term,
    cancel: bool,
    asynchronous: bool,
    info: bool,
) -> Term {
    // `is_not_internal_ref(tref)`: a ref of another node names no timer, whatever its
    // numbers.
    let Some(trefn) = tref.local_ref_numbers() else {
        // `is_not_ref(tref)` is badarg.
        if !matches!(tref.classify(), TermKind::Ref) {
            return erts_bif_prep_error(p, exc::EXC_BADARG);
        }
        return no_timer_result(p, tref, cancel, asynchronous, info);
    };
    let sid = crate::unique::erts_get_ref_numbers_thr_id(trefn);
    let answered = crate::erts_proc_sched_data(p, |p, esdp| {
        if !(1..=esdp.scheduler_count()).contains(&sid) {
            return Some(no_timer_result(p, tref, cancel, asynchronous, info));
        }
        if sid == esdp.no() {
            let pid = p.proc_ptr().pid();
            return Some(access_sched_local_btm(
                esdp,
                Some(p),
                pid,
                Some(tref),
                trefn,
                [0; 3],
                asynchronous,
                cancel,
                info,
            ));
        }
        try_access_sched_remote_btm(esdp, p, sid, tref, trefn, asynchronous, cancel, info)
    })
    .expect("BIF timer runs on a normal scheduler");
    if let Some(result) = answered {
        return result;
    }
    // Schedule the access for execution on the remote scheduler.
    let mut request = BifTimerRequest {
        pid: p.proc_ptr().pid(),
        trefn,
        rrefn: [0; 3],
        flags: (u32::from(asynchronous) * BTM_REQ_FLG_ASYNC)
            | (u32::from(cancel) * BTM_REQ_FLG_CANCEL)
            | (u32::from(info) * BTM_REQ_FLG_INFO),
    };
    let result = if asynchronous {
        Term::atom(atoms::OK)
    } else {
        // Port of erts/emulator/beam/erl_hl_timer.c:2301 (access_bif_timer), OTP-29.1.1.
        let rref = crate::erts_proc_sched_data(p, |p, esdp| {
            crate::natives::erl_bif_unique::erts_sched_make_ref_in_buffer(esdp, p)
        })
        .expect("BIF timer runs on a normal scheduler");
        request.rrefn = rref
            .local_ref_numbers()
            .expect("erts_sched_make_ref_in_buffer returns an ordinary local reference");
        // erts_msgq_set_save_end: no message with `rref` can be in the queue yet.
        p.msgq_set_save_end();
        erts_bif_prep_trap_ret(p, crate::natives::bif::await_result_export(), &[rref])
    };
    crate::misc_aux_work::schedule_owned(sid, move || bif_timer_access_request(request));
    result
}

/// Accesses a timer of this scheduler's `btm_tree` for the process `pid`: `c_p` when it is
/// the caller, else the sender of an `ErtsBifTimerRequest` (without `tref`, answered with
/// `rrefn`).
// Port of erts/emulator/beam/erl_hl_timer.c (access_sched_local_btm), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn access_sched_local_btm(
    esdp: &crate::ErtsSchedulerData,
    c_p: Option<&mut crate::CP<'_>>,
    pid: Pid,
    tref: Option<Term>,
    trefn: [u32; 3],
    rrefn: [u32; 3],
    asynchronous: bool,
    cancel: bool,
    info: bool,
) -> Term {
    debug_assert_eq!(crate::unique::erts_get_ref_numbers_thr_id(trefn), esdp.no());
    let tmr = esdp
        .timer_service()
        .expect("normal scheduler timer service")
        .lookup_bif_timer(trefn);

    if let Some(c_p) = c_p {
        let time_left = access_btm(tmr, esdp.no(), esdp, cancel, None);
        if asynchronous && !info {
            return Term::atom(atoms::OK);
        }
        if asynchronous {
            let tref = tref.expect("the caller passes its reference");
            return send_async_info_self(c_p, tref, cancel, time_left);
        }
        if !info {
            return Term::atom(atoms::OK);
        }
        return return_info(time_left);
    }

    // `proc = erts_proc_lookup(pid)` comes before `access_btm`; the closure keeps the process
    // valid across both, and runs once, with `None` when there is no such process.
    let access = |rp: Option<&crate::RawProc<'_>>| {
        let time_left = access_btm(tmr, esdp.no(), esdp, cancel, None);
        if asynchronous && !info {
            return Term::atom(atoms::OK);
        }
        if let Some(rp) = rp {
            if !asynchronous {
                send_sync_info(esdp, rp.proc_ref(), rrefn, info, time_left);
            } else {
                send_async_info(
                    esdp,
                    rp.proc_ref(),
                    None,
                    REF_THING_SIZE,
                    |hp| Term::local_ref(hp, trefn),
                    cancel,
                    time_left,
                );
            }
        }
        Term::atom(atoms::OK)
    };
    crate::erts_proc_lookup(esdp, pid, |rp| access(Some(rp))).unwrap_or_else(|| access(None))
}

/// The answer for a timer of another scheduler aimed at the caller, found in its own tree;
/// `None` for any other.
// Port of erts/emulator/beam/erl_hl_timer.c (try_access_sched_remote_btm), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn try_access_sched_remote_btm(
    esdp: &crate::ErtsSchedulerData,
    c_p: &mut crate::CP<'_>,
    sid: usize,
    tref: Term,
    trefn: [u32; 3],
    asynchronous: bool,
    cancel: bool,
    info: bool,
) -> Option<Term> {
    // Thread progress keeps the timer readable after releasing BTM.
    let tmr = {
        let mut btm = c_p.process().lock_btm();
        c_p.process().bif_timers(&mut btm).lookup_timer(trefn)
    }?;

    let time_left = access_btm(Some(tmr), sid, esdp, cancel, None);

    Some(if !info {
        Term::atom(atoms::OK)
    } else if !asynchronous {
        return_info(time_left)
    } else {
        send_async_info_self(c_p, tref, cancel, time_left)
    })
}

const BTM_REQ_FLG_ASYNC: u32 = 1 << 0;
const BTM_REQ_FLG_CANCEL: u32 = 1 << 1;
const BTM_REQ_FLG_INFO: u32 = 1 << 2;

/// `ErtsBifTimerRequest`.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsBifTimerRequest), OTP-29.1.1.
#[repr(C)]
struct BifTimerRequest {
    pid: Pid,
    trefn: [u32; 3],
    /// The reference the synchronous caller waits for.
    rrefn: [u32; 3],
    flags: u32,
}

/// `bif_timer_access_request`: the owning scheduler accesses its timer and answers the
/// caller, if it still exists.
// Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_access_request), OTP-29.1.1.
fn bif_timer_access_request(request: BifTimerRequest) {
    crate::erts_get_scheduler_data(|esdp| {
        access_sched_local_btm(
            esdp,
            None,
            request.pid,
            None,
            request.trefn,
            request.rrefn,
            request.flags & BTM_REQ_FLG_ASYNC != 0,
            request.flags & BTM_REQ_FLG_CANCEL != 0,
            request.flags & BTM_REQ_FLG_INFO != 0,
        );
    })
    .expect("a timer access request runs on a scheduler thread");
}

/// `ERTS_REF_THING_SIZE`.
const REF_THING_SIZE: usize = 3;

/// `send_sync_info`: `{Rref, Result}` from `am_clock_service`, built for the receiver.
// Port of erts/emulator/beam/erl_hl_timer.c (send_sync_info), OTP-29.1.1.
fn send_sync_info(
    esdp: &crate::ErtsSchedulerData,
    proc: &crate::ProcRef,
    refn: [u32; 3],
    info: bool,
    time_left: Option<u64>,
) {
    let result = if info {
        return_info(time_left)
    } else {
        Term::atom(atoms::OK)
    };
    Message::alloc_message_heap(
        proc,
        None,
        Term::atom(atoms::CLOCK_SERVICE),
        3 + REF_THING_SIZE,
        |hp| {
            let reference = Term::local_ref(hp, refn);
            arinsal_term::TermBuilder::new(hp).tuple2(reference, result)
        },
        |mp, locks| {
            crate::erts_queue_message(esdp, proc, locks, mp);
        },
    );
}

/// `send_async_info`: `{cancel_timer | read_timer, Ref, Result}` from `am_clock_service`,
/// built for the receiver; `current` is `c_p` when it is the receiver. `store_ref` is
/// `STORE_NC` of a reference of `ref_words` words.
// Port of erts/emulator/beam/erl_hl_timer.c (send_async_info), OTP-29.1.1.
fn send_async_info(
    esdp: &crate::ErtsSchedulerData,
    proc: &crate::ProcRef,
    current: Option<*mut crate::Process>,
    ref_words: usize,
    store_ref: impl FnOnce(&mut MessageHeapBuilder<'_>) -> Term,
    cancel: bool,
    time_left: Option<u64>,
) {
    let tag = Term::atom(if cancel {
        atoms::CANCEL_TIMER
    } else {
        atoms::READ_TIMER
    });
    let result = return_info(time_left);
    Message::alloc_message_heap(
        proc,
        current,
        Term::atom(atoms::CLOCK_SERVICE),
        4 + ref_words,
        |hp| {
            let reference = store_ref(hp);
            arinsal_term::TermBuilder::new(hp).tuple3(tag, reference, result)
        },
        |mp, locks| {
            crate::erts_queue_message(esdp, proc, locks, mp);
        },
    );
}

/// `send_async_info(c_p, ERTS_PROC_LOCK_MAIN, tref, ..)`.
// Port of erts/emulator/beam/erl_hl_timer.c (access_sched_local_btm,
// try_access_sched_remote_btm, no_timer_result),
// OTP-29.1.1.
fn send_async_info_self(
    p: &mut crate::CP<'_>,
    tref: Term,
    cancel: bool,
    time_left: Option<u64>,
) -> Term {
    crate::erts_proc_sched_data(p, |p, esdp| {
        let c_p = p.proc_ptr();
        send_async_info(
            esdp,
            &c_p,
            Some(c_p.ptr().as_non_null().as_ptr()),
            arinsal_term::size_object(tref),
            |hp| arinsal_term::copy_term(tref, hp),
            cancel,
            time_left,
        );
    })
    .expect("BIF timer runs on a normal scheduler");
    Term::atom(atoms::OK)
}

/// `no_timer_result`: `false`; the asynchronous form queues
/// `{cancel_timer | read_timer, Ref, false}` to the caller.
// Port of erts/emulator/beam/erl_hl_timer.c (no_timer_result), OTP-29.1.1.
fn no_timer_result(
    p: &mut crate::CP<'_>,
    tref: Term,
    cancel: bool,
    asynchronous: bool,
    info: bool,
) -> Term {
    if !asynchronous {
        return Term::atom(atoms::FALSE);
    }
    if !info {
        return Term::atom(atoms::OK);
    }
    send_async_info_self(p, tref, cancel, None)
}

/// `return_info`: `false` for no timer, else the milliseconds left.
// Port of erts/emulator/beam/erl_hl_timer.c (return_info), OTP-29.1.1.
fn return_info(time_left: Option<u64>) -> Term {
    time_left
        .and_then(|ms| Term::small(ms as i64))
        .unwrap_or_else(|| Term::atom(atoms::FALSE))
}
