//! The term of a driver term specification (`erl_drv_output_term`, `erl_drv_send_term`).
//!
//! Port of erts/emulator/beam/io.c (driver_deliver_term, deliver_vec_message), OTP-29.1.1:
//! a check pass that validates the specification and counts the heap words, then a build
//! pass onto the message heap. `ERL_DRV_BINARY` above `ERL_ONHEAP_BINARY_LIMIT` references
//! the driver's own Binary.

use crate::drv::{
    ERL_ONHEAP_BINARY_LIMIT, Port, SFLG_CLOSING, SFLGS_INVALID_DRIVER_LOOKUP, VecPart, layout,
    termspec,
};
use crate::natives::external_dec::ErtsBinary2TermState;
use arinsal_alloc::raw::OwnedBinaryRef;
use arinsal_term::{HeapAlloc, HeapFactory, Term, TermBuilder, heap_bits_size};
use std::ffi::c_int;
use std::sync::atomic::{Ordering, fence};

#[allow(unsafe_code)]
mod raw;
pub(super) use raw::B2tStates;

use crate::dist::ERL_REFC_BITS_SIZE;

const NIL: usize = layout::ERL_DRV_NIL as usize;
const ATOM: usize = layout::ERL_DRV_ATOM as usize;
const INT: usize = layout::ERL_DRV_INT as usize;
const PORT: usize = layout::ERL_DRV_PORT as usize;
const BINARY: usize = layout::ERL_DRV_BINARY as usize;
const STRING: usize = layout::ERL_DRV_STRING as usize;
const TUPLE: usize = layout::ERL_DRV_TUPLE as usize;
const LIST: usize = layout::ERL_DRV_LIST as usize;
const STRING_CONS: usize = layout::ERL_DRV_STRING_CONS as usize;
const PID: usize = layout::ERL_DRV_PID as usize;
const FLOAT: usize = layout::ERL_DRV_FLOAT as usize;
const EXT2TERM: usize = layout::ERL_DRV_EXT2TERM as usize;
const UINT: usize = layout::ERL_DRV_UINT as usize;
const BUF2BINARY: usize = layout::ERL_DRV_BUF2BINARY as usize;
const INT64: usize = layout::ERL_DRV_INT64 as usize;
const UINT64: usize = layout::ERL_DRV_UINT64 as usize;
const MAP: usize = layout::ERL_DRV_MAP as usize;

/// `BIG_UINT_HEAP_SIZE` (big.h): a one-digit bignum.
const BIG_UINT_HEAP_SIZE: usize = 2;
/// `FLOAT_SIZE_OBJECT` (erl_term.h).
const FLOAT_SIZE_OBJECT: usize = 2;
/// `MAP_HEADER_FLATMAP_SZ` (erl_map.h).
const MAP_HEADER_FLATMAP_SZ: usize = 3;
/// `MAP_SMALL_MAP_LIMIT` (erl_map.h).
const MAP_SMALL_MAP_LIMIT: usize = 32;
/// `DEF_ESTACK_SIZE` (global.h).
const DEF_ESTACK_SIZE: usize = 16;

/// `ERTS_B2T_STATES_DEF_STATES_SZ` (io.c).
const ERTS_B2T_STATES_DEF_STATES_SZ: usize = 5;
/// `ERTS_B2T_STATES_DEF_STATES_INC` (io.c).
const ERTS_B2T_STATES_DEF_STATES_INC: usize = 100;

fn small_need(value: i64) -> usize {
    if Term::small(value).is_some() {
        0
    } else {
        BIG_UINT_HEAP_SIZE
    }
}

pub(super) fn binary_need(size: usize) -> usize {
    if size <= ERL_ONHEAP_BINARY_LIMIT {
        heap_bits_size(size * 8)
    } else {
        ERL_REFC_BITS_SIZE
    }
}

