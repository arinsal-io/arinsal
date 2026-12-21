//! Raw output stores for the iolist copy pass.
// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy), OTP-29.1.1.

use super::*;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::raw::{copy_binary_to_buffer, copy_binary_to_buffer_raw};

/// Append bits to a binary result at the next write position.
#[inline]
pub(crate) fn copy_bits(
    target: &mut [u8],
    target_bit: usize,
    source: &[u8],
    source_bit: usize,
    bits: usize,
) {
    assert!(
        target_bit
            .checked_add(bits)
            .is_some_and(|end| end.div_ceil(8) <= target.len())
    );
    // SAFETY: the target has sufficient space, the prefix is initialized, and the borrows
    // guarantee disjoint ranges.
    unsafe { copy_binary_to_buffer(target.as_mut_ptr(), target_bit, source, source_bit, bits) };
}

/// `is_bitstring` and `ERTS_GET_BITSTRING` while walking the process's input iolist.
// Port of erts/emulator/beam/erl_iolist.c:176-180 and :213-217, OTP-29.1.1.
#[inline(always)]
pub(super) fn get_bitstring(obj: Term) -> Option<(*const u8, usize, usize)> {
    // SAFETY: obj is a live Erlang argument or one of its list cells' terms. Volatile
    // bitstrings are private to the process running this BIF.
    unsafe { arinsal_term::raw::get_bitstring(obj) }
}

/// Copy `n < 32` bytes between disjoint ranges with at most two overlapping stores per width
/// instead of a variable-length library call.
///
/// # Safety
/// `source[..n]` is readable and `destination[..n]` writable, and the ranges are disjoint.
// Speed deviation from erts/emulator/beam/erl_bits.h (copy_binary_to_buffer), which calls
// sys_memcpy for every byte-aligned leaf.
#[inline(always)]
unsafe fn short_copy(destination: *mut u8, source: *const u8, n: usize) {
    debug_assert!(n < 32);
    // SAFETY: each branch reads and writes a head and a tail of width `w <= n` inside both
    // ranges; unaligned accesses use the unaligned primitives.
    unsafe {
        macro_rules! two {
            ($t:ty, $w:expr) => {{
                let head = source.cast::<$t>().read_unaligned();
                let tail = source.add(n - $w).cast::<$t>().read_unaligned();
                destination.cast::<$t>().write_unaligned(head);
                destination.add(n - $w).cast::<$t>().write_unaligned(tail);
            }};
        }
        if n >= 16 {
            two!(u128, 16)
        } else if n >= 8 {
            two!(u64, 8)
        } else if n >= 4 {
            two!(u32, 4)
        } else if n >= 2 {
            two!(u16, 2)
        } else if n == 1 {
            destination.write(source.read());
        }
    }
}

/// Copy a whole-byte leaf below one copy quantum into the stage range `out` of its exact size.
#[inline(always)]
pub(super) fn stage_leaf(out: &mut [std::mem::MaybeUninit<u8>], source: *const u8, start: usize) {
    let destination = out.as_mut_ptr().cast::<u8>();
    // SAFETY: `source` and `start` come from `get_bitstring` of a live leaf of `out.len()`
    // bytes; `out` is the exclusively borrowed call-local stage, disjoint from every term. An
    // unaligned source starts on a byte boundary of the destination and covers whole bytes, so
    // the bit copy writes no partial destination byte.
    unsafe {
        if start.is_multiple_of(8) {
            short_copy(destination, source.add(start / 8), out.len());
        } else {
            copy_binary_to_buffer_raw(destination, 0, source, start, out.len() * 8);
        }
    }
}

/// Copy the initialized stage into the result payload at `to_base`.
pub(super) fn publish_stage(to_base: usize, staged: &[std::mem::MaybeUninit<u8>]) {
    // SAFETY: `to_base` is the payload of the result just allocated for exactly the validated
    // size, which equals the staged length; the stage is call-local and initialized up to
    // `staged.len()`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            staged.as_ptr().cast::<u8>(),
            to_base as *mut u8,
            staged.len(),
        )
    };
}

