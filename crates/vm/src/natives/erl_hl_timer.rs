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

use crate::natives::bif::{badarg, badarg_ext};
use crate::process::Message;
use crate::{Process, VmError};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::OwnedTerm;
use arinsal_sched::Pid;
use arinsal_term::{Term, atoms, exc, to_owned};

macro_rules! timer_bif {
    ($name:ident, $arity:literal, $body:expr) => {
        #[doc = concat!("`", stringify!($name), "`.")]
        pub(crate) extern "C" fn $name(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
            let Some(process) = crate::native_hooks::process_from_header(c_p) else {
                return 0;
            };
            let args = crate::bif_table::bif_args::<$arity>(reg);
            let body: fn(&mut Process, &[Term]) -> Result<Term, VmError> = $body;
            let result = body(process, &args);
            crate::natives::bif::bif_ret(c_p, i, result)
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
        p.heap.abi.exc.freason = exc::EXC_BADARG;
        return Ok(Term::NON_VALUE);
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
        p.heap.abi.exc.freason = exc::EXC_BADARG;
        return Ok(Term::NON_VALUE);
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
// Port of erts/emulator/beam/erl_hl_timer.c (send_after_4, start_timer_4, parse_timeout_pos,
// setup_bif_timer), OTP-29.1.1.
fn bif_timer(process: &mut Process, args: &[Term], wrap: bool) -> Result<Term, VmError> {
    let (time, receiver, message) = (args[0], args[1], args[2]);
    let absolute = match args.get(3) {
        Some(options) => {
            let Some(options) = parse_bif_timer_options(*options, false, false, true) else {
                return Ok(badarg_ext(process, Term::atom(atoms::BADOPT)));
            };
            options.absolute
        }
        None => false,
    };
    let Some(time) = time
        .as_small()
        .or_else(|| crate::natives::raw::integer(time)?.to_i64())
    else {
        return Ok(badarg_ext(process, crate::atom_cache::put("time")));
    };
    arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        let c_p = process.signal_probe().copied().ok_or_else(no_scheduler)?;
        let Some(deadline) = arinsal_sched::erts_parse_bif_timer_timeout(esdp, time, absolute)
        else {
            return Ok(badarg_ext(process, crate::atom_cache::put("time")));
        };
        // setup_bif_timer: `is_not_internal_pid(rcvr) && is_not_atom(rcvr)`.
        if Pid::from_term(receiver).is_none() && receiver.as_atom().is_none() {
            process.heap.abi.exc.freason = exc::EXC_BADARG;
            return Ok(Term::NON_VALUE);
        }
        // erts_sched_make_ref_in_buffer(esdp, hp): allocate, then advance esdp->ref.
        let mut ref_words = [0; 3];
        let reference = Term::local_ref_with_process_heap(&mut process.heap, || {
            ref_words = esdp.erts_sched_make_ref_in_array();
            ref_words
        });
        let setup = |message| {
            arinsal_sched::erts_setup_bif_timer(&c_p, esdp, receiver, deadline, message, ref_words);
        };
        if wrap {
            raw::with_timeout_tuple(reference, message, setup);
        } else {
            setup(message);
        }
        Ok(reference)
    })
    .ok_or_else(no_scheduler)?
}

/// A process runs on a normal scheduler, whose data it reaches; any other thread has none.
fn no_scheduler() -> VmError {
    VmError::Unsupported("BIF timer outside a normal scheduler".into())
}

/// `access_bif_timer`: the timer on the caller's own wheel answers at once, as does one
/// aimed at the caller (through its tree); any other is an `ErtsBifTimerRequest` to the
/// owning scheduler, which answers by message: the synchronous form traps to
/// `erts_internal:await_result/1`.
// Port of erts/emulator/beam/erl_hl_timer.c (access_bif_timer, access_sched_local_btm),
// OTP-29.1.1.
fn access_bif_timer(
    process: &mut Process,
    tref: Term,
    cancel: bool,
    asynchronous: bool,
    info: bool,
) -> Result<Term, VmError> {
    // `is_not_internal_ref(tref)`: a ref of another node names no timer, whatever its
    // numbers.
    let Some(refn) = tref.local_ref_numbers() else {
        // `is_not_ref(tref)` is badarg.
        if !matches!(to_owned(tref), Ok(OwnedTerm::Ref { .. })) {
            process.heap.abi.exc.freason = exc::EXC_BADARG;
            return Ok(Term::NON_VALUE);
        }
        return no_timer_result(process, tref, cancel, asynchronous, info);
    };
    // The sid and what this scheduler can answer at once: its own wheel, or a timer aimed
    // at the caller.
    let found = arinsal_sched::erts_proc_sched_data_ref(process, |esdp| {
        let sid = arinsal_sched::unique::erts_get_ref_numbers_thr_id(refn);
        if !(1..=esdp.scheduler_count()).contains(&sid) {
            return None;
        }
        let time_left = if sid == esdp.no() {
            Some(arinsal_sched::erts_access_sched_local_btm(
                esdp, refn, cancel,
            ))
        } else {
            let c_p = process.signal_probe()?;
            arinsal_sched::erts_try_access_sched_remote_btm(esdp, c_p, refn, cancel)
        };
        Some((sid, time_left))
    })
    .ok_or_else(no_scheduler)?;
    let Some((sid, time_left)) = found else {
        return no_timer_result(process, tref, cancel, asynchronous, info);
    };
    if let Some(time_left) = time_left {
        if !info {
            return Ok(Term::atom(atoms::OK));
        }
        if asynchronous {
            return send_async_info(process, tref, cancel, time_left);
        }
        return Ok(return_info(time_left));
    }
    let mut request = Box::new(BifTimerRequest {
        pid: process.self_pid().ok_or_else(badarg)?,
        trefn: refn,
        rrefn: [0; 3],
        flags: (u32::from(asynchronous) * BTM_REQ_FLG_ASYNC)
            | (u32::from(cancel) * BTM_REQ_FLG_CANCEL)
            | (u32::from(info) * BTM_REQ_FLG_INFO),
    });
    let result = if asynchronous {
        Ok(Term::atom(atoms::OK))
    } else {
        request.rrefn = arinsal_sched::erts_proc_sched_data_ref(process, |esdp| {
            esdp.erts_sched_make_ref_in_array()
        })
        .ok_or_else(no_scheduler)?;
        let rref = Term::local_ref(
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
            request.rrefn,
        );
        // erts_msgq_set_save_end: no message with `rref` can be in the queue yet.
        process.msgq_set_save_end();
        Err(VmError::TrapExport(crate::ExportTrap::new(
            crate::natives::sys::await_result_export(),
            vec![rref],
        )))
    };
    arinsal_sched::erts_schedule_misc_aux_work(sid, bif_timer_access_request, request);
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
/// (`access_sched_local_btm` without `c_p`) and queues the answer to the caller from
/// `am_clock_service`: `{Rref, Result}` (`send_sync_info`) or
/// `{cancel_timer | read_timer, Tref, Result}` (`send_async_info`).
// Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_access_request,
// access_sched_local_btm, send_sync_info, send_async_info), OTP-29.1.1.
fn bif_timer_access_request(arg: arinsal_sched::ErtsMiscAuxWorkArgument) {
    let Ok(request) = arg.downcast::<BifTimerRequest>() else {
        unreachable!("bif_timer_access_request takes an ErtsBifTimerRequest");
    };
    arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
        let asynchronous = request.flags & BTM_REQ_FLG_ASYNC != 0;
        let cancel = request.flags & BTM_REQ_FLG_CANCEL != 0;
        let info = request.flags & BTM_REQ_FLG_INFO != 0;
        let time_left = arinsal_sched::erts_access_sched_local_btm(esdp, request.trefn, cancel);
        let message = if asynchronous {
            if !info {
                return;
            }
            let tag = crate::atom_cache::put(if cancel { "cancel_timer" } else { "read_timer" });
            raw::ref_tuple_message(Some(tag), request.trefn, return_info(time_left))
        } else {
            let result = if info {
                return_info(time_left)
            } else {
                Term::atom(atoms::OK)
            };
            raw::ref_tuple_message(None, request.rrefn, result)
        };
        // `if (proc)`: a caller that exited gets no answer.
        let _ = arinsal_sched::erts_send_message(
            esdp,
            Term::atom(atoms::CLOCK_SERVICE),
            request.pid,
            message,
        );
    })
    .expect("a timer access request runs on a scheduler thread");
}