/// `deliver_term_check_port`: the port named by `port_id` when it may deliver a term, with
/// its connected process when `connected` is asked for. `Err` is the result
/// `erl_drv_output_term` / `erl_drv_send_term` return at once: `-1` for no port or an invalid
/// one, `0` for a closing port. The port comes back only on a managed thread (the
/// `*trace_prt` erts sets with the port locked); an unmanaged thread delivers without a port.
// Port of erts/emulator/beam/io.c:6208 (deliver_term_check_port), OTP-29.1.1.
#[inline]
pub(crate) fn deliver_term_check_port(
    port_id: Term,
    connected: bool,
) -> Result<(Option<Port>, Option<crate::Pid>), c_int> {
    let dhndl = crate::erts_thr_progress_unmanaged_delay();
    let prt = crate::port::port_tab_lookup_in_interval(port_id).ok_or(-1)?;
    let state = prt.f_state().load(Ordering::Relaxed);
    if state & (SFLGS_INVALID_DRIVER_LOOKUP | SFLG_CLOSING) != 0 {
        std::hint::cold_path();
        return Err(if state & SFLGS_INVALID_DRIVER_LOOKUP != 0 {
            -1
        } else {
            0
        });
    }
    let managed = dhndl.is_managed();
    let to = connected.then(|| {
        // `ETHR_MEMBAR(ETHR_LoadLoad)` on an unmanaged thread orders the state read before
        // ERTS_PORT_GET_CONNECTED.
        if !managed {
            fence(Ordering::Acquire);
        }
        prt.connected()
    });
    Ok((managed.then_some(prt), to))
}

/// `driver_deliver_term(prt, to, data, len)`: `-1` for an invalid specification, `0` when the
/// message was not delivered (no receiver), `1` when it was queued. `prt` is the port send
/// tracing looks at (none from an unmanaged thread); `to` is the receiver's term word, which
/// no process has unless it is an internal pid.
// Port of erts/emulator/beam/io.c:5658 (driver_deliver_term), OTP-29.1.1.
pub(crate) fn driver_deliver_term(prt: Option<Port>, to: usize, data: &[usize]) -> c_int {
    let esdp = crate::erl_process::sched_data_key::erts_get_scheduler_data_ref();
    deliver_term(prt, termspec::pid(to), data, esdp, None)
}

/// Deliver an inet driver term using the caller's private mailbox when eligible.
pub(crate) fn driver_deliver_inet_term(
    prt: Option<Port>,
    to: Option<crate::Pid>,
    data: &[usize],
) -> c_int {
    let esdp = crate::erl_process::sched_data_key::erts_get_scheduler_data_ref();
    let immediate = immediate_inet_receiver(esdp, prt, to);
    deliver_term(prt, to, data, esdp, immediate)
}

fn deliver_term(
    prt: Option<Port>,
    to: Option<crate::Pid>,
    data: &[usize],
    esdp: Option<&crate::ErtsSchedulerData>,
    immediate: Option<crate::ProcPtr>,
) -> c_int {
    let mut b2t = B2tStates::new();
    // The term is checked before the port and the process.
    let Some(need) = check(data, &mut b2t) else {
        return -1;
    };
    driver_deliver_message(prt, to, need, esdp, immediate, |heap| {
        raw::build(data, &mut b2t, heap, esdp)
    })
}

/// Deliver a reply whose caller tag is already a validated local reference.
pub(crate) fn driver_deliver_inet_message(
    prt: Option<Port>,
    to: crate::Pid,
    need: usize,
    build: impl FnMut(&mut HeapFactory) -> Option<Term>,
) -> c_int {
    let esdp = crate::erl_process::sched_data_key::erts_get_scheduler_data_ref();
    let immediate = immediate_inet_receiver(esdp, prt, Some(to));
    driver_deliver_message(prt, Some(to), need, esdp, immediate, build)
}

