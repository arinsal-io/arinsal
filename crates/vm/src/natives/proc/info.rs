//! The item loop of `process_info`: `erts_process_info`, its dispatcher `process_info_aux`, and the heap-factory
//! reservations the items share.
//! Port of erts/emulator/beam/erl_bif_info.c (`process_info_bif`, `erts_process_info`, `process_info_aux`),
//! OTP-29.1.1.

use super::badarg;
use super::gc_info::{
    process_info_item_garbage_collection, process_info_item_garbage_collection_info,
};
use super::info_args::{
    ERTS_PI_FLAG_ALWAYS_WRAP, ERTS_PI_FLAG_FORCE_SIG_SEND, ERTS_PI_FLAG_REQUEST_FOR_OTHER,
    ERTS_PI_FLAG_SINGELTON, ERTS_PI_FLAG_WANT_MSGS, PI_ARGS, PROCESS_INFO_ARG_COUNT, pi_ix2flags,
    pi_ix2rsz,
};
use super::info_items::{
    current_stacktrace, process_info_item_backtrace, process_info_item_binary,
    process_info_item_current_function, process_info_item_current_location,
    process_info_item_dictionary, process_info_item_initial_call, process_info_item_label,
    process_info_item_links, process_info_item_messages, process_info_item_monitored_by,
    process_info_item_monitors, process_info_item_priority_messages,
    process_info_item_registered_name, suspending_term,
};
use super::process_flag::{priority_term, user_priority};
use super::raw;
use crate::process_lock::{ERTS_PROC_LOCK_MAIN, ErtsProcLocks};
use crate::{Pid, Process};
use arinsal_term::{HeapFactory, HeapFactoryBuilder, Term, TermBuilder, TermError};

/// One `erts_produce_heap(hfact, words, extra)` of `process_info`: a block of exactly `words`
/// words filled by `build` through a [`TermBuilder`]. On overflow, the factory releases the
/// current tail and uses `HAllocX`. `extra` is spare capacity if it needs a new fragment.
///
/// Port of `erts_produce_heap` (erts/emulator/beam/erl_message.h) and `erts_reserve_heap__`
/// (erl_message.c) on the process factory of `process_info_bif` (erl_bif_info.c), OTP-29.1.1.
pub(super) fn info_produce<R>(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    extra: usize,
    words: usize,
    build: impl FnOnce(&mut TermBuilder<'_, HeapFactoryBuilder<'_>>) -> R,
) -> R {
    factory.produce(p.heap_mut(), words, extra, build)
}

// Port of erts_bld_uint sizing/building used by process_info_aux, OTP-29.1.1.
fn info_uint(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    reserve: usize,
    value: usize,
) -> Term {
    if value <= arinsal_term::MAX_SMALL as usize {
        return Term::make_small(value as i64);
    }
    info_produce(factory, p, reserve, 2, |block| {
        block.int_from_u64(value as u64)
    })
}

/// `ERTS_PI_UNRESERVE`: take `words` out of the words still reserved for the result.
// Port of `ERTS_PI_UNRESERVE` (erl_bif_info.c): `ASSERT(RS >= SZ), RS -= SZ`.
#[inline(always)]
pub(super) fn info_unreserve(reserve: &mut usize, words: usize) {
    debug_assert!(*reserve >= words);
    *reserve = reserve.wrapping_sub(words);
}

/// `process_info_bif` around `erts_process_info`: `erts_factory_proc_init(&hfact, c_p)`,
/// the items, then `erts_factory_close`.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_bif), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(super) fn process_info(
    src: InfoSource<'_>,
    p: &mut crate::CP<'_>,
    item_ix: *const i32,
    item_extra: *const Term,
    len: usize,
    flags: i32,
    locks: ErtsProcLocks,
    reserve_size: usize,
    charge: bool,
) -> Term {
    let mut factory = HeapFactory::proc_init(p.heap_mut());
    let mut reds = 0;
    let result = process_info_with_factory(
        &mut factory,
        src,
        p,
        item_ix,
        item_extra,
        len,
        flags,
        locks,
        reserve_size,
        &mut reds,
    );
    factory.erts_factory_close();
    if charge {
        charge_info_reductions(p, reds);
    }
    result
}