/// `no_timer_result`: `false`; the asynchronous form queues
/// `{cancel_timer | read_timer, Ref, false}` to the caller.
// Port of erts/emulator/beam/erl_hl_timer.c (no_timer_result), OTP-29.1.1.
fn no_timer_result(
    process: &mut Process,
    tref: Term,
    cancel: bool,
    asynchronous: bool,
    info: bool,
) -> Result<Term, VmError> {
    if !asynchronous {
        return Ok(Term::atom(atoms::FALSE));
    }
    if !info {
        return Ok(Term::atom(atoms::OK));
    }
    send_async_info(process, tref, cancel, None)
}

/// `send_async_info(c_p, ..)`: `{cancel_timer | read_timer, Ref, Result}` to the caller.
// Port of erts/emulator/beam/erl_hl_timer.c (send_async_info), OTP-29.1.1.
fn send_async_info(
    process: &mut Process,
    tref: Term,
    cancel: bool,
    time_left: Option<u64>,
) -> Result<Term, VmError> {
    let tag = crate::atom_cache::put(if cancel { "cancel_timer" } else { "read_timer" });
    let message = process.tuple(&[tag, tref, return_info(time_left)])?;
    // `erts_queue_message(c_p, .., am_clock_service)`: through the caller's own signal
    // in-queue, so the answer lands behind a receive marker reserved before the call.
    let me = process.self_pid().ok_or_else(badarg)?;
    process
        .runtime
        .scheduler()?
        .send(me, me, Message::copy_from(message)?)
        .map_err(|error| VmError::Unsupported(format!("timer answer: {error}")))?;
    Ok(Term::atom(atoms::OK))
}

/// `return_info`: `false` for no timer, else the milliseconds left.
// Port of erts/emulator/beam/erl_hl_timer.c (return_info), OTP-29.1.1.
fn return_info(time_left: Option<u64>) -> Term {
    time_left
        .and_then(|ms| Term::small(ms as i64))
        .unwrap_or_else(|| Term::atom(atoms::FALSE))
}
