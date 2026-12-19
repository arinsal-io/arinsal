//! The term of a driver term specification (`erl_drv_output_term`, `erl_drv_send_term`).
//!
//! Port of erts/emulator/beam/io.c (driver_deliver_term, deliver_vec_message), OTP-29.1.1:
//! a check pass that validates the specification and counts the heap words, then a build
//! pass onto the message heap. `ERL_DRV_BINARY` above `ERL_ONHEAP_BINARY_LIMIT` references
//! the driver's own Binary.

use crate::drv::{ERL_ONHEAP_BINARY_LIMIT, VecPart, layout, termspec};
use crate::natives::external_dec::ErtsBinary2TermState;
use arinsal_alloc::raw::OwnedBinaryRef;
use arinsal_term::{HeapAlloc, HeapFactory, Term, TermBuilder, heap_bits_size};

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

/// A checked `ErlDrvTermData` stream and the state prepared for its EXT2TERM operands.
pub(super) struct CheckedSpec<'a, 'b> {
    words: &'a [usize],
    b2t: &'b mut B2tStates<'a>,
    pub(super) need: usize,
}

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

/// The check pass of driver_deliver_term. `None` is `ERTS_DDT_FAIL`.
// Port of erts/emulator/beam/io.c (driver_deliver_term, check pass), OTP-29.1.1.
pub(super) fn check<'a, 'b>(
    spec: &'a [usize],
    b2t: &'b mut B2tStates<'a>,
) -> Option<CheckedSpec<'a, 'b>> {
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
    (depth == 1).then_some(CheckedSpec {
        words: spec,
        b2t,
        need,
    })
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

impl CheckedSpec<'_, '_> {
    /// Interpret the checked specification on the receiver's factory cursor.
    // Port of erts/emulator/beam/io.c:5914-6153 (driver_deliver_term), OTP-29.1.1.
    pub(super) fn build(&mut self, heap: &mut HeapFactory) -> Option<Term> {
        raw::build(self, heap)
    }
}
