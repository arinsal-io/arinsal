//! Raw output stores for the iolist copy pass.
// Port of erts/emulator/beam/erl_iolist.c (generic_iolist_copy), OTP-29.1.1.

use super::*;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::raw::{copy_binary_to_buffer, copy_binary_to_buffer_raw, erts_get_bitstring};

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
pub(super) fn get_bitstring(obj: Term, start: &mut usize, size: &mut usize) -> bool {
    // SAFETY: obj is a live Erlang argument or one of its list cells' terms. Volatile
    // bitstrings are private to the process running this BIF.
    unsafe { arinsal_term::raw::get_bitstring(obj, start, size) }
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
    match stopped {
        None => {
            if threshold < NO_VEC {
                vec_enqueue(vec, *to_base, *to_offset, p, Term::NIL);
            }
            iolist.finish_reds(p, init, yield_count);
            IolistAction::Ok
        }
        Some(obj) => {
            iolist.yield_pass(p, obj);
            estack.save(&mut iolist.estack);
            IolistAction::Yield
        }
    }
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
                let byte_offset = offset / 8;
                let shift = if UNIT == 8 { 0 } else { offset % 8 };
                if shift == 0 {
                    // SAFETY: generic_iolist_size reserved this exact output extent; `offset`
                    // advances only after this byte is stored.
                    unsafe { base.add(byte_offset).write(byte) };
                } else {
                    // SAFETY: generic_iolist_size reserved the extent, and a byte-aligned
                    // iolist element in a non-byte unit spans these two adjacent bytes.
                    unsafe {
                        let current = base.add(byte_offset);
                        let leading_bits = current.read();
                        current.write(
                            (byte >> shift) | ((leading_bits >> (8 - shift)) << (8 - shift)),
                        );
                        current.add(1).write(byte << (8 - shift));
                    }
                }
                offset += 8;
                obj = tail;
                continue;
            } else if let Some(source @ (_, source_offset, size)) = erts_get_bitstring(obj) {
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
        } else if let Some(source @ (_, source_offset, size)) = erts_get_bitstring(obj) {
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
    unsafe { copy_binary_to_buffer_raw(base, *to_offset, source, offset, copy_size) };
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
