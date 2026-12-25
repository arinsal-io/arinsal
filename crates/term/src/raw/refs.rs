//! Construction of local references.
//!
//! Port of erts/emulator/beam/erl_term.h (`write_ref_thing`) and erl_bif_unique.c
//! (`erts_make_ref_in_buffer`), OTP-29.1.1.

use super::store_at;
use crate::{HeapAlloc, ProcessHeap, Term};
use std::mem::MaybeUninit;

/// Allocate an ordinary local reference before invoking the callback that returns its numbers.
// Port of erts/emulator/beam/erl_bif_unique.c (`make_ref_0`), OTP-29.1.1.
pub fn local_ref_with_ids(
    heap: &mut (impl HeapAlloc + ?Sized),
    ids: impl FnOnce() -> [u32; 3],
) -> Option<Term> {
    let ptr = heap.alloc_with_extra(3, 0)?;
    Some(write_local_ref(ptr, ids()))
}

/// Process-heap `HAlloc` and fragment fallback, followed by the scheduler reference operation.
// Port of erts/emulator/beam/erl_bif_unique.c (`make_ref_0`), OTP-29.1.1.
pub fn local_ref_with_process_heap(
    heap: &mut ProcessHeap,
    ids: impl FnOnce(&ProcessHeap) -> [u32; 3],
) -> Term {
    let ptr = heap.alloc_halloc(3);
    write_local_ref(ptr, ids(heap))
}

/// Write an ordinary or PID reference into a caller-reserved heap object.
// Port of erts/emulator/beam/erl_term.h (`write_ref_thing`, `write_pid_ref_thing`), OTP-29.1.1.
pub(crate) fn write_ref_thing(ptr: *mut u64, ids: [u32; 3], pid_data: Option<u64>) {
    store_at(
        ptr,
        if pid_data.is_some() {
            crate::PID_REF_THING_HEADER
        } else {
            crate::REF_THING_HEADER
        },
    );
    store_at(ptr.wrapping_add(1), ((ids[0] as u64) << 32) | 0xffff_ffff);
    store_at(ptr.wrapping_add(2), ((ids[2] as u64) << 32) | ids[1] as u64);
    if let Some(pid_data) = pid_data {
        store_at(ptr.wrapping_add(3), pid_data);
    }
}

#[inline]
fn write_local_ref(ptr: *mut u64, ids: [u32; 3]) -> Term {
    // Port of erts/emulator/beam/erl_term.h (`write_ref_thing`), OTP-29.1.1.
    store_at(ptr, crate::REF_THING_HEADER);
    store_at(ptr.wrapping_add(1), ((ids[0] as u64) << 32) | 0xffff_ffff);
    store_at(ptr.wrapping_add(2), ((ids[2] as u64) << 32) | ids[1] as u64);
    Term::from_ptr(ptr, 2)
}

/// Words in an `ErtsORefThing` on the supported 64-bit targets.
// Port of erts/emulator/beam/erl_term.h (ERTS_REF_THING_SIZE), OTP-29.1.1.
pub const ERTS_REF_THING_SIZE: usize = 3;

/// Create an ordinary reference in the caller's stack buffer.
// Port of erts/emulator/beam/erl_bif_unique.c (erts_make_ref_in_buffer), OTP-29.1.1.
pub fn erts_make_ref_in_buffer(buffer: &mut [MaybeUninit<u64>; ERTS_REF_THING_SIZE]) -> Term {
    let mut numbers = [0; 3];
    arinsal_erts_process::unique::erts_make_ref_in_array(&mut numbers);
    write_local_ref(buffer.as_mut_ptr().cast(), numbers)
}