/// Deliver received data: the term that `wrap` builds, in `words` heap words, around `buf` as a
/// binary. It references `bin`, where `buf` starts at the given offset, or is a copy without
/// one. Beyond erts (docs/runtime/immediate-port-calls.md): the driver knows the shape of the
/// message, so there is no list of instructions to check and to interpret.
#[inline]
pub(crate) fn driver_deliver_inet_data(
    prt: Option<Port>,
    to: Option<crate::Pid>,
    buf: &[u8],
    bin: Option<(&crate::inet_drv::raw::DrvBinary, usize)>,
    words: usize,
    wrap: impl Fn(&mut arinsal_term::TermBuilder<'_, HeapFactory>, Term) -> Term,
) -> c_int {
    let esdp = crate::erl_process::sched_data_key::erts_get_scheduler_data_ref();
    let immediate = immediate_inet_receiver(esdp, prt, to);
    let size = buf.len();
    let need = words + binary_need(size);
    driver_deliver_message(prt, to, need, esdp, immediate, |heap| {
        let data = match bin {
            Some((bin, offset)) => raw::driver_binary(heap, bin.as_ptr(), offset, size, esdp),
            None => raw::buffer_binary(heap, buf.as_ptr(), size, esdp),
        };
        Some(wrap(&mut arinsal_term::TermBuilder::new(heap), data))
    })
}

fn driver_deliver_message(
    prt: Option<Port>,
    to: Option<crate::Pid>,
    need: usize,
    esdp: Option<&crate::ErtsSchedulerData>,
    immediate: Option<crate::ProcPtr>,
    mut build: impl FnMut(&mut HeapFactory) -> Option<Term>,
) -> c_int {
    let trace_send =
        prt.is_some_and(|prt| crate::trace::is_port_handle_traced_fl(&prt, crate::trace::SEND));
    let from = prt.map_or(Term::atom(arinsal_term::atoms::UNDEFINED), |prt| prt.id());
    if !trace_send
        && let Some(receiver) = immediate
        && let Some(result) =
            crate::erl_message::deliver_immediate_inet(&receiver, from, need, &mut build)
    {
        return result;
    }

    // `scheduler = erts_get_scheduler_id() != 0`, from the `esdp` read above.
    let scheduler = esdp.is_some_and(|esdp| !esdp.sched_type.is_dirty());
    let mut refc = None;
    let Some(rp) = to.and_then(|to| super::erts_port_receiver(scheduler, to, &mut refc)) else {
        if let Some(prt) = prt
            && let Some(to) = to
            && trace_send
            && crate::trace::is_port_tracer_ref_enabled_send(&prt)
        {
            std::hint::cold_path();
            // A temporary heap for the message that send tracing reports.
            let atype = arinsal_alloc::typed::ErtsAlcType::DRIVER;
            let mut block = arinsal_alloc::typed::AllocBlock::new(atype, need);
            let mut factory = HeapFactory::tmp_init(block.as_mut_ptr(), need, atype);
            let Some(term) = build(&mut factory) else {
                factory.erts_factory_undo();
                return -1;
            };
            super::trace_port_send(prt, to, term, false);
            // `erts_factory_trim_and_close` (a FACTORY_TMP close is its undo), then
            // `erts_free(ERTS_ALC_T_DRIVER, factory.hp_start)` as `block` drops.
            factory.erts_factory_close();
        }
        return 0;
    };
    let receiver: &crate::ProcRef = &rp;
    // Send tracing forces a heap fragment (no receiver) so that the main lock of the process
    // is not held while tracing.
    let mut rp_locks = 0;
    let Some((mp, mess, hp)) = crate::erl_message::Message::erts_factory_message_create(
        (!trace_send).then_some(receiver),
        &mut rp_locks,
        need,
        build,
    ) else {
        return -1;
    };
    if let Some(prt) = prt
        && let Some(to) = to
        && trace_send
    {
        std::hint::cold_path();
        super::trace_port_send(prt, to, mess, true);
    }
    crate::erts_queue_message(receiver, rp_locks, mp, mess, from, None);
    drop(hp);
    1
}

fn immediate_inet_receiver(
    esdp: Option<&crate::ErtsSchedulerData>,
    port: Option<Port>,
    to: Option<crate::Pid>,
) -> Option<crate::ProcPtr> {
    let (esdp, port, to) = (esdp?, port?, to?);
    if esdp.current_port.get() != port.as_ptr().cast_const() {
        std::hint::cold_path();
        return None;
    }
    let receiver = esdp.current_process()?;
    (receiver.self_pid() == Some(to)).then_some(receiver)
}

/// The check pass of driver_deliver_term: the heap words the term needs. `None` is
/// `ERTS_DDT_FAIL`.
// Port of erts/emulator/beam/io.c:5683-5885 (driver_deliver_term, check pass), OTP-29.1.1.
fn check<'a>(spec: &'a [usize], b2t: &mut B2tStates<'a>) -> Option<usize> {
    let mut need = 0usize;
    let mut depth = 0usize;
    let mut at = 0;
    while at < spec.len() {
        let tag = spec[at];
        at += 1;
        // ERTS_DDT_CHK_ENOUGH_ARGS
        let args = |n: usize| (spec.len() - at >= n).then(|| &spec[at..at + n]);
        let used = match tag {
            NIL => 0,
            ATOM => {
                termspec::atom(args(1)?[0])?;
                1
            }
            INT => {
                need += small_need(args(1)?[0] as isize as i64);
                1
            }
            UINT => {
                let value = args(1)?[0] as u64;
                need += i64::try_from(value).map_or(BIG_UINT_HEAP_SIZE, small_need);
                1
            }
            INT64 => {
                need += small_need(termspec::arg_i64(args(1)?[0])?);
                1
            }
            UINT64 => {
                let value = termspec::arg_u64(args(1)?[0])?;
                need += i64::try_from(value).map_or(BIG_UINT_HEAP_SIZE, small_need);
                1
            }
            PORT => {
                termspec::port_id(args(1)?[0])?;
                1
            }
            BINARY => {
                let [bin, size, offset] = *args(3)? else {
                    return None;
                };
                // "No binary or outside the binary".
                let orig = termspec::arg_binary_size(bin)?;
                if size.checked_add(offset)? > orig {
                    return None;
                }
                need += binary_need(size);
                3
            }
            BUF2BINARY => {
                let [buf, size] = *args(2)? else { return None };
                if buf == 0 && size > 0 {
                    return None;
                }
                need += binary_need(size);
                2
            }
            STRING | STRING_CONS => {
                let [buf, len] = *args(2)? else { return None };
                if buf == 0 || (len as i32) < 0 {
                    return None;
                }
                need += len * 2;
                if tag == STRING_CONS {
                    if depth < 1 {
                        return None;
                    }
                    depth -= 1;
                }
                2
            }
            LIST => {
                let count = args(1)?[0];
                if (count as i32) <= 0 {
                    return None;
                }
                depth = depth.checked_sub(count)?;
                need += (count - 1) * 2;
                1
            }
            TUPLE => {
                let count = args(1)?[0];
                if (count as i32) < 0 {
                    return None;
                }
                depth = depth.checked_sub(count)?;
                need += count + 1;
                1
            }
            PID => {
                termspec::pid(args(1)?[0])?;
                1
            }
            FLOAT => {
                args(1)?;
                need += FLOAT_SIZE_OBJECT;
                1
            }
            EXT2TERM => {
                let [ptr, size] = *args(2)? else { return None };
                if ptr == 0 || (size as isize) <= 0 {
                    return None;
                }
                let (state, words) = ErtsBinary2TermState::prepare(termspec::arg_bytes(ptr, size))?;
                b2t.push(state);
                need += words;
                2
            }
            MAP => {
                let keys = args(1)?[0];
                if (keys as i32) < 0 {
                    return None;
                }
                depth = depth.checked_sub(keys.checked_mul(2)?)?;
                need += if keys == 0 {
                    0
                } else if keys > MAP_SMALL_MAP_LIMIT {
                    // HASHMAP_ESTIMATED_HEAP_SIZE (erl_map.h).
                    3 * keys + 8 * keys / 10
                } else {
                    MAP_HEADER_FLATMAP_SZ + 1 + 2 * keys
                };
                1
            }
            _ => return None,
        };
        at += used;
        depth += 1;
    }
    (depth == 1).then_some(need)
}

/// A driver binary part as a binary term (deliver_vec_message, driver_deliver_term
/// `ERL_DRV_BINARY`): on the heap up to `ERL_ONHEAP_BINARY_LIMIT`, else a BinRef to the
/// driver's Binary (`driver_binary_inc_refc`, "caller will free binary") or, without one,
/// a new Binary holding a copy.
pub(super) fn part_term(heap: &mut (impl HeapAlloc + ?Sized), part: &VecPart<'_>) -> Term {
    let bytes = part.bytes;
    if bytes.len() > ERL_ONHEAP_BINARY_LIMIT
        && let Some(view) = part.binary()
    {
        let owner = OwnedBinaryRef::retain(view);
        return TermBuilder::new(heap).wrap_refc_bitstring(
            owner,
            bytes.as_ptr(),
            0,
            bytes.len() * 8,
        );
    }
    TermBuilder::new(heap).new_binary_from_data(bytes)
}
