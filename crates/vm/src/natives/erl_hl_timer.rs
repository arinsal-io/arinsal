//! The BIF timer BIFs of erl_hl_timer.c.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (send_after_3, send_after_4, start_timer_3,
//! start_timer_4, cancel_timer_1, cancel_timer_2, read_timer_1, read_timer_2,
//! setup_bif_timer, access_bif_timer, no_timer_result, parse_bif_timer_options), OTP-29.1.1.
//! Each BIF is `bif_table[].f`, called with `(c_p, reg, I)`. A timer is created on the wheel of
//! the scheduler the caller runs on, reached through the process (`erts_proc_sched_data(c_p)`);
//! a timer on another scheduler's wheel is accessed by a request to that scheduler, the
//! synchronous form then traps to `erts_internal:await_result/1` and the asynchronous form
//! gets its answer as a message.

pub(crate) mod raw;

use crate::Pid;
use crate::erl_process::timer::parse_timeout_pos;
use crate::natives::bif::{badarg_ext, erts_bif_prep_error, erts_bif_prep_trap_ret};
use crate::process::Message;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::message::MessageHeapBuilder;
use arinsal_term::{Term, TermKind, atoms, exc};

macro_rules! timer_bif {
    ($name:ident, $arity:literal, $body:expr) => {
        #[doc = concat!("`", stringify!($name), "`.")]
        pub(crate) extern "C" fn $name(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
            let p = &mut crate::CP::bif_p(c_p);
            let args = crate::bif_table::bif_args::<$arity>(reg);
            let body: fn(&mut crate::CP<'_>, &[Term]) -> Term = $body;
            body(p, &args).word()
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
/// `setup_bif_timer` on the calling scheduler's wheel.
// Port of erts/emulator/beam/erl_hl_timer.c (send_after_4, start_timer_4,
// setup_bif_timer), OTP-29.1.1.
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
    crate::erts_proc_sched_data(p, |p, esdp| {
        let c_p = p.proc_ptr();
        let Some((deadline, _)) = parse_timeout_pos(esdp, time, absolute) else {
            return badarg_ext(p, Term::atom(atoms::TIME));
        };
        // setup_bif_timer: `is_not_internal_pid(rcvr) && is_not_atom(rcvr)`.
        if Pid::from_term(receiver).is_none() && receiver.as_atom().is_none() {
            return erts_bif_prep_error(p, exc::EXC_BADARG);
        }
        // Port of erts/emulator/beam/erl_hl_timer.c:1820 (setup_bif_timer), OTP-29.1.1.
        let reference = crate::natives::erl_bif_unique::erts_sched_make_ref_in_buffer(esdp, p);
        let ref_words = reference
            .local_ref_numbers()
            .expect("erts_sched_make_ref_in_buffer returns an ordinary local reference");
        let setup = |message| {
            crate::erts_setup_bif_timer(c_p, esdp, receiver, deadline, message, ref_words);
        };
        if wrap {
            raw::with_timeout_tuple(reference, message, setup);
        } else {
            setup(message);
        }
        reference
    })
    .expect("BIF timer runs on a normal scheduler")
}

/// `access_bif_timer`: the timer on the caller's own wheel answers at once, as does one
/// aimed at the caller (through its tree); any other is an `ErtsBifTimerRequest` to the
/// owning scheduler, which answers by message: the synchronous form traps to
/// `erts_internal:await_result/1`.
// Port of erts/emulator/beam/erl_hl_timer.c (access_bif_timer, access_sched_local_btm),
// OTP-29.1.1.
fn access_bif_timer(
    p: &mut crate::CP<'_>,
    tref: Term,
    cancel: bool,
    asynchronous: bool,
    info: bool,
) -> Term {
    // `is_not_internal_ref(tref)`: a ref of another node names no timer, whatever its
    // numbers.
    let Some(refn) = tref.local_ref_numbers() else {
        // `is_not_ref(tref)` is badarg.
        if !matches!(tref.classify(), TermKind::Ref) {
            return erts_bif_prep_error(p, exc::EXC_BADARG);
        }
        return no_timer_result(p, tref, cancel, asynchronous, info);
    };
    // The sid and what this scheduler can answer at once: its own wheel, or a timer aimed
    // at the caller.
    let found = crate::erts_proc_sched_data_ref(p.process(), |esdp| {
        let sid = crate::unique::erts_get_ref_numbers_thr_id(refn);
        if !(1..=esdp.scheduler_count()).contains(&sid) {
            return None;
        }
        let time_left = if sid == esdp.no() {
            Some(crate::erts_access_sched_local_btm(esdp, refn, cancel))
        } else {
            crate::erts_try_access_sched_remote_btm(esdp, p.process(), refn, cancel)
        };
        Some((sid, time_left))
    })
    .expect("BIF timer runs on a normal scheduler");
    let Some((sid, time_left)) = found else {
        return no_timer_result(p, tref, cancel, asynchronous, info);
    };
    if let Some(time_left) = time_left {
        if !info {
            return Term::atom(atoms::OK);
        }
        if asynchronous {
            return send_async_info_self(p, tref, cancel, time_left);
        }
        return return_info(time_left);
    }
    let Some(pid) = p.process().self_pid() else {
        return erts_bif_prep_error(p, exc::EXC_BADARG);
    };
    let mut request = BifTimerRequest {
        pid,
        trefn: refn,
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
        erts_bif_prep_trap_ret(p, crate::natives::sys::await_result_export(), &[rref])
    };
    crate::misc_aux_work::schedule_owned(sid, move || bif_timer_access_request(request));
    result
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

/// `bif_timer_access_request`: the owning scheduler accesses its timer
/// (`access_sched_local_btm` without `c_p`) and answers the caller, if it still exists, with
/// `send_sync_info` or `send_async_info`.
// Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_access_request,
// access_sched_local_btm), OTP-29.1.1.
fn bif_timer_access_request(request: BifTimerRequest) {
    crate::erts_get_scheduler_data(|esdp| {
        let asynchronous = request.flags & BTM_REQ_FLG_ASYNC != 0;
        let cancel = request.flags & BTM_REQ_FLG_CANCEL != 0;
        let info = request.flags & BTM_REQ_FLG_INFO != 0;
        let time_left = crate::erts_access_sched_local_btm(esdp, request.trefn, cancel);
        if asynchronous && !info {
            return;
        }
        let _ = crate::erts_proc_lookup(esdp, request.pid, |rp| {
            if asynchronous {
                send_async_info(
                    esdp,
                    rp.proc_ref(),
                    None,
                    REF_THING_SIZE,
                    |hp| Term::local_ref(hp, request.trefn),
                    cancel,
                    time_left,
                );
            } else {
                send_sync_info(esdp, rp.proc_ref(), request.rrefn, info, time_left);
            }
        });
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
            let _ = crate::erts_queue_message(esdp, proc, locks, mp);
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
            let _ = crate::erts_queue_message(esdp, proc, locks, mp);
        },
    );
}

/// `send_async_info(c_p, ERTS_PROC_LOCK_MAIN, tref, ..)`.
// Port of erts/emulator/beam/erl_hl_timer.c (access_sched_local_btm, no_timer_result),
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
