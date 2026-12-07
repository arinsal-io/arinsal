//! Port of erts/emulator/beam/erl_bif_trace.c and erl_trace.c profile helpers.
//!
//! Miscellaneous OTP 29.1.1 BIFs whose state belongs to the VM process layer.

use crate::natives::bif::erts_bif_prep_error;
use arinsal_etf::OwnedTerm;
use arinsal_term::message::{MessageHeap, NodeFragment};
use arinsal_term::{HeapAlloc, Term, TermBuilder, atoms, to_owned};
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
// Port of erts/emulator/beam/erl_bif_trace.c:3725-3754 (system_profile_get), OTP-29.1.1.
pub(crate) fn profile_get(p: &mut crate::CP<'_>) -> Term {
    let Some(target) =
        crate::erl_trace::get_system_profile().and_then(|profile| profile_target_term(&profile))
    else {
        return Term::atom(atoms::UNDEFINED);
    };
    let enabled = PROFILE_FLAGS.load(Ordering::Relaxed);
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut builder = TermBuilder::new(&mut heap);
    let mut flags = Term::NIL;
    if enabled & PROFILE_RUNNABLE_PORTS != 0 {
        flags = builder.cons(crate::atom_cache::put("runnable_ports"), flags);
    }
    if enabled & PROFILE_RUNNABLE_PROCS != 0 {
        flags = builder.cons(crate::atom_cache::put("runnable_procs"), flags);
    }
    if enabled & PROFILE_SCHEDULER != 0 {
        flags = builder.cons(crate::atom_cache::put("scheduler"), flags);
    }
    if enabled & PROFILE_EXCLUSIVE != 0 {
        flags = builder.cons(crate::atom_cache::put("exclusive"), flags);
    }
    builder.tuple2(target, flags)
}