/// Port of `erts_process_info` (erts/emulator/beam/erl_bif_info.c), OTP-29.1.1: `process` is
/// the caller and holds the result, built through `factory` (`hfact`: `process_info_bif`'s
/// `erts_factory_proc_init` or `handle_process_info`'s self-contained message factory);
/// `src` is the process read (`rp` in erts). `reserve_size` is the words the factory was
/// sized for.
#[allow(clippy::too_many_arguments)]
pub(super) fn process_info_with_factory(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    p: &mut crate::CP<'_>,
    item_ix: *const i32,
    item_extra: *const Term,
    len: usize,
    flags: i32,
    locks: ErtsProcLocks,
    reserve_size: usize,
    info_reds: &mut i32,
) -> Term {
    let mut msgq_len = -1;
    let mut reserve = reserve_size;
    if flags & ERTS_PI_FLAG_SINGELTON != 0 {
        // Port of erts/emulator/beam/erl_bif_info.c:1091 (erts_process_info), OTP-29.1.1.
        let extra = if item_extra.is_null() {
            Term::NON_VALUE
        } else {
            process_info_extra(factory, p, item_extra, 0, flags, &mut reserve)
        };
        return process_info_aux(
            factory,
            src,
            p,
            raw::pi_item(item_ix, 0),
            extra,
            locks,
            &mut msgq_len,
            flags,
            &mut reserve,
            info_reds,
        );
    }

    // `part_res` is indexed by the process-info argument index, like erts' ERTS_PI_ARGS array.
    let mut part_res = [Term::NON_VALUE; PROCESS_INFO_ARG_COUNT];
    if flags & ERTS_PI_FLAG_WANT_MSGS != 0 {
        part_res[4] = process_info_aux(
            factory,
            src,
            p,
            4,
            Term::NON_VALUE,
            locks,
            &mut msgq_len,
            flags,
            &mut reserve,
            info_reds,
        );
    }

    for item in (0..len).rev() {
        let index = raw::pi_item(item_ix, item);
        if index == 38 || part_res[index] != Term::NON_VALUE {
            continue;
        }
        part_res[index] = process_info_aux(
            factory,
            src,
            p,
            index,
            Term::NON_VALUE,
            locks,
            &mut msgq_len,
            flags,
            &mut reserve,
            info_reds,
        );
    }

    let mut result = Term::NIL;
    for item in (0..len).rev() {
        let index = raw::pi_item(item_ix, item);
        let pair = if index == 38 {
            let extra = process_info_extra(factory, p, item_extra, item, flags, &mut reserve);
            process_info_aux(
                factory,
                src,
                p,
                index,
                extra,
                locks,
                &mut msgq_len,
                flags,
                &mut reserve,
                info_reds,
            )
        } else {
            let pair = part_res[index];
            if index == 0 && pair == Term::NIL && flags & ERTS_PI_FLAG_ALWAYS_WRAP == 0 {
                continue;
            }
            pair
        };
        info_unreserve(&mut reserve, 2);
        result = info_produce(factory, p, reserve, 2, |block| block.cons(pair, result));
    }
    result
}

// Port of erts/emulator/beam/erl_bif_info.c (erts_process_info), OTP-29.1.1.
fn process_info_extra(
    factory: &mut HeapFactory,
    p: &mut crate::CP<'_>,
    item_extra: *const Term,
    index: usize,
    flags: i32,
    reserve: &mut usize,
) -> Term {
    let extra = raw::pi_extra(item_extra, index);
    if flags & ERTS_PI_FLAG_REQUEST_FOR_OTHER != 0 && extra.is_pointer() {
        let words = arinsal_term::size_object(extra);
        info_unreserve(reserve, words);
        info_produce(factory, p, *reserve, words, |block| {
            block.copy_struct(extra, words)
        })
    } else {
        extra
    }
}

/// The process `process_info_aux` reads (`rp` in erts). The result is always built on the
/// caller, whose heap is the factory (`hfact`); `Caller` is the case `rp == c_p`.
/// `CallerForOther` is `rp == c_p` answering another process's request signal: erts sets
/// `ERTS_PI_FLAG_REQUEST_FOR_OTHER` on the request (erl_bif_info.c:1483, `send_signal`).
#[derive(Clone, Copy)]
pub(super) enum InfoSource<'a> {
    Caller,
    CallerForOther,
    Other(&'a Process),
}

