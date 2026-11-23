//! Port of erts/emulator/beam/erl_bif_trace.c and erl_trace.c profile helpers.
//!
//! Miscellaneous OTP 29.1.1 BIFs whose state belongs to the VM process layer.

use crate::process::Message;
use crate::{Process, VmError};
use arinsal_etf::OwnedTerm as O;
use arinsal_sched::RunCtx;
use arinsal_term::{Term, TermBuilder, from_owned, to_owned};
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Default)]
enum Timestamp {
    #[default]
    Now,
    Monotonic,
    StrictMonotonic,
}

const PROFILE_RUNNABLE_PROCS: u8 = 1;
const PROFILE_SCHEDULER: u8 = 1 << 1;
const PROFILE_RUNNABLE_PORTS: u8 = 1 << 2;
const PROFILE_EXCLUSIVE: u8 = 1 << 3;
// Port of erts/emulator/beam/erl_process.c (`erts_system_profile_flags`), OTP-29.1.1.
static PROFILE_FLAGS: AtomicU8 = AtomicU8::new(0);
// Port of erl_trace.h (`ERTS_TRACE_FLG_*_TIMESTAMP`) and erl_process.c
// (`erts_system_profile_ts_type`), OTP-29.1.1.
const PROFILE_TIMESTAMP_NOW: u8 = 1 << 0;
const PROFILE_TIMESTAMP_STRICT_MONOTONIC: u8 = 1 << 1;
const PROFILE_TIMESTAMP_MONOTONIC: u8 = 1 << 2;
static PROFILE_TIMESTAMP: AtomicU8 = AtomicU8::new(PROFILE_TIMESTAMP_NOW);

/// `erts_system_profile_clear`.
// Port of erts/emulator/beam/erl_trace.c (erts_system_profile_clear), OTP-29.1.1.
pub(crate) fn system_profile_clear() {
    crate::erl_trace::set_system_profile(None);
    PROFILE_FLAGS.store(0, Ordering::Relaxed);
}

/// `system_profile_get`.
// Port of erts/emulator/beam/erl_bif_trace.c:3725 (system_profile_get), OTP-29.1.1.
pub(crate) fn profile_get(process: &mut Process) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/erl_bif_trace.c:3725 (system_profile_get), OTP-29.1.1.
    let Some(target) = crate::erl_trace::get_system_profile() else {
        return Ok(Term::atom(arinsal_term::atoms::UNDEFINED));
    };
    let enabled = PROFILE_FLAGS.load(Ordering::Relaxed);
    let flags = ["exclusive", "scheduler", "runnable_procs", "runnable_ports"]
        .into_iter()
        .filter(|name| match *name {
            "exclusive" => enabled & PROFILE_EXCLUSIVE != 0,
            "scheduler" => enabled & PROFILE_SCHEDULER != 0,
            "runnable_procs" => enabled & PROFILE_RUNNABLE_PROCS != 0,
            "runnable_ports" => enabled & PROFILE_RUNNABLE_PORTS != 0,
            _ => false,
        })
        .map(|name| O::Atom(name.to_owned()))
        .collect();
    let result = O::Tuple(vec![
        target,
        O::List {
            elems: flags,
            tail: Box::new(O::Nil),
        },
    ]);
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    from_owned(&result, &mut heap).map_err(|_| badarg())
}

/// `system_profile_2` body: store the profiler and flags, return the previous setting.
// Port of erts/emulator/beam/erl_bif_trace.c:3762 (system_profile_2), OTP-29.1.1.
pub(crate) fn profile_set(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/erl_bif_trace.c:3762 (system_profile_2), OTP-29.1.1.
    let target = to_owned(args[0]).map_err(|_| badarg())?;
    let options = to_owned(args[1]).map_err(|_| badarg())?;
    if target == O::Atom("undefined".into()) || options == O::Nil {
        let previous = profile_get(process)?;
        system_profile_clear();
        return Ok(previous);
    }
    let O::List { elems, tail } = &options else {
        return Err(badarg());
    };
    if **tail != O::Nil || !matches!(target, O::Pid { .. } | O::Port { .. }) {
        return Err(badarg());
    }
    let allowed = [
        "scheduler",
        "runnable_procs",
        "runnable_ports",
        "exclusive",
        "timestamp",
        "strict_monotonic_timestamp",
        "monotonic_timestamp",
    ];
    let mut enabled = 0;
    let mut timestamp = Timestamp::Now;
    for option in elems {
        let O::Atom(name) = option else {
            return Err(badarg());
        };
        if !allowed.contains(&name.as_str()) {
            return Err(badarg());
        }
        match name.as_str() {
            "scheduler" => enabled |= PROFILE_SCHEDULER,
            "runnable_procs" => enabled |= PROFILE_RUNNABLE_PROCS,
            "runnable_ports" => enabled |= PROFILE_RUNNABLE_PORTS,
            "exclusive" => enabled |= PROFILE_EXCLUSIVE,
            "timestamp" => timestamp = Timestamp::Now,
            "monotonic_timestamp" => timestamp = Timestamp::Monotonic,
            "strict_monotonic_timestamp" => timestamp = Timestamp::StrictMonotonic,
            _ => {}
        }
    }
    let previous = profile_get(process)?;
    crate::erl_trace::set_system_profile(Some(target));
    PROFILE_FLAGS.store(enabled, Ordering::Relaxed);
    PROFILE_TIMESTAMP.store(timestamp_flag(timestamp), Ordering::Relaxed);
    Ok(previous)
}

