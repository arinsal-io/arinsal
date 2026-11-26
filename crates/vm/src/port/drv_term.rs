//! The term of a driver term specification (`erl_drv_output_term`, `erl_drv_send_term`).
//!
//! Port of erts/emulator/beam/io.c (driver_deliver_term, deliver_vec_message), OTP-29.1.1:
//! a check pass that validates the specification and counts the heap words, then a build
//! pass onto the message heap. `ERL_DRV_BINARY` above `ERL_ONHEAP_BINARY_LIMIT` references
//! the driver's own Binary.

use arinsal_alloc::raw::OwnedBinaryRef;
use arinsal_drv::{ERL_ONHEAP_BINARY_LIMIT, VecPart, layout, termspec};
use arinsal_etf::OwnedTerm;
use arinsal_term::{
    ProcessHeap, Term, TermBuilder, TermError, exact_eq, from_owned, global_atoms, heap_bits_size,
};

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

/// A checked specification: the heap words and the decoded `ERL_DRV_EXT2TERM` terms
/// (`erts_binary2term_prepare` runs in the check pass).
pub(super) struct Checked {
    pub(super) need: usize,
    ext: Vec<OwnedTerm>,
}

fn small_need(value: i64) -> usize {
    if Term::small(value).is_some() {
        0
    } else {
        BIG_UINT_HEAP_SIZE
    }
}

fn binary_need(size: usize) -> usize {
    if size <= ERL_ONHEAP_BINARY_LIMIT {
        heap_bits_size(size * 8)
    } else {
        ERL_REFC_BITS_SIZE
    }
}

/// The check pass of driver_deliver_term: `None` is `ERTS_DDT_FAIL`.
pub(super) fn check(spec: &[usize]) -> Option<Checked> {
    let mut need = 0usize;
    let mut depth = 0isize;
    let mut ext = Vec::new();
    let mut at = 0;
    while at < spec.len() {
        let tag = spec[at];
        at += 1;
        // ERTS_DDT_CHK_ENOUGH_ARGS
        let args = |n: usize| (spec.len() - at >= n).then(|| &spec[at..at + n]);
        let used = match tag {
            NIL => 0,
            ATOM => {
                termspec::atom_name(args(1)?[0])?;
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
                let count = args(1)?[0] as i32;
                if count <= 0 {
                    return None;
                }
                need += (count as usize - 1) * 2;
                depth -= count as isize;
                if depth < 0 {
                    return None;
                }
                1
            }
            TUPLE => {
                let count = args(1)?[0] as i32;
                if count < 0 {
                    return None;
                }
                need += count as usize + 1;
                depth -= count as isize;
                if depth < 0 {
                    return None;
                }
                1
            }
            PID => {
                termspec::pid_data(args(1)?[0])?;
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
                // erts_binary2term_prepare: invalid data fails the specification.
                ext.push(arinsal_etf::decode(termspec::arg_bytes(ptr, size)).ok()?);
                2
            }
            MAP => {
                let count = args(1)?[0] as i32;
                if count < 0 {
                    return None;
                }
                need += MAP_HEADER_FLATMAP_SZ + 1 + 2 * count as usize;
                depth -= 2 * count as isize;
                if depth < 0 {
                    return None;
                }
                1
            }
            _ => return None,
        };
        at += used;
        depth += 1;
    }
    (depth == 1).then_some(Checked { need, ext })
}

/// A driver binary part as a binary term (deliver_vec_message, driver_deliver_term
/// `ERL_DRV_BINARY`): on the heap up to `ERL_ONHEAP_BINARY_LIMIT`, else a BinRef to the
/// driver's Binary (`driver_binary_inc_refc`, "caller will free binary") or, without one,
/// a new Binary holding a copy.
pub(super) fn part_term(heap: &mut ProcessHeap, part: &VecPart<'_>) -> Result<Term, TermError> {
    let bytes = part.bytes;
    if bytes.len() > ERL_ONHEAP_BINARY_LIMIT
        && let Some(view) = part.binary()
    {
        let owner = OwnedBinaryRef::clone_from_view(view).ok_or(TermError::BadArg)?;
        return Ok(TermBuilder::new(heap).wrap_refc_bitstring(
            owner,
            bytes.as_ptr(),
            0,
            bytes.len() * 8,
        ));
    }
    TermBuilder::new(heap).binary(bytes)
}

fn int_list(heap: &mut ProcessHeap, bytes: &[u8], tail: Term) -> Term {
    let mut list = tail;
    for byte in bytes.iter().rev() {
        list = TermBuilder::new(heap).cons(Term::small(i64::from(*byte)).unwrap(), list);
    }
    list
}

