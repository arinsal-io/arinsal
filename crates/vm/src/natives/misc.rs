//! Port of erts/emulator/beam/erl_bif_trace.c and erl_trace.c profile helpers.
//!
//! Miscellaneous OTP 29.1.1 BIFs whose state belongs to the VM process layer.

use crate::natives::bif::erts_bif_prep_error;
use crate::process::Message;
use arinsal_etf::OwnedTerm as O;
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
pub(crate) fn profile_get(p: &mut crate::CP<'_>) -> Term {
    // Port of erts/emulator/beam/erl_bif_trace.c:3725 (system_profile_get), OTP-29.1.1.
    let Some(target) = crate::erl_trace::get_system_profile() else {
        return Term::atom(arinsal_term::atoms::UNDEFINED);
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
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    from_owned(&result, &mut heap).expect("profile_get builds valid terms")
}

/// `system_profile_2` body: store the profiler and flags, return the previous setting.
// Port of erts/emulator/beam/erl_bif_trace.c:3762 (system_profile_2), OTP-29.1.1.
pub(crate) fn profile_set(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    // Port of erts/emulator/beam/erl_bif_trace.c:3762 (system_profile_2), OTP-29.1.1.
    let (Ok(target), Ok(options)) = (to_owned(args[0]), to_owned(args[1])) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    if target == O::Atom("undefined".into()) || options == O::Nil {
        let previous = profile_get(p);
        system_profile_clear();
        return previous;
    }
    let O::List { elems, tail } = &options else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    if **tail != O::Nil || !matches!(target, O::Pid { .. } | O::Port { .. }) {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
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
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        if !allowed.contains(&name.as_str()) {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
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
    let previous = profile_get(p);
    // Port of erts/emulator/beam/erl_bif_trace.c:3784-3837 (system_profile_2: unlock MAIN,
    // erts_thr_progress_block, update system_profile + flags + active_sched snapshot,
    // erts_thr_progress_unblock, lock MAIN), OTP-29.1.1.
    let mut apply = Some(|| {
        crate::erl_trace::set_system_profile(Some(target));
        PROFILE_FLAGS.store(enabled, Ordering::Relaxed);
        if enabled & PROFILE_SCHEDULER != 0 {
            crate::erl_trace::erts_system_profile_setup_active_schedulers();
        }
        PROFILE_TIMESTAMP.store(timestamp_flag(timestamp), Ordering::Relaxed);
    });
    if crate::erts_get_scheduler_data(|esdp| {
        crate::erts_thr_progress_block_with_main_released(esdp, || {
            apply.take().expect("apply system_profile")();
        });
    })
    .is_none()
        && let Some(apply) = apply.take()
    {
        apply();
    }
    previous
}

/// Whether `system_profile` scheduler profiling is enabled (`erts_system_profile_flags.scheduler`).
// Port of erts/emulator/beam/erl_process.c:2941,2951,7862,8101, OTP-29.1.1.
#[inline(always)]
pub(crate) fn profile_scheduler_enabled() -> bool {
    PROFILE_FLAGS.load(Ordering::Relaxed) & PROFILE_SCHEDULER != 0
}

/// Build and queue a scheduler transition message without a process lock, updating `active_sched`
/// under `smq_mtx`.
// Port of erts/emulator/beam/erl_trace.c:1957 (profile_scheduler), OTP-29.1.1.
pub(crate) fn profile_scheduler_event(scheduler_id: u32, active: bool) {
    if !profile_scheduler_enabled() {
        return;
    }
    let Some(profile) = crate::erl_trace::get_system_profile() else {
        return;
    };
    let Some(target) = profile_target(&profile).and_then(crate::Pid::to_term) else {
        return;
    };
    let ts_mode = profile_timestamp_mode();
    crate::erl_trace::enqueue_profile_scheduler(target, active, |active_schedulers| {
        let timestamp = profile_timestamp(ts_mode)?;
        Message::system_message_owned(&O::Tuple(vec![
            O::Atom("profile".into()),
            O::Atom("scheduler".into()),
            O::Int(scheduler_id as i64),
            O::Atom(if active { "active" } else { "inactive" }.into()),
            O::Int(active_schedulers as i64),
            timestamp,
        ]))
        .ok()
    });
}

/// Emit a port queue transition from the port task's runnable boundary.
// Port of erts/emulator/beam/erl_trace.c:2330 (profile_runnable_port), OTP-29.1.1.
/// Whether `profile(runnable_ports)` is on (hot paths test it before building an event).
pub(crate) fn profile_ports_enabled() -> bool {
    PROFILE_FLAGS.load(Ordering::Relaxed) & PROFILE_RUNNABLE_PORTS != 0
}

pub(crate) fn profile_port_event(port_id: Term, active: bool) {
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
            id: crate::port::internal_port_data(port_id),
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
    if let Some(to) = target.to_term() {
        let message = Message::system_message(message);
        crate::erl_trace::enqueue_sys_msg(
            crate::erl_trace::SysMsgType::Sysprof,
            // erts passes the port identifier as `from`; never the profiler process.
            None,
            to,
            message,
        );
    }
}

fn profile_target(profile: &O) -> Option<crate::Pid> {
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
    Term::pid(*id, *serial).and_then(crate::Pid::from_term)
}

/// Whether runnable-process profiling is enabled (`erlang:system_profile/2`).
pub(crate) fn profile_runnable_procs() -> bool {
    PROFILE_FLAGS.load(Ordering::Relaxed) & PROFILE_RUNNABLE_PROCS != 0
}

/// Emit the runnable-process profile event of process `id` to the system profiler, from any
/// thread: the message is built in a heap fragment of its own, never on the process' heap.
/// `current` and `i` are `p->current` and `p->i` read without the main lock; `delay` keeps the
/// code they point into from being purged until the function name has been read.
// Port of erts/emulator/beam/erl_trace.c:2357 (profile_runnable_proc), OTP-29.1.1.
pub(crate) fn profile_runnable_proc(
    id: crate::Pid,
    exiting: bool,
    current: usize,
    i: usize,
    active: bool,
    delay: crate::UnmanagedDelay<'_>,
) {
    // `where`: `p->current`, else the function `p->i` is in; an exiting process has none.
    let cmfa = if exiting {
        None
    } else if current != 0 {
        crate::raw::beam_common_ffi::code_mfa(current as u64).and_then(
            |(module, function, arity)| {
                let atoms = arinsal_term::global_atoms();
                Some((atoms.text(module)?, atoms.text(function)?, arity as usize))
            },
        )
    } else if i != 0 {
        crate::beam_ranges::erts_find_function_from_pc(i).map(crate::native_bridge::mfa_names)
    } else {
        None
    };
    let where_mfa = cmfa.map_or(O::Int(0), |(module, function, arity)| {
        O::Tuple(vec![
            O::Atom(module.to_owned()),
            O::Atom(function.to_owned()),
            O::Int(arity as i64),
        ])
    });
    delay.continue_();
    let Some(pid) = id.to_term().and_then(|pid| to_owned(pid).ok()) else {
        return;
    };
    let Some(profile) = crate::erl_trace::get_system_profile() else {
        return;
    };
    let Some(target) = profile_target(&profile).and_then(crate::Pid::to_term) else {
        return;
    };
    let Some(timestamp) = profile_timestamp(profile_timestamp_mode()) else {
        return;
    };
    let Ok(message) = Message::system_message_owned(&O::Tuple(vec![
        O::Atom("profile".into()),
        pid,
        O::Atom(if active { "active" } else { "inactive" }.into()),
        where_mfa,
        timestamp,
    ])) else {
        return;
    };
    crate::erl_trace::enqueue_sys_msg(
        crate::erl_trace::SysMsgType::Sysprof,
        Some(id),
        target,
        message,
    );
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
            let micros = arinsal_erts_process::erl_time_sup::get_now_micros();
            let seconds = micros.div_euclid(1_000_000);
            Some(O::Tuple(vec![
                O::Int(seconds.div_euclid(1_000_000)),
                O::Int(seconds.rem_euclid(1_000_000)),
                O::Int(micros.rem_euclid(1_000_000)),
            ]))
        }
        Timestamp::Monotonic => Some(owned_integer(
            i128::from(arinsal_erts_process::erl_time_sup::erts_get_monotonic_time_opt(None))
                + i128::from(arinsal_erts_process::erl_time_sup::ERTS_MONOTONIC_OFFSET_NATIVE),
        )),
        Timestamp::StrictMonotonic => Some(O::Tuple(vec![
            owned_integer(
                i128::from(arinsal_erts_process::erl_time_sup::erts_get_monotonic_time_opt(None))
                    + i128::from(arinsal_erts_process::erl_time_sup::ERTS_MONOTONIC_OFFSET_NATIVE),
            ),
            owned_integer(crate::unique::next_unique_monotonic()),
        ])),
    }
}

fn owned_integer(value: i128) -> O {
    i64::try_from(value).map_or_else(|_| O::BigInt(arinsal_etf::BigInt::from(value)), O::Int)
}

pub(crate) fn string_list_to_float(p: &mut crate::CP<'_>, term: Term) -> Term {
    // Port of erts/emulator/beam/bif.c:3517 (string_list_to_float_1), OTP-29.1.1.
    let Ok(owned) = to_owned(term) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    if owned == O::Nil
        || matches!(&owned, O::List { elems, tail } if elems.is_empty() && **tail == O::Nil)
    {
        return tuple(
            p,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::NO_FLOAT),
            ],
        );
    }
    let O::List { elems, tail } = &owned else {
        return tuple(
            p,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::NOT_A_LIST),
            ],
        );
    };
    if **tail != O::Nil {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    }
    let mut bytes = Vec::with_capacity(elems.len());
    for item in elems {
        let O::Int(n) = item else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let Ok(byte) = u8::try_from(*n) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        bytes.push(byte);
    }
    let Some((token, end)) = scan_string_float(&bytes) else {
        return tuple(
            p,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::NO_FLOAT),
            ],
        );
    };
    let Ok(number) = arinsal_float::list_to_float(&token) else {
        return tuple(
            p,
            &[
                Term::atom(arinsal_term::atoms::ERROR),
                Term::atom(arinsal_term::atoms::NO_FLOAT),
            ],
        );
    };
    let rest = O::list(bytes[end..].iter().map(|b| O::Int(i64::from(*b))).collect());
    let (rest, float) = {
        let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
        let Ok(rest) = from_owned(&rest, &mut heap) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let float = TermBuilder::new(&mut heap).float(number);
        (rest, float)
    };
    tuple(p, &[float, rest])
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

fn tuple(p: &mut crate::CP<'_>, items: &[Term]) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap)
        .tuple(items)
        .expect("tuple allocation")
}