/// Build and queue a scheduler transition message without a process lock.
// Port of erts/emulator/beam/erl_trace.c:1957 (profile_scheduler), OTP-29.1.1.
pub(crate) fn profile_scheduler_event(scheduler_id: u32, active: bool, active_schedulers: u32) {
    // erts reads the global flag and builds the message in a temporary message: no process, no
    // process lock.
    let flags = PROFILE_FLAGS.load(Ordering::Relaxed);
    if flags & PROFILE_SCHEDULER == 0 {
        return;
    }
    let Some(profile) = crate::erl_trace::get_system_profile() else {
        return;
    };
    let Some(target) = profile_target(&profile).and_then(arinsal_sched::Pid::to_term) else {
        return;
    };
    let Some(timestamp) = profile_timestamp(profile_timestamp_mode()) else {
        return;
    };
    let Ok(message) = Message::from_owned(&O::Tuple(vec![
        O::Atom("profile".into()),
        O::Atom("scheduler".into()),
        O::Int(scheduler_id as i64),
        O::Atom(if active { "active" } else { "inactive" }.into()),
        O::Int(active_schedulers as i64),
        timestamp,
    ])) else {
        return;
    };
    crate::erl_trace::enqueue_sys_msg(crate::erl_trace::SysMsgType::Sysprof, None, target, message);
}

/// Emit a port queue transition from the port task's runnable boundary.
// Port of erts/emulator/beam/erl_trace.c:2330 (profile_runnable_port), OTP-29.1.1.
/// Whether `profile(runnable_ports)` is on (hot paths test it before building an event).
pub(crate) fn profile_ports_enabled() -> bool {
    PROFILE_FLAGS.load(Ordering::Relaxed) & PROFILE_RUNNABLE_PORTS != 0
}

pub(crate) fn profile_port_event(port_id: u64, active: bool) {
    if PROFILE_FLAGS.load(Ordering::Relaxed) & PROFILE_RUNNABLE_PORTS == 0 {
        return;
    }
    let Some(profile) = crate::erl_trace::get_system_profile() else {
        return;
    };
    let Some(target) = profile_target(&profile) else {
        return;
    };
    let Some(timestamp) = profile_timestamp(profile_timestamp_mode()) else {
        return;
    };
    let message = O::Tuple(vec![
        O::Atom("profile".into()),
        O::Port {
            node: "nonode@nohost".into(),
            id: port_id,
            creation: 0,
        },
        O::Atom(if active { "active" } else { "inactive" }.into()),
        O::Int(0),
        timestamp,
    ]);
    let mut heap = arinsal_term::ProcessHeap::new();
    let Ok(message) = from_owned(&message, &mut arinsal_term::ProcessHeapHandle(&mut heap)) else {
        return;
    };
    if let Ok(message) = Message::copy_from(message)
        && let Some(to) = target.to_term()
    {
        crate::erl_trace::enqueue_sys_msg(
            crate::erl_trace::SysMsgType::Sysprof,
            // erts passes the port identifier as `from`; never the profiler process.
            None,
            to,
            message,
        );
    }
}

fn profile_target(profile: &O) -> Option<arinsal_sched::Pid> {
    let O::Pid {
        node,
        id,
        serial,
        creation,
    } = profile
    else {
        return None;
    };
    let local_name = crate::node_tables::this_node().0.to_owned();
    if *creation != 0 || (node != "nonode@nohost" && node != &local_name) {
        return None;
    }
    Term::pid(*id, *serial).and_then(arinsal_sched::Pid::from_term)
}