fn atom(word: usize) -> Result<Term, TermError> {
    let name = termspec::atom_name(word).ok_or(TermError::BadArg)?;
    let index = global_atoms()
        .intern(&name)
        .map_err(|_| TermError::SystemLimit)?;
    Ok(Term::atom(index))
}

/// The build pass of driver_deliver_term over a checked specification. An error is the
/// `ERTS_DDT_FAIL` of the build pass (a map with a duplicate key); dropping `heap` then
/// releases what was built (`erts_factory_undo`).
pub(super) fn build(
    spec: &[usize],
    checked: Checked,
    heap: &mut ProcessHeap,
) -> Result<Term, TermError> {
    let mut stack: Vec<Term> = Vec::new();
    let mut ext = checked.ext.into_iter();
    let mut at = 0;
    while at < spec.len() {
        let tag = spec[at];
        at += 1;
        let arg = |n: usize| spec[at + n];
        let (term, used) = match tag {
            NIL => (Term::NIL, 0),
            ATOM => (atom(arg(0))?, 1),
            INT => (
                TermBuilder::new(heap).int_from_i64(arg(0) as isize as i64),
                1,
            ),
            UINT => (TermBuilder::new(heap).int_from_u64(arg(0) as u64), 1),
            INT64 => {
                let value = termspec::arg_i64(arg(0)).ok_or(TermError::BadArg)?;
                (TermBuilder::new(heap).int_from_i64(value), 1)
            }
            UINT64 => {
                let value = termspec::arg_u64(arg(0)).ok_or(TermError::BadArg)?;
                (TermBuilder::new(heap).int_from_u64(value), 1)
            }
            PORT => {
                let id = termspec::port_id(arg(0)).ok_or(TermError::BadArg)?;
                (Term::port(id).ok_or(TermError::BadArg)?, 1)
            }
            PID => {
                let data = termspec::pid_data(arg(0)).ok_or(TermError::BadArg)?;
                (Term::pid_from_data(data), 1)
            }
            BINARY => {
                let part = termspec::arg_binary_part(arg(0), arg(2), arg(1));
                (part_term(heap, &part)?, 3)
            }
            BUF2BINARY => {
                let bytes = termspec::arg_bytes(arg(0), arg(1));
                (TermBuilder::new(heap).binary(bytes)?, 2)
            }
            STRING => {
                let bytes = termspec::arg_bytes(arg(0), arg(1));
                (int_list(heap, bytes, Term::NIL), 2)
            }
            STRING_CONS => {
                let tail = stack.pop().ok_or(TermError::BadArg)?;
                let bytes = termspec::arg_bytes(arg(0), arg(1));
                (int_list(heap, bytes, tail), 2)
            }
            LIST => {
                let count = arg(0);
                let mut list = stack.pop().ok_or(TermError::BadArg)?;
                for head in stack.drain(stack.len() - (count - 1)..).rev() {
                    list = TermBuilder::new(heap).cons(head, list);
                }
                (list, 1)
            }
            TUPLE => {
                let start = stack.len() - arg(0);
                let tuple = TermBuilder::new(heap).tuple(&stack[start..])?;
                stack.truncate(start);
                (tuple, 1)
            }
            FLOAT => {
                let value = termspec::arg_f64(arg(0)).ok_or(TermError::BadArg)?;
                if !value.is_finite() {
                    return Err(TermError::BadArg);
                }
                (TermBuilder::new(heap).float(value), 1)
            }
            EXT2TERM => {
                let decoded = ext.next().ok_or(TermError::BadArg)?;
                (from_owned(&decoded, heap)?, 2)
            }
            MAP => {
                let start = stack.len() - 2 * arg(0);
                let pairs: Vec<(Term, Term)> = stack[start..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| (pair[0], pair[1]))
                    .collect();
                // erts_validate_and_sort_flatmap / erts_hashmap_from_array(reject_dupkeys).
                for (i, (key, _)) in pairs.iter().enumerate() {
                    if pairs[..i].iter().any(|(seen, _)| exact_eq(*seen, *key)) {
                        return Err(TermError::BadArg);
                    }
                }
                let map = TermBuilder::new(heap).flatmap_from_pairs(&pairs)?;
                stack.truncate(start);
                (map, 1)
            }
            _ => return Err(TermError::BadArg),
        };
        at += used;
        stack.push(term);
    }
    stack.pop().ok_or(TermError::BadArg)
}
