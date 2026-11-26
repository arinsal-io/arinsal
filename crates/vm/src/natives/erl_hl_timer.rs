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

use crate::process::Message;
use crate::signals::reference;
use crate::{Process, VmError};
use arinsal_beamasm::ProcessHeader;
use arinsal_etf::OwnedTerm;
use arinsal_sched::Pid;
use arinsal_term::{Term, atoms, to_owned};

fn badarg() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(atoms::BADARG)))
}

/// `BIF_ERROR(BIF_P, BADARG | EXF_HAS_EXT_INFO)` with `BIF_P->fvalue = cause`.
fn badarg_cause(function: &str, arity: usize, cause: &str) -> VmError {
    crate::natives::bif::badarg_ext(
        atoms::ERLANG,
        function,
        arity,
        crate::atom_cache::put(cause),
    )
}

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
timer_bif!(send_after_3, 3, |p, a| bif_timer(p, a, false, "send_after"));
// Port of erts/emulator/beam/erl_hl_timer.c (send_after_4), OTP-29.1.1.
timer_bif!(send_after_4, 4, |p, a| bif_timer(p, a, false, "send_after"));
// Port of erts/emulator/beam/erl_hl_timer.c (start_timer_3), OTP-29.1.1.
timer_bif!(start_timer_3, 3, |p, a| bif_timer(
    p,
    a,
    true,
    "start_timer"
));
// Port of erts/emulator/beam/erl_hl_timer.c (start_timer_4), OTP-29.1.1.
timer_bif!(start_timer_4, 4, |p, a| bif_timer(
    p,
    a,
    true,
    "start_timer"
));
// Port of erts/emulator/beam/erl_hl_timer.c (cancel_timer_1), OTP-29.1.1.
timer_bif!(cancel_timer_1, 1, |p, a| access_bif_timer(
    p, a[0], true, false, true
));
// Port of erts/emulator/beam/erl_hl_timer.c (cancel_timer_2), OTP-29.1.1.
timer_bif!(cancel_timer_2, 2, |p, a| {
    let options = parse_bif_timer_options(a[1], true, true, false).ok_or_else(badarg)?;
    access_bif_timer(p, a[0], true, options.asynchronous, options.info)
});
// Port of erts/emulator/beam/erl_hl_timer.c (read_timer_1), OTP-29.1.1.
timer_bif!(read_timer_1, 1, |p, a| access_bif_timer(
    p, a[0], false, false, true
));
// Port of erts/emulator/beam/erl_hl_timer.c (read_timer_2), OTP-29.1.1.
timer_bif!(read_timer_2, 2, |p, a| {
    let options = parse_bif_timer_options(a[1], true, false, false).ok_or_else(badarg)?;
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
fn bif_timer(
    process: &mut Process,
    args: &[Term],
    wrap: bool,
    function: &str,
) -> Result<Term, VmError> {
    let arity = args.len();
    let (time, receiver, message) = (args[0], args[1], args[2]);
    let absolute = match args.get(3) {
        Some(options) => {
            parse_bif_timer_options(*options, false, false, true)
                .ok_or_else(|| badarg_cause(function, arity, "badopt"))?
                .absolute
        }
        None => false,
    };
    let time = time
        .as_small()
        .or_else(|| crate::natives::raw::integer(time)?.to_i64())
        .ok_or_else(|| badarg_cause(function, arity, "time"))?;
    arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        let probe = process.signal_probe().copied().ok_or_else(no_scheduler)?;
        esdp.with_c_p(&probe, process, |process, ctx| {
            let deadline = ctx
                .parse_bif_timer_timeout(time, absolute)
                .ok_or_else(|| badarg_cause(function, arity, "time"))?;
            // setup_bif_timer: `is_not_internal_pid(rcvr) && is_not_atom(rcvr)`.
            if Pid::from_term(receiver).is_none() && receiver.as_atom().is_none() {
                return Err(badarg());
            }
            // erts_sched_make_ref_in_buffer(esdp, hp): the reference names the caller's scheduler.
            let ref_words = esdp.erts_sched_make_ref_in_array();
            let reference = Term::local_ref(
                &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
                ref_words,
            );
            let refn = arinsal_sched::unique::ordinary_ref_key(ref_words);
            // The timeout tuple is the timer's queued message, so expiry enqueues it as it is.
            let message = if wrap {
                raw::copy_timeout_tuple(reference, message)?
            } else {
                Message::copy_from_timer(message)?
            };
            ctx.setup_bif_timer(receiver, deadline, message, refn);
            Ok(reference)
        })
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
    let Some(refn) = tref
        .local_ref_numbers()
        .map(arinsal_sched::unique::ordinary_ref_key)
    else {
        // `is_not_ref(tref)` is badarg.
        if !matches!(to_owned(tref), Ok(OwnedTerm::Ref { .. })) {
            return Err(badarg());
        }
        return no_timer_result(process, tref, cancel, asynchronous, info);
    };
    let me = process.self_pid().ok_or_else(badarg)?;
    // The sid and what this scheduler can answer at once: its own wheel, or a timer aimed
    // at the caller.
    let found = arinsal_sched::erts_proc_sched_data(process, |process, esdp| {
        let probe = process.signal_probe().copied()?;
        esdp.with_c_p(&probe, process, |_, ctx| {
            let (sid, own) = ctx.bif_timer_sid(refn)?;
            let time_left = if own {
                Some(ctx.access_sched_local_btm(refn, cancel))
            } else {
                ctx.try_access_sched_remote_btm(refn, cancel)
            };
            Some((sid, time_left))
        })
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
        pid: me,
        trefn: refn,
        rrefn: None,
        cancel,
        asynchronous,
        info,
    });
    let result = if asynchronous {
        Ok(Term::atom(atoms::OK))
    } else {
        let id = process.next_ref();
        request.rrefn = Some(id);
        let rref = reference(process, id);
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

/// `ErtsBifTimerRequest`.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsBifTimerRequest), OTP-29.1.1.
struct BifTimerRequest {
    pid: Pid,
    trefn: u64,
    /// The reference the synchronous caller waits for.
    rrefn: Option<u64>,
    cancel: bool,
    asynchronous: bool,
    info: bool,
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
        let time_left =
            arinsal_sched::erts_access_sched_local_btm(esdp, request.trefn, request.cancel);
        if request.asynchronous && !request.info {
            return;
        }
        let message = match request.rrefn {
            Some(rrefn) => {
                let result = if request.info {
                    return_info(time_left)
                } else {
                    Term::atom(atoms::OK)
                };
                raw::ref_tuple_message(None, rrefn, result)
            }
            None => {
                let tag = crate::atom_cache::put(if request.cancel {
                    "cancel_timer"
                } else {
                    "read_timer"
                });
                raw::ref_tuple_message(Some(tag), request.trefn, return_info(time_left))
            }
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
        .ok_or_else(badarg)?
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