/// Whether runnable-process profiling is enabled (`erlang:system_profile/2`).
pub(crate) fn profile_runnable_procs() -> bool {
    PROFILE_FLAGS.load(Ordering::Relaxed) & PROFILE_RUNNABLE_PROCS != 0
}

/// Emit the current process's runnable transition to a local profiler process.
// Port of erts/emulator/beam/erl_trace.c:2357 (profile_runnable_proc), OTP-29.1.1.
pub(crate) fn profile_process_event(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    active: bool,
) {
    let flags = PROFILE_FLAGS.load(Ordering::Relaxed);
    if flags & PROFILE_RUNNABLE_PROCS == 0 {
        return;
    }
    let Some(profile) = crate::erl_trace::get_system_profile() else {
        return;
    };
    let O::Pid {
        node,
        id,
        serial,
        creation,
    } = &profile
    else {
        return;
    };
    let local_name = crate::node_tables::this_node().0.to_owned();
    if *creation != 0 || (node != "nonode@nohost" && node != &local_name) {
        return;
    }
    let Some(target) = Term::pid(*id, *serial).and_then(arinsal_sched::Pid::from_term) else {
        return;
    };
    if ctx.pid() == target {
        return;
    }
    let Some(pid) = ctx.pid().to_term().and_then(|pid| to_owned(pid).ok()) else {
        return;
    };
    // Port of erts/emulator/beam/erl_trace.c (profile_runnable_proc: `p->current`, else the
    // function of `p->i`), OTP-29.1.1.
    let where_mfa = process
        .native_pc()
        .and_then(crate::beam_ranges::erts_find_function_from_pc)
        .map_or(O::Int(0), |mfa| {
            let (module, function, arity) = crate::native_bridge::mfa_names(mfa);
            O::Tuple(vec![
                O::Atom(module.to_owned()),
                O::Atom(function.to_owned()),
                O::Int(arity as i64),
            ])
        });
    let Some(timestamp) = profile_timestamp(profile_timestamp_mode()) else {
        return;
    };
    let message = O::Tuple(vec![
        O::Atom("profile".into()),
        pid,
        O::Atom(if active { "active" } else { "inactive" }.into()),
        where_mfa,
        timestamp,
    ]);
    let Ok(message) = from_owned(
        &message,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    ) else {
        return;
    };
    if let Ok(message) = Message::copy_from(message)
        && process.runtime.is_some()
        && let Some(to) = target.to_term()
    {
        crate::erl_trace::enqueue_sys_msg(
            crate::erl_trace::SysMsgType::Sysprof,
            Some(ctx.pid()),
            to,
            message,
        );
    }
}

fn timestamp_flag(timestamp: Timestamp) -> u8 {
    match timestamp {
        Timestamp::Now => PROFILE_TIMESTAMP_NOW,
        Timestamp::Monotonic => PROFILE_TIMESTAMP_MONOTONIC,
        Timestamp::StrictMonotonic => PROFILE_TIMESTAMP_STRICT_MONOTONIC,
    }
}

fn profile_timestamp_mode() -> Timestamp {
    match PROFILE_TIMESTAMP.load(Ordering::Relaxed) {
        PROFILE_TIMESTAMP_MONOTONIC => Timestamp::Monotonic,
        PROFILE_TIMESTAMP_STRICT_MONOTONIC => Timestamp::StrictMonotonic,
        PROFILE_TIMESTAMP_NOW => Timestamp::Now,
        _ => unreachable!("invalid erts_system_profile_ts_type"),
    }
}

/// Capture the system profile timestamp using the VM-wide Erlang clock.
// Port of erts/emulator/beam/erl_trace.c (`take_timestamp`, `write_timestamp`), OTP-29.1.1.
fn profile_timestamp(timestamp: Timestamp) -> Option<O> {
    match timestamp {
        Timestamp::Now => {
            let micros = arinsal_sched::erl_time_sup::next_now_micros()?;
            let seconds = micros.div_euclid(1_000_000);
            Some(O::Tuple(vec![
                O::Int(seconds.div_euclid(1_000_000)),
                O::Int(seconds.rem_euclid(1_000_000)),
                O::Int(micros.rem_euclid(1_000_000)),
            ]))
        }
        Timestamp::Monotonic => Some(owned_integer(
            arinsal_sched::erl_time_sup::monotonic_time_nanos(),
        )),
        Timestamp::StrictMonotonic => Some(O::Tuple(vec![
            owned_integer(arinsal_sched::erl_time_sup::monotonic_time_nanos()),
            owned_integer(arinsal_sched::unique::next_unique_monotonic()),
        ])),
    }
}