/// `system_profile_2` body: store the profiler and flags, return the previous setting.
// Port of erts/emulator/beam/erl_bif_trace.c:3762-3842 (system_profile_2), OTP-29.1.1.
pub(crate) fn profile_set(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let (profiler, mut list) = (args[0], args[1]);
    if profiler == Term::atom(atoms::UNDEFINED) || list == Term::NIL {
        let previous = profile_get(p);
        system_profile_clear();
        return previous;
    }
    if !profiler.is_pid() && !profiler.is_port() {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    }
    if arinsal_term::erl_iolist::iolist_cons(list).is_none() {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    }
    let am_scheduler = crate::atom_cache::put("scheduler");
    let am_runnable_procs = crate::atom_cache::put("runnable_procs");
    let am_runnable_ports = crate::atom_cache::put("runnable_ports");
    let am_exclusive = crate::atom_cache::put("exclusive");
    let am_timestamp = crate::atom_cache::put("timestamp");
    let am_monotonic_timestamp = crate::atom_cache::put("monotonic_timestamp");
    let am_strict_monotonic_timestamp = crate::atom_cache::put("strict_monotonic_timestamp");
    let mut enabled = 0u8;
    let mut timestamp = Timestamp::Now;
    while let Some((option, tail)) = arinsal_term::erl_iolist::iolist_cons(list) {
        if option == am_scheduler {
            enabled |= PROFILE_SCHEDULER;
        } else if option == am_runnable_procs {
            enabled |= PROFILE_RUNNABLE_PROCS;
        } else if option == am_runnable_ports {
            enabled |= PROFILE_RUNNABLE_PORTS;
        } else if option == am_exclusive {
            enabled |= PROFILE_EXCLUSIVE;
        } else if option == am_timestamp {
            timestamp = Timestamp::Now;
        } else if option == am_monotonic_timestamp {
            timestamp = Timestamp::Monotonic;
        } else if option == am_strict_monotonic_timestamp {
            timestamp = Timestamp::StrictMonotonic;
        } else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        list = tail;
    }
    if list != Term::NIL {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    }
    // Boundary with `crates/vm/src/erl_trace.rs` (`set_system_profile` still stores `OwnedTerm`).
    let Ok(target) = to_owned(profiler) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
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
// Port of erts/emulator/beam/erl_trace.c:1957-1993 (profile_scheduler), OTP-29.1.1.
pub(crate) fn profile_scheduler_event(scheduler_id: u32, active: bool) {
    if !profile_scheduler_enabled() {
        return;
    }
    let Some(target) =
        crate::erl_trace::get_system_profile().and_then(|profile| profile_target_term(&profile))
    else {
        return;
    };
    let ts_mode = profile_timestamp_mode();
    let am_profile = crate::atom_cache::put("profile");
    let am_scheduler = crate::atom_cache::put("scheduler");
    let state = crate::atom_cache::put(if active { "active" } else { "inactive" });
    crate::erl_trace::enqueue_profile_scheduler(target, active, |active_schedulers| {
        let ts = ProfileTimestamp::take(ts_mode);
        let hsz = 7 + ts.heap_size();
        let mut bp = NodeFragment::new_message_buffer(hsz);
        let msg = {
            let mut frag = bp.fragment_mut();
            let mut builder = TermBuilder::new(&mut frag);
            let ts_term = ts.write(&mut builder);
            builder
                .tuple(&[
                    am_profile,
                    am_scheduler,
                    Term::make_small(i64::from(scheduler_id)),
                    state,
                    Term::make_small(active_schedulers as i64),
                    ts_term,
                ])
                .expect("profile_scheduler tuple fits in message buffer")
        };
        Some((msg, Some(MessageHeap::Node(bp))))
    });
}

/// Emit a port queue transition from the port task's runnable boundary.
// Port of erts/emulator/beam/erl_trace.c:2330-2353 (profile_runnable_port), OTP-29.1.1.
/// Whether `profile(runnable_ports)` is on (hot paths test it before building an event).
pub(crate) fn profile_ports_enabled() -> bool {
    PROFILE_FLAGS.load(Ordering::Relaxed) & PROFILE_RUNNABLE_PORTS != 0
}

// Port of erts/emulator/beam/erl_trace.c:2330-2353 (profile_runnable_port), OTP-29.1.1.
pub(crate) fn profile_port_event(port_id: Term, active: bool) {
    if PROFILE_FLAGS.load(Ordering::Relaxed) & PROFILE_RUNNABLE_PORTS == 0 {
        return;
    }
    let Some(to) =
        crate::erl_trace::get_system_profile().and_then(|profile| profile_target_term(&profile))
    else {
        return;
    };
    let ts = ProfileTimestamp::take(profile_timestamp_mode());
    let hsz = 6 + ts.heap_size();
    let mut bp = NodeFragment::new_message_buffer(hsz);
    let msg = {
        let mut frag = bp.fragment_mut();
        let mut builder = TermBuilder::new(&mut frag);
        let ts_term = ts.write(&mut builder);
        builder.tuple5(
            crate::atom_cache::put("profile"),
            port_id,
            crate::atom_cache::put(if active { "active" } else { "inactive" }),
            Term::make_small(0),
            ts_term,
        )
    };
    crate::erl_trace::enqueue_sys_msg(
        crate::erl_trace::SysMsgType::Sysprof,
        // erts passes the port identifier as `from`; never the profiler process.
        None,
        to,
        (msg, Some(MessageHeap::Node(bp))),
    );
}

fn profile_target_term(profile: &OwnedTerm) -> Option<Term> {
    let local_name = crate::node_tables::this_node().0;
    match profile {
        OwnedTerm::Pid {
            node,
            id,
            serial,
            creation,
        } if *creation == 0 && (node == "nonode@nohost" || node == local_name) => {
            Term::pid(*id, *serial)
        }
        OwnedTerm::Port { node, id, creation }
            if *creation == 0 && (node == "nonode@nohost" || node == local_name) =>
        {
            Term::port(*id)
        }
        _ => None,
    }
}

/// Whether runnable-process profiling is enabled (`erlang:system_profile/2`).
pub(crate) fn profile_runnable_procs() -> bool {
    PROFILE_FLAGS.load(Ordering::Relaxed) & PROFILE_RUNNABLE_PROCS != 0
}

/// Emit the runnable-process profile event of process `id` to the system profiler, from any
/// thread: the message is built in a heap fragment of its own, never on the process' heap.
/// `current` and `i` are `p->current` and `p->i` read without the main lock; `delay` keeps the
/// code they point into from being purged until the function name has been read.
// Port of erts/emulator/beam/erl_trace.c:2357-2409 (profile_runnable_proc), OTP-29.1.1.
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
        crate::raw::beam_common_ffi::code_mfa(current as u64).map(|(module, function, arity)| {
            (Term::atom(module), Term::atom(function), arity as usize)
        })
    } else if i != 0 {
        crate::beam_ranges::erts_find_function_from_pc(i).map(|mfa| {
            (
                Term::from_immed_word(mfa.module).expect("mfa module atom"),
                Term::from_immed_word(mfa.function).expect("mfa function atom"),
                mfa.arity,
            )
        })
    } else {
        None
    };
    delay.continue_();
    let Some(pid_term) = id.to_term() else {
        return;
    };
    let Some(target) =
        crate::erl_trace::get_system_profile().and_then(|profile| profile_target_term(&profile))
    else {
        return;
    };
    let ts = ProfileTimestamp::take(profile_timestamp_mode());
    let where_words = if cmfa.is_some() { 4 } else { 0 };
    let hsz = where_words + 6 + ts.heap_size();
    let mut bp = NodeFragment::new_message_buffer(hsz);
    let msg = {
        let mut frag = bp.fragment_mut();
        let mut builder = TermBuilder::new(&mut frag);
        let where_mfa = match cmfa {
            Some((module, function, arity)) => {
                builder.tuple3(module, function, Term::make_small(arity as i64))
            }
            None => Term::make_small(0),
        };
        let ts_term = ts.write(&mut builder);
        builder.tuple5(
            crate::atom_cache::put("profile"),
            pid_term,
            crate::atom_cache::put(if active { "active" } else { "inactive" }),
            where_mfa,
            ts_term,
        )
    };
    crate::erl_trace::enqueue_sys_msg(
        crate::erl_trace::SysMsgType::Sysprof,
        Some(id),
        target,
        (msg, Some(MessageHeap::Node(bp))),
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

/// Captured system profile timestamp (`ErtsTraceTimeStamp`).
// Port of erts/emulator/beam/erl_trace.c:136-263 (ErtsTraceTimeStamp, take_timestamp,
// write_timestamp), OTP-29.1.1.
enum ProfileTimestamp {
    Now { mega: i64, secs: i64, micros: i64 },
    Monotonic(i128),
    StrictMonotonic { time: i128, unique: i128 },
}

impl ProfileTimestamp {
    fn take(mode: Timestamp) -> Self {
        match mode {
            Timestamp::Now => {
                let micros = arinsal_erts_process::erl_time_sup::get_now_micros();
                let seconds = micros.div_euclid(1_000_000);
                Self::Now {
                    mega: seconds.div_euclid(1_000_000),
                    secs: seconds.rem_euclid(1_000_000),
                    micros: micros.rem_euclid(1_000_000),
                }
            }
            Timestamp::Monotonic => Self::Monotonic(
                i128::from(arinsal_erts_process::erl_time_sup::erts_get_monotonic_time_opt(None))
                    + i128::from(arinsal_erts_process::erl_time_sup::ERTS_MONOTONIC_OFFSET_NATIVE),
            ),
            Timestamp::StrictMonotonic => Self::StrictMonotonic {
                time: i128::from(
                    arinsal_erts_process::erl_time_sup::erts_get_monotonic_time_opt(None),
                ) + i128::from(
                    arinsal_erts_process::erl_time_sup::ERTS_MONOTONIC_OFFSET_NATIVE,
                ),
                unique: crate::unique::next_unique_monotonic(),
            },
        }
    }

    fn heap_size(&self) -> usize {
        match *self {
            Self::Now { .. } => 4,
            Self::Monotonic(value) => int_i128_words(value),
            Self::StrictMonotonic { time, unique } => {
                3 + int_i128_words(time) + int_i128_words(unique)
            }
        }
    }

    fn write<H: HeapAlloc + ?Sized>(&self, builder: &mut TermBuilder<'_, H>) -> Term {
        match *self {
            Self::Now { mega, secs, micros } => builder.tuple3(
                Term::make_small(mega),
                Term::make_small(secs),
                Term::make_small(micros),
            ),
            Self::Monotonic(value) => builder.int_from_i128(value),
            Self::StrictMonotonic { time, unique } => {
                let t = builder.int_from_i128(time);
                let u = builder.int_from_i128(unique);
                builder.tuple2(t, u)
            }
        }
    }
}

fn int_i128_words(value: i128) -> usize {
    if i64::try_from(value).ok().and_then(Term::small).is_some() {
        return 0;
    }
    if (value.unsigned_abs() >> 64) == 0 {
        2
    } else {
        3
    }
}

/// `string:list_to_float/1` BIF.
// Port of erts/emulator/beam/bif.c:3517-3686 (string_list_to_float_1), OTP-29.1.1.
pub(crate) fn string_list_to_float(p: &mut crate::CP<'_>, term: Term) -> Term {
    if term == Term::NIL {
        return tuple(p, &[Term::atom(atoms::ERROR), Term::atom(atoms::NO_FLOAT)]);
    }
    if arinsal_term::erl_iolist::iolist_cons(term).is_none() {
        return tuple(
            p,
            &[Term::atom(atoms::ERROR), Term::atom(atoms::NOT_A_LIST)],
        );
    }

    let mut token = Vec::with_capacity(128);
    let mut list = term;
    let mut saved_list = list;
    let mut saved_token_len = 0usize;
    let mut part = StringFloatPart::Sign;

    while let Some((head, tail)) = arinsal_term::erl_iolist::iolist_cons(list) {
        let Some(code) = head.as_small() else {
            break;
        };
        let mut skip_push = false;
        let byte = match code {
            0x2d => {
                match part {
                    StringFloatPart::Sign => part = StringFloatPart::Integer,
                    StringFloatPart::ExponentSign => part = StringFloatPart::ExponentStart,
                    StringFloatPart::ExponentStart => {
                        token.truncate(saved_token_len);
                        list = saved_list;
                        part = StringFloatPart::End;
                    }
                    _ => part = StringFloatPart::End,
                }
                b'-'
            }
            0x2b => {
                match part {
                    StringFloatPart::Sign => {
                        part = StringFloatPart::Integer;
                        skip_push = true;
                    }
                    StringFloatPart::ExponentSign => part = StringFloatPart::ExponentStart,
                    StringFloatPart::ExponentStart => {
                        token.truncate(saved_token_len);
                        list = saved_list;
                        part = StringFloatPart::End;
                    }
                    _ => part = StringFloatPart::End,
                }
                b'+'
            }
            0x2e | 0x2c => {
                match part {
                    StringFloatPart::Integer => part = StringFloatPart::Fraction,
                    StringFloatPart::ExponentSign | StringFloatPart::ExponentStart => {
                        token.truncate(saved_token_len);
                        list = saved_list;
                        part = StringFloatPart::End;
                    }
                    _ => part = StringFloatPart::End,
                }
                code as u8
            }
            0x65 | 0x45 => {
                match part {
                    StringFloatPart::Fraction => {
                        saved_token_len = token.len();
                        saved_list = list;
                        part = StringFloatPart::ExponentSign;
                    }
                    StringFloatPart::ExponentStart | StringFloatPart::ExponentSign => {
                        token.truncate(saved_token_len);
                        list = saved_list;
                        part = StringFloatPart::End;
                    }
                    _ => part = StringFloatPart::End,
                }
                code as u8
            }
            0x30..=0x39 => {
                match part {
                    StringFloatPart::Sign => part = StringFloatPart::Integer,
                    StringFloatPart::ExponentSign | StringFloatPart::ExponentStart => {
                        part = StringFloatPart::Exponent;
                    }
                    _ => {}
                }
                code as u8
            }
            _ => break,
        };

        if part == StringFloatPart::End {
            if token.len() < 3 {
                return tuple(p, &[Term::atom(atoms::ERROR), Term::atom(atoms::NO_FLOAT)]);
            }
            break;
        }
        if !skip_push {
            token.push(byte);
        }
        list = tail;
    }

    if matches!(
        part,
        StringFloatPart::ExponentSign | StringFloatPart::ExponentStart
    ) {
        token.truncate(saved_token_len);
        list = saved_list;
    }

    if token.is_empty() {
        return tuple(p, &[Term::atom(atoms::ERROR), Term::atom(atoms::NO_FLOAT)]);
    }
    let Ok(number) = arinsal_float::list_to_float(&token) else {
        return tuple(p, &[Term::atom(atoms::ERROR), Term::atom(atoms::NO_FLOAT)]);
    };
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    let mut builder = TermBuilder::new(&mut heap);
    let float = builder.float(number);
    builder.tuple2(float, list)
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

fn tuple(p: &mut crate::CP<'_>, items: &[Term]) -> Term {
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap)
        .tuple(items)
        .expect("tuple allocation")
}