/// `generic_iolist_copy(copy_state, VecThreshold, Unit, 0, 1)`.
#[inline(always)]
pub(super) fn generic_iolist_copy<const UNIT: usize>(
    copy: &mut CopyState,
    p: &mut crate::CP<'_>,
    threshold: usize,
) -> IolistAction {
    if copy.iolist.reds_left <= 0 {
        return IolistAction::Yield;
    }
    let init = YIELDS_PER_RED * copy.iolist.reds_left;
    let start = copy.iolist.obj;
    let mut default = [const { std::mem::MaybeUninit::uninit() }; 16];
    let mut estack = ErtsEStack::new(&mut default);
    // Port of erts/emulator/beam/erl_iolist.c:454 (generic_iolist_copy), OTP-29.1.1.
    estack.change_allocator(ErtsAlcType::SAVED_ESTACK);
    estack.restore(&mut copy.iolist.estack);
    let (stopped, yield_count) = copy_pass::<UNIT>(copy, p, threshold, init, start, &mut estack);
    let CopyState {
        iolist,
        vec,
        to_base,
        to_offset,
        ..
    } = copy;
    // Port of erts/emulator/beam/erl_iolist.c:623-646 (L_yield), OTP-29.1.1.
    // The sizing pass validated the remainder, so a flat copy with no bytes left is done.
    if let Some(obj) = stopped
        && (threshold < NO_VEC || *to_offset != iolist.size)
    {
        iolist.yield_pass(p, obj);
        estack.save(&mut iolist.estack);
        return IolistAction::Yield;
    }
    if threshold < NO_VEC {
        vec_enqueue(vec, *to_base, *to_offset, p, Term::NIL);
    }
    iolist.finish_reds(p, init, yield_count);
    IolistAction::Ok
}

/// `generic_iolist_copy`'s direct pass over the destination pointer.
#[inline(always)]
fn copy_pass<const UNIT: usize>(
    copy: &mut CopyState,
    p: &mut crate::CP<'_>,
    threshold: usize,
    init: i32,
    start: Term,
    estack: &mut ErtsEStack<'_, Term, 16>,
) -> (Option<Term>, i32) {
    let CopyState {
        vec,
        from,
        to_base,
        to_offset,
        ..
    } = copy;
    let mut yield_count = init;
    let mut obj = start;
    let mut resume = true;
    let mut offset = *to_offset;
    let base = *to_base as *mut u8;
    let stopped = 'pass: loop {
        if !resume {
            if estack.is_empty() {
                break None;
            }
            obj = estack.pop();
        }
        resume = false;
        while let Some(cons) = Cons::list_val(obj) {
            yield_count -= 1;
            if yield_count <= 0 {
                break 'pass Some(obj);
            }
            let (head, tail) = cons.pair();
            obj = head;
            if let Some(byte) = as_byte(obj) {
                store_byte::<UNIT>(base, offset, byte);
                offset += 8;
                obj = tail;
                // A run of byte heads when the next head is a byte too, stopping before the
                // visit that exhausts the credit; that visit is the per-cell code above.
                if let Some(next) = Cons::list_val(obj)
                    && arinsal_term::raw::is_byte(next.head())
                {
                    let limit = (yield_count - 1) as usize;
                    yield_count -= copy_byte_run::<UNIT>(&mut obj, limit, base, &mut offset) as i32;
                }
                continue;
            } else if let Some(source @ (_, source_offset, size)) = get_bitstring(obj) {
                if should_copy::<UNIT>(threshold, source_offset, size) {
                    if copy_bitstring(from, base, &mut offset, source, &mut yield_count) {
                        estack.push(tail);
                        break 'pass Some(obj);
                    }
                } else {
                    vec_enqueue(vec, *to_base, offset, p, obj);
                }
            } else if Cons::list_val(obj).is_some() {
                estack.push(tail);
                continue;
            }
            obj = tail;
        }
        yield_count -= 1;
        if yield_count <= 0 {
            break 'pass Some(obj);
        } else if let Some(source @ (_, source_offset, size)) = get_bitstring(obj) {
            if should_copy::<UNIT>(threshold, source_offset, size) {
                if copy_bitstring(from, base, &mut offset, source, &mut yield_count) {
                    break 'pass Some(obj);
                }
            } else {
                vec_enqueue(vec, *to_base, offset, p, obj);
            }
        }
    };
    *to_offset = offset;
    (stopped, yield_count)
}