impl<'a> InfoSource<'a> {
    /// The source for reading, given the caller.
    pub(super) fn read<'b>(self, caller: &'b Process) -> &'b Process
    where
        'a: 'b,
    {
        match self {
            InfoSource::Caller | InfoSource::CallerForOther => caller,
            InfoSource::Other(rp) => rp,
        }
    }

    /// Read `rp->common.id` for the items that need a process identifier.
    fn pid(self, caller: &Process) -> Pid {
        Pid::from_internal(self.read(caller).id())
    }
}

/// Items another process answers from its state while its signal queues are empty, without a
/// request signal. erts sends a request for items flagged `ERTS_PI_FLAG_FORCE_SIG_SEND`
/// (`pi_args` in erl_bif_info.c:813-855).
fn remote_readable_ix(item_ix: usize) -> bool {
    item_ix < PI_ARGS.len() && pi_ix2flags(item_ix) & ERTS_PI_FLAG_FORCE_SIG_SEND == 0
}

/// One indexed item of `process_info`, including its key/value tuple.
// Port of erts/emulator/beam/erl_bif_info.c:1555-2330 (process_info_aux), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn process_info_aux(
    factory: &mut HeapFactory,
    src: InfoSource<'_>,
    p: &mut crate::CP<'_>,
    item_ix: usize,
    extra: Term,
    locks: ErtsProcLocks,
    msgq_len: &mut isize,
    flags: i32,
    reserve: &mut usize,
    info_reds: &mut i32,
) -> Term {
    // `(*reds)++`.
    *info_reds = info_reds.wrapping_add(1);
    // Port of the `ERTS_PI_UNRESERVE(reserve_size, pi_ix2rsz(item_ix))` that starts `process_info_aux`
    // (erl_bif_info.c), OTP-29.1.1.
    info_unreserve(reserve, pi_ix2rsz(item_ix));
    let key = PI_ARGS[item_ix].atom;
    // erl_bif_info.c's ERTS_ENABLE_LOCK_CHECK assertions: ordinary items need MAIN; status,
    // priority and suspending may be read with only MAIN or no item lock.
    if matches!(item_ix, 3 | 18 | 26) {
        debug_assert_eq!(locks & !ERTS_PROC_LOCK_MAIN, 0);
    } else {
        debug_assert_eq!(locks, ERTS_PROC_LOCK_MAIN);
    }
    // Callers check `remote_readable_ix` for a foreign source before the lock.
    debug_assert!(!matches!(src, InfoSource::Other(_)) || remote_readable_ix(item_ix));
    if item_ix == 38 {
        // Port of erts/emulator/beam/erl_bif_info.c:852, OTP-29.1.1.
        let value = p
            .dictionary_mut()
            .as_ref()
            .and_then(|dictionary| dictionary.get(extra))
            .unwrap_or_else(|| Term::atom(arinsal_term::atoms::UNDEFINED));
        // Port of erts/emulator/beam/erl_bif_info.c:2288 (ERTS_PI_IX_DICTIONARY_LOOKUP), OTP-29.1.1.
        let value = if crate::trace::is_sensitive(p.process()) {
            Term::atom(arinsal_term::atoms::UNDEFINED)
        } else {
            value
        };
        let words = if flags & ERTS_PI_FLAG_REQUEST_FOR_OTHER != 0 && value.is_pointer() {
            arinsal_term::size_object(value)
        } else {
            0
        };
        let (tuple_key, value) = info_produce(factory, p, *reserve, words + 3, |block| {
            let value = if words == 0 {
                value
            } else {
                block.copy_struct(value, words)
            };
            Ok::<_, TermError>((block.tuple2(PI_ARGS[9].atom, extra), value))
        })
        .expect("process_info reserves the words it builds");
        info_unreserve(reserve, 3);
        return info_produce(factory, p, *reserve, 3, |block| {
            block.tuple2(tuple_key, value)
        });
    }
    // Port of erts/emulator/beam/erl_bif_info.c:1622 (`switch (item_ix)`), OTP-29.1.1.
    let value = match item_ix {
        // Port of erts/emulator/beam/erl_bif_info.c:1742 (process_info_aux), OTP-29.1.1.
        5 => {
            let mut len = *msgq_len;
            if len < 0 {
                len = src.read(p.process()).heap.abi.sig_qs.mq_len;
            }
            debug_assert!(len >= 0);
            info_uint(factory, p, *reserve, len as usize)
        }
        // Port of erts/emulator/beam/erl_proc_sig_queue.c:6794 (messages process info), OTP-29.1.1.
        // Port of erts/emulator/beam/erl_bif_info.c:1692 (ERTS_PI_IX_MESSAGES), OTP-29.1.1.
        4 => process_info_item_messages(factory, p, msgq_len, flags, reserve, info_reds),
        // Port of erts/emulator/beam/erl_bif_info.c:1964 (ERTS_PI_IX_DICTIONARY), OTP-29.1.1.
        9 => process_info_item_dictionary(factory, p, *reserve, info_reds),
        // Port of erts/emulator/beam/erl_bif_info.c:1974 (ERTS_PI_IX_TRAP_EXIT), OTP-29.1.1.
        10 => Term::atom(if src.read(p.process()).trap_exit() {
            arinsal_term::atoms::TRUE
        } else {
            arinsal_term::atoms::FALSE
        }),
        12 => {
            let value = src.read(p.process()).heap.heap_size_words();
            info_uint(factory, p, *reserve, value)
        }
        // Port of erts/emulator/beam/erl_message.c:1006 (message queue data info), OTP-29.1.1.
        25 => {
            // ERTS_PI_FLAG_FORCE_SIG_SEND: read in the context of `rp` itself, which may cache
            // the decode size of its undecoded messages.
            debug_assert!(!matches!(src, InfoSource::Other(_)));
            let mut value = p.heap().total_heap_size_words();
            // Port of erts/emulator/beam/erl_bif_info.c:2021-2044, OTP-29.1.1.
            if p.process().message_queue_data() == crate::process::MessageQueueData::OnHeap {
                value = value.saturating_add(p.msgq().attached_message_words());
                *info_reds = info_reds.saturating_add((p.heap().abi.sig_qs.mq_len / 4) as i32);
            }
            info_uint(factory, p, *reserve, value)
        }
        13 => Term::small(src.read(p.process()).observed_stack_words() as i64)
            .expect("a small integer"),
        // Port of erts/emulator/beam/erl_bif_info.c:2060 (ERTS_PI_IX_MEMORY), OTP-29.1.1.
        14 => {
            // ERTS_PI_FLAG_FORCE_SIG_SEND lets the target cache external message sizes under MAIN.
            debug_assert!(!matches!(src, InfoSource::Other(_)));
            let size = crate::erl_process_dump::erts_process_memory(p, false);
            *info_reds = info_reds.saturating_add((p.heap().abi.sig_qs.mq_len / 4) as i32);
            info_uint(factory, p, *reserve, size)
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2114 (ERTS_PI_IX_REDUCTIONS), OTP-29.1.1:
        // `rp->reds + erts_current_reductions(c_p, rp)`.
        17 => {
            let rp = src.read(p.process());
            let current = crate::proc_create::erts_current_reductions(p.process(), rp);
            Term::small(
                rp.heap
                    .abi
                    .reds
                    .wrapping_add_signed(current)
                    .min(i64::MAX as u64) as i64,
            )
            .expect("a small integer")
        }
        // Port of erts/emulator/beam/erl_bif_info.c (process_info_aux: ERTS_PI_IX_STATUS),
        // OTP-29.1.1.
        3 => {
            use crate::psflg;

            let rp = src.read(p.process());
            let state = rp.proc_state().read_acqb();
            let status = crate::process::erts_process_state2status(state);
            // `c_p == rp` while it services another process's request. If that process could
            // have inspected the state itself, this one would have been `waiting`.
            if status == Term::atom(arinsal_term::atoms::RUNNING)
                && !matches!(src, InfoSource::Other(_))
                && state.intersects(psflg::RUNNING_SYS)
                && !state.intersects(psflg::ACTIVE | psflg::SIG_Q | psflg::NMSG_SIG_IN_Q)
                && (!state.intersects(psflg::SYS_TASKS) || !erts_have_non_prio_elev_sys_tasks(rp))
            {
                Term::atom(arinsal_term::atoms::WAITING)
            } else {
                status
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2107 (ERTS_PI_IX_GROUP_LEADER).
        16 => {
            let leader = src.read(p.process()).heap.abi.group_leader;
            if leader.is_immed() {
                leader
            } else {
                let words = arinsal_term::size_object(leader);
                info_produce(factory, p, *reserve, words, |block| {
                    block.copy_struct(leader, words)
                })
            }
        }
        6 => process_info_item_links(factory, p, reserve, info_reds),
        7 => process_info_item_monitors(factory, p, reserve, src.pid(p.process()), info_reds),
        8 => process_info_item_monitored_by(factory, p, reserve, src.pid(p.process()), info_reds),
        // The queue mode is the process's own (erts p->sig_qs.flags FS_OFF_HEAP_MSGQ).
        32 => src.read(p.process()).message_queue_data().to_term(),
        // Port of erts/emulator/beam/erl_bif_info.c:2271 (`rp->flags & F_ASYNC_DIST`),
        // OTP-29.1.1.
        37 => Term::atom(
            if src
                .read(p.process())
                .heap
                .has_flag(arinsal_term::pflags::F_ASYNC_DIST)
            {
                arinsal_term::atoms::TRUE
            } else {
                arinsal_term::atoms::FALSE
            },
        ),
        11 => crate::proc_create::raw::erts_psd_get_term(
            src.read(p.process()).psd(),
            crate::proc_create::raw::ERTS_PSD_ERROR_HANDLER,
        )
        .unwrap_or_else(|| Term::atom(arinsal_term::atoms::ERROR_HANDLER)),
        18 => priority_term(user_priority(src.read(p.process()))),
        23 => process_info_item_backtrace(factory, p, *reserve),
        20 => process_info_item_binary(factory, p, *reserve, false),
        // Port of erts/emulator/beam/beam_common.c (catchlevel), OTP-29.1.1.
        22 => Term::make_small(src.read(p.process()).heap.abi.catches as i64),
        2 => process_info_item_initial_call(factory, src, p, *reserve),
        1 => process_info_item_current_function(factory, p, reserve, src),
        30 => process_info_item_current_location(factory, p, reserve, src),
        31 => {
            // Port of erl_bif_info.c:2400 (`include_i = (p != rp || REQUEST_FOR_OTHER)`): a
            // target answering a request includes its own `i` (where it waits or yielded).
            let include_i = !matches!(src, InfoSource::Caller);
            current_stacktrace(factory, p, reserve, include_i)
        }
        15 => process_info_item_garbage_collection(factory, src, p, *reserve),
        33 => process_info_item_garbage_collection_info(factory, src, p, *reserve),
        // Port of erts/emulator/beam/erl_bif_info.c:2183 (ERTS_PI_IX_LAST_CALLS), OTP-29.1.1.
        24 => match crate::trace::saved_calls(src.read(p.process())) {
            None => Term::atom(arinsal_term::atoms::FALSE),
            Some(calls) => {
                let mut needed = calls.len() * 6;
                *reserve += needed;
                let mut list = Term::NIL;
                // Consed from the tail: newest first, so the list starts with the oldest.
                for call in calls.iter() {
                    let has_tuple = matches!(call, crate::trace::SavedCall::Export(..));
                    let words = if has_tuple { 6 } else { 2 };
                    needed -= words;
                    info_unreserve(reserve, words);
                    list = info_produce(factory, p, *reserve, words, |block| {
                        let item = match call {
                            crate::trace::SavedCall::Send => Term::atom(arinsal_term::atoms::SEND),
                            crate::trace::SavedCall::Receive => {
                                Term::atom(arinsal_term::atoms::RECEIVE)
                            }
                            crate::trace::SavedCall::Timeout => {
                                Term::atom(arinsal_term::atoms::TIMEOUT)
                            }
                            crate::trace::SavedCall::Export(export) => {
                                let Some((module, function, arity)) =
                                    crate::trace::saved_export_mfa(*export)
                                else {
                                    return Err(TermError::BadArg);
                                };
                                block.tuple3(
                                    Term::atom(module),
                                    Term::atom(function),
                                    Term::small(i64::from(arity)).ok_or(TermError::BadArg)?,
                                )
                            }
                        };
                        Ok(block.cons(item, list))
                    })
                    .expect("process_info reserves the words it builds");
                }
                if needed > 0 {
                    info_unreserve(reserve, needed);
                }
                list
            }
        },
        21 => {
            // erl_bif_info.c (ERTS_PI_IX_SEQUENTIAL_TRACE_TOKEN): `copy_struct` of
            // `SEQ_TRACE_TOKEN(rp)`.
            let token = crate::seq_trace::token_of(src.read(p.process()));
            let words = arinsal_term::size_object(token);
            info_produce(factory, p, *reserve, words, |block| {
                arinsal_term::copy_struct(token, block.heap_alloc(), words)
            })
        }
        26 => suspending_term(factory, p, reserve),
        19 => Term::small(crate::trace::flags(src.read(p.process())) as i64).unwrap(),
        0 => process_info_item_registered_name(src.read(p.process())),
        35 => Term::small(i64::from(src.read(p.process()).heap.fullsweep_after()))
            .expect("a small integer"),
        27 => {
            // Port of erts/emulator/beam/erl_process.h (`p->min_heap_size`), OTP-29.1.1.
            Term::small(src.read(p.process()).heap.min_heap_size_words() as i64)
                .expect("a small integer")
        }
        28 => Term::small(src.read(p.process()).heap.min_bin_vheap_size() as i64)
            .expect("a small integer"),
        29 => {
            let limit = src.read(p.process()).max_heap();
            crate::erl_gc::erts_max_heap_size_map(factory, p.heap_mut(), limit)
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2256 (ERTS_PI_IX_PARENT), OTP-29.1.1.
        36 => {
            let parent = src.read(p.process()).heap.abi.parent;
            if parent.is_immed() {
                parent
            } else {
                let words = arinsal_term::size_object(parent);
                info_produce(factory, p, *reserve, words, |block| {
                    block.copy_struct(parent, words)
                })
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2274-2283 (ERTS_PI_IX_MAGIC_REF), OTP-29.1.1.
        34 => {
            *info_reds = info_reds.saturating_add(10);
            process_info_item_binary(factory, p, 0, true)
        }
        39 => process_info_item_label(factory, p, flags, *reserve),
        40 => process_info_item_priority_messages(src.read(p.process())),
        // `default: return THE_NON_VALUE; /* will produce badarg */`
        _ => return badarg(p),
    };
    if item_ix == 0 && value == Term::NIL && flags & ERTS_PI_FLAG_ALWAYS_WRAP == 0 {
        return Term::NIL;
    }
    // Port of erts/emulator/beam/erl_bif_info.c:2329-2334 (`pi_ix2arg` then TUPLE2), OTP-29.1.1.
    info_unreserve(reserve, 3);
    factory.produce_tuple2(*reserve, key, value)
}

/// Charge the reductions of one `process_info` call (erl_bif_info.c:1601 and :1424, BUMP_REDS),
/// after its values are built, so this call's bump is visible to the next `process_info`.
// FCALLS is the live counter from native code and from the executor alike (`fold_fcalls`).
fn charge_info_reductions(p: &mut crate::CP<'_>, info_reds: i32) {
    crate::natives::bif::bump_reds(p, info_reds.min(i32::MAX / 2));
}

// Port of erts/emulator/beam/erl_process.c:7169 (erts_have_non_prio_elev_sys_tasks), OTP-29.1.1.
fn erts_have_non_prio_elev_sys_tasks(process: &Process) -> bool {
    let mut tasks = process.lock_status();
    process
        .sys_task_qs(&mut tasks)
        .as_ref()
        .is_some_and(|queues| {
            let mut qmask = queues.qmask();
            while qmask != 0 {
                let prio = qmask.trailing_zeros() as usize;
                if queues
                    .queue(prio)
                    .any(|task| !matches!(task.ty(), crate::signals::ErtsProcSysTaskType::PrioSig))
                {
                    return true;
                }
                qmask &= !(1 << prio);
            }
            false
        })
}