fn owned_integer(value: i128) -> O {
    i64::try_from(value).map_or_else(|_| O::BigInt(arinsal_etf::BigInt::from(value)), O::Int)
}

pub(crate) fn string_list_to_float(process: &mut Process, term: Term) -> Result<Term, VmError> {
    // Port of erts/emulator/beam/bif.c:3517 (string_list_to_float_1), OTP-29.1.1.
    let owned = to_owned(term).map_err(|_| badarg())?;
    if owned == O::Nil
        || matches!(&owned, O::List { elems, tail } if elems.is_empty() && **tail == O::Nil)
    {
        return tuple(
            process,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::NO_FLOAT),
            ],
        );
    }
    let O::List { elems, tail } = &owned else {
        return tuple(
            process,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::NOT_A_LIST),
            ],
        );
    };
    if **tail != O::Nil {
        return Err(badarg());
    }
    let mut bytes = Vec::with_capacity(elems.len());
    for item in elems {
        let O::Int(n) = item else {
            return Err(badarg());
        };
        let byte = u8::try_from(*n).map_err(|_| badarg())?;
        bytes.push(byte);
    }
    let Some((token, end)) = scan_string_float(&bytes) else {
        return tuple(
            process,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::NO_FLOAT),
            ],
        );
    };
    let Ok(number) = arinsal_float::list_to_float(&token) else {
        return tuple(
            process,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::NO_FLOAT),
            ],
        );
    };
    let rest = O::list(bytes[end..].iter().map(|b| O::Int(i64::from(*b))).collect());
    let (rest, float) = {
        let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
        let rest = from_owned(&rest, &mut heap).map_err(|_| badarg())?;
        let float = TermBuilder::new(&mut heap)
            .float(number)
            .map_err(|_| badarg())?;
        (rest, float)
    };
    tuple(process, &[float, rest])
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StringFloatPart {
    Sign,
    Integer,
    Fraction,
    ExponentSign,
    ExponentStart,
    Exponent,
    End,
}

// Port of erts/emulator/beam/bif.c:3517-3664 (string_list_to_float_1), OTP-29.1.1.
fn scan_string_float(bytes: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut part = StringFloatPart::Sign;
    let mut index = 0;
    let mut saved_index = 0;
    let mut saved_token_len = 0;
    let mut token = Vec::with_capacity(bytes.len());

    while let Some(&byte) = bytes.get(index) {
        match byte {
            b'-' | b'+' => match part {
                StringFloatPart::Sign => {
                    part = StringFloatPart::Integer;
                    if byte == b'+' {
                        index += 1;
                        continue;
                    }
                }
                StringFloatPart::ExponentSign => part = StringFloatPart::ExponentStart,
                StringFloatPart::ExponentStart => {
                    index = saved_index;
                    token.truncate(saved_token_len);
                    part = StringFloatPart::End;
                }
                _ => part = StringFloatPart::End,
            },
            b'.' | b',' => match part {
                StringFloatPart::Integer => part = StringFloatPart::Fraction,
                StringFloatPart::ExponentSign | StringFloatPart::ExponentStart => {
                    index = saved_index;
                    token.truncate(saved_token_len);
                    part = StringFloatPart::End;
                }
                _ => part = StringFloatPart::End,
            },
            b'e' | b'E' => match part {
                StringFloatPart::Fraction => {
                    saved_index = index;
                    saved_token_len = token.len();
                    part = StringFloatPart::ExponentSign;
                }
                StringFloatPart::ExponentStart | StringFloatPart::ExponentSign => {
                    index = saved_index;
                    token.truncate(saved_token_len);
                    part = StringFloatPart::End;
                }
                _ => part = StringFloatPart::End,
            },
            b'0'..=b'9' => match part {
                StringFloatPart::Sign => part = StringFloatPart::Integer,
                StringFloatPart::ExponentSign | StringFloatPart::ExponentStart => {
                    part = StringFloatPart::Exponent;
                }
                _ => {}
            },
            _ => break,
        }

        if part == StringFloatPart::End {
            break;
        }
        token.push(byte);
        index += 1;
    }

    if matches!(
        part,
        StringFloatPart::ExponentSign | StringFloatPart::ExponentStart
    ) {
        index = saved_index;
        token.truncate(saved_token_len);
    }
    if token.is_empty() {
        None
    } else {
        Some((token, index))
    }
}

fn tuple(process: &mut Process, items: &[Term]) -> Result<Term, VmError> {
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    TermBuilder::new(&mut heap)
        .tuple(items)
        .map_err(|_| badarg())
}
fn badarg() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        arinsal_term::atoms::BADARG,
    )))
}
