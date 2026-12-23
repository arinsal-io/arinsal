//! The process-table slot scan and the erts_alloc'd arrays of one list BIF invocation.
// Port of erts/emulator/beam/erl_ptab.c (erts_ptab_processes_next, ptab_list_bif_engine
// pid/chunk arrays), OTP-29.1.1.

use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free, erts_realloc,
};
use std::ptr::NonNull;

/// Visit at most `max` occupied `erts_proc` slots, at least one, under a single thread-progress
/// delay. Returns the slot after the last one inspected.
// Port of erts/emulator/beam/erl_ptab.c:1515 (erts_ptab_processes_next), OTP-29.1.1.
#[inline(never)]
pub(crate) fn proc_tab_with_slot_range_inner(
    first: u32,
    limit: u32,
    max: Option<usize>,
    f: &mut impl FnMut(&crate::ProcRef),
) -> u32 {
    use arinsal_thr_progress::{LookupScope, erts_thr_progress_unmanaged_delay};
    use std::sync::atomic::Ordering;

    let delay = erts_thr_progress_unmanaged_delay();
    let ptab = crate::erl_process::erts_proc();
    let invalid = ptab.r.o.invalid_element();
    let tab = ptab.r.o.tab();
    let limit = limit.min(ptab.r.o.max());
    let max = max.unwrap_or(usize::MAX);
    debug_assert!(max > 0);
    let first = first.min(limit);
    let slots = &tab[first as usize..limit as usize];
    let mut visited = 0;
    let mut pix = limit;
    // Most slots are empty: four cache lines of them are passed with one branch. A turn for one
    // line would be so short that its speed depended on where the linker puts it. An empty slot
    // has nothing to acquire.
    'scan: for (at, block) in slots.chunks(4 * 8).enumerate() {
        if let Some(block) = block.as_array::<32>() {
            let line = |at: usize| {
                block[8 * at..8 * at + 8]
                    .iter()
                    .fold(0, |any, slot| any | slot.load(Ordering::Relaxed).addr())
            };
            if line(0) | line(1) | line(2) | line(3) == 0 {
                continue;
            }
        }
        for (slot, i) in block.iter().zip(0..) {
            let raw = slot.load(Ordering::Acquire);
            // `el != invalid_element` of ptab_list_bif_engine / erts_ptab_processes_next.
            if !raw.is_null() && raw != invalid {
                let _lookup = LookupScope::enter();
                // SAFETY: the table holds the element reference through the delay, or
                // until the caller releases the write lock for a ptab list scan.
                unsafe { crate::ProcRef::with_borrowed(raw.cast(), &mut *f) };
                visited += 1;
                if visited == max {
                    pix = first + 32 * at as u32 + i + 1;
                    break 'scan;
                }
            }
        }
    }
    drop(delay);
    pix
}

/// An `erts_alloc`'d array of a list BIF invocation: `ptlbdp->pid`
/// (`ERTS_ALC_T_PTAB_LIST_PIDS`) or `ptlbdp->chunk` (`ERTS_ALC_T_PTAB_LIST_CNKI`). Its size
/// is fixed at allocation (`pid_sz`); only [`PtabListArray::shrink`] (`erts_realloc`) changes it.
pub(crate) struct PtabListArray<E: Copy> {
    ptr: NonNull<E>,
    len: usize,
    size: usize,
    alloc_type: ErtsAlcType,
}

// SAFETY: the array owns its block; `E` values are plain words.
unsafe impl<E: Copy + Send> Send for PtabListArray<E> {}
// SAFETY: `&self` gives only shared reads.
unsafe impl<E: Copy + Sync> Sync for PtabListArray<E> {}

impl<E: Copy> PtabListArray<E> {
    /// `erts_alloc(alloc_type, sizeof(E) * size)`, empty.
    pub(crate) fn new(alloc_type: ErtsAlcType, size: usize) -> Self {
        let bytes = size_of::<E>() * size;
        let ptr = erts_alloc_fnf(alloc_type, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(alloc_type, bytes))
            .cast();
        Self {
            ptr,
            len: 0,
            size,
            alloc_type,
        }
    }

    /// `erts_alloc(alloc_type, sizeof(E) * size)` with every entry `value`.
    pub(crate) fn filled(alloc_type: ErtsAlcType, size: usize, value: E) -> Self {
        let mut array = Self::new(alloc_type, size);
        for _ in 0..size {
            array.push(value);
        }
        array
    }

    /// `array[len++] = value`; `len < size` (erts: `ERTS_PTAB_LIST_ASSERT(pid_ix <= pid_sz)`).
    pub(crate) fn push(&mut self, value: E) {
        assert!(self.len < self.size, "ptab list array overflow");
        // SAFETY: `len < size` entries fit in the block.
        unsafe { self.ptr.as_ptr().add(self.len).write(value) };
        self.len += 1;
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn as_slice(&self) -> &[E] {
        // SAFETY: the first `len` entries are written.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [E] {
        // SAFETY: the first `len` entries are written; `&mut self` is exclusive.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }

    /// `pid_sz = len; erts_realloc(alloc_type, array, sizeof(E) * pid_sz)` after the entries
    /// above `len` are consumed.
    pub(crate) fn shrink(&mut self, len: usize) {
        debug_assert!(len <= self.len);
        let new = size_of::<E>() * len;
        self.ptr = erts_realloc(self.alloc_type, self.ptr.cast(), new).cast();
        self.len = len;
        self.size = len;
    }
}

impl<E: Copy> Drop for PtabListArray<E> {
    fn drop(&mut self) {
        erts_free(self.alloc_type, self.ptr.cast());
    }
}