/// Store one byte at bit `offset` of the reserved output.
// Port of erts/emulator/beam/erl_iolist.c:481-492 (generic_iolist_copy), OTP-29.1.1.
#[inline(always)]
fn store_byte<const UNIT: usize>(base: *mut u8, offset: usize, byte: u8) {
    let byte_offset = offset / 8;
    let shift = if UNIT == 8 { 0 } else { offset % 8 };
    if shift == 0 {
        // SAFETY: generic_iolist_size reserved this exact output extent; `offset` advances
        // only after this byte is stored.
        unsafe { base.add(byte_offset).write(byte) };
    } else {
        // SAFETY: generic_iolist_size reserved the extent, and a byte-aligned iolist element
        // in a non-byte unit spans these two adjacent bytes.
        unsafe {
            let current = base.add(byte_offset);
            let leading_bits = current.read();
            current.write((byte >> shift) | ((leading_bits >> (8 - shift)) << (8 - shift)));
            current.add(1).write(byte << (8 - shift));
        }
    }
}

/// Copy a run of at most `limit` byte-headed cells from `*obj`; returns the cells consumed.
// Speed deviation from erts/emulator/beam/erl_iolist.c (generic_iolist_copy): the visit credit
// is checked once per run; the validated size bounds the stores.
#[inline(always)]
fn copy_byte_run<const UNIT: usize>(
    obj: &mut Term,
    limit: usize,
    base: *mut u8,
    offset: &mut usize,
) -> usize {
    let mut cur = *obj;
    let mut n = 0;
    while n < limit {
        let Some(cell) = Cons::list_val(cur) else {
            break;
        };
        let (head, tail) = cell.pair();
        let Some(byte) = as_byte(head) else {
            break;
        };
        store_byte::<UNIT>(base, *offset + 8 * n, byte);
        n += 1;
        cur = tail;
    }
    *obj = cur;
    *offset += 8 * n;
    n
}

// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy_vec_enqueue), OTP-29.1.1.
fn vec_enqueue(vec: &mut Vec2, to_base: usize, to_offset: usize, p: &mut crate::CP<'_>, obj: Term) {
    if vec.vec_start < to_offset {
        // SAFETY: the BinRef owns the common copy buffer, and the walk has initialized the
        // pending interval before publishing it as a vector element.
        let sub = unsafe {
            arinsal_term::raw::iolist_iovec_sub_bits(
                &mut ProcessHeapHandle(p.heap_mut()),
                vec.bin_ref,
                to_base,
                vec.vec_start,
                to_offset - vec.vec_start,
            )
        };
        vec.vec_start = to_offset;
        vec_enqueue(vec, to_base, to_offset, p, sub);
    }
    if obj != Term::NIL {
        vec.vec_tail
            .push(&mut ProcessHeapHandle(p.heap_mut()), obj, 0)
            .expect("HAlloc");
    }
}

/// `generic_iolist_copy_bitstring`: whether the leaf was copied only in part.
// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy_bitstring), OTP-29.1.1.
#[inline(always)]
fn copy_bitstring(
    from: &mut PartialLeaf,
    base: *mut u8,
    to_offset: &mut usize,
    (source, source_offset, source_size): (*const u8, usize, usize),
    yield_count: &mut i32,
) -> bool {
    let (source, offset, size) = if from.base == 0 {
        (source, source_offset, source_size)
    } else {
        let address = std::mem::take(&mut from.base);
        (address as *const u8, from.offset, from.size)
    };
    let copy_limit = (*yield_count as usize + 1) * COPY_BITS_PER_YIELD;
    let copy_size = size.min(copy_limit);
    // SAFETY: sizing reserved this range. The walk writes the output sequentially, and the
    // leaf and newly allocated output are disjoint. The saved source remains live across traps.
    unsafe {
        if (*to_offset | offset | copy_size).is_multiple_of(8) && copy_size < COPY_BITS_PER_YIELD {
            short_copy(
                base.add(*to_offset / 8),
                source.add(offset / 8),
                copy_size / 8,
            );
        } else {
            copy_binary_to_buffer_raw(base, *to_offset, source, offset, copy_size);
        }
    }
    *to_offset += copy_size;
    if copy_size < size {
        *from = PartialLeaf {
            base: source as usize,
            offset: offset + copy_size,
            size: size - copy_size,
        };
        *yield_count = 0;
        return true;
    }
    *yield_count -= (copy_size / COPY_BITS_PER_YIELD) as i32;
    false
}
