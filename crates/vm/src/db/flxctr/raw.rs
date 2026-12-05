// Port of erts/emulator/beam/erl_flxctr.h (ErtsFlxCtr) and erl_flxctr.c, OTP-29.1.1.

use super::{
    CACHE_LINE_SIZE, CtrArray, ETS_COUNTERS, Elem, SNAPSHOT_ONGOING, counter_array_size, slot_count,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicIsize, AtomicPtr, Ordering};

/// `ErtsFlxCtr.u` with the one extra counter word reserved by `DbTableCommon`.
#[repr(C)]
pub(super) union CounterStorage {
    centralized: ManuallyDrop<[AtomicIsize; ETS_COUNTERS]>,
    decentralized: ManuallyDrop<AtomicPtr<CtrArray>>,
}

impl CounterStorage {
    pub(super) const fn centralized() -> Self {
        Self {
            centralized: ManuallyDrop::new([const { AtomicIsize::new(0) }; ETS_COUNTERS]),
        }
    }

    pub(super) fn decentralized(array: ArrayPtr) -> Self {
        Self {
            decentralized: ManuallyDrop::new(AtomicPtr::new(array.0.as_ptr())),
        }
    }
}

impl super::FlxCtr {
    #[inline]
    pub(super) fn centralized_counter(&self, counter_nr: usize) -> &AtomicIsize {
        assert!(!self.is_decentralized);
        // SAFETY: the immutable mode selects the initialized union member.
        unsafe { &self.storage.centralized[counter_nr] }
    }

    #[inline]
    fn decentralized_pointer(&self) -> &AtomicPtr<CtrArray> {
        assert!(self.is_decentralized);
        // SAFETY: the immutable mode selects the initialized union member.
        unsafe { &self.storage.decentralized }
    }

    #[inline]
    pub(super) fn array(&self) -> &CtrArray {
        let array = self.decentralized_pointer().load(Ordering::Acquire);
        // SAFETY: a decentralized counter always has an array. A detached array is
        // released only after all scheduler callers pass thread progress.
        unsafe { &*array }
    }

    pub(super) fn array_pointer(&self) -> ArrayPtr {
        let array = self.decentralized_pointer().load(Ordering::Acquire);
        // SAFETY: the decentralized member is always initialized with a live array.
        ArrayPtr(unsafe { NonNull::new_unchecked(array) })
    }

    pub(super) fn swap_array(&self, current: ArrayPtr, new: ArrayPtr) -> bool {
        self.decentralized_pointer()
            .compare_exchange(
                current.0.as_ptr(),
                new.0.as_ptr(),
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }
}

/// An array kept alive by the table or by the thread-progress operation.
#[derive(Clone, Copy)]
pub(super) struct ArrayPtr(NonNull<CtrArray>);

// SAFETY: the table or its snapshot owns the array. All mutable array data is atomic.
unsafe impl Send for ArrayPtr {}
// SAFETY: thread progress protects loaded arrays until all scheduler readers have left.
unsafe impl Sync for ArrayPtr {}

impl ArrayPtr {
    pub(super) fn array(&self) -> &CtrArray {
        // SAFETY: callers own the new or detached allocation, or still protect the
        // currently published array with scheduler thread progress.
        unsafe { self.0.as_ref() }
    }
}

impl CtrArray {
    pub(super) fn slots(&self) -> &[Elem] {
        let address = std::ptr::from_ref(self).addr() + size_of::<Self>();
        let slots = self.block_start.as_ptr().with_addr(address).cast::<Elem>();
        // SAFETY: create_decentralized_ctr_array writes slot_count() aligned slots
        // immediately after this header. The slot count is fixed during emulator init.
        unsafe { std::slice::from_raw_parts(slots, slot_count()) }
    }
}

// Port of erl_flxctr.c (create_decentralized_ctr_array), OTP-29.1.1.
pub(super) fn create_decentralized_ctr_array() -> ArrayPtr {
    let bytes = counter_array_size();
    let block = erts_alloc_fnf(ErtsAlcType::ETS_CTRS, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::ETS_CTRS, bytes));
    let slots_offset = size_of::<CtrArray>();
    let slots_address = block.as_ptr().addr() + slots_offset;
    let align_offset = CACHE_LINE_SIZE - slots_address % CACHE_LINE_SIZE;
    // SAFETY: the allocation includes a header, every slot and a full cache line of
    // padding. The header starts immediately before the aligned slot array.
    unsafe {
        let array = block.add(align_offset).cast::<CtrArray>();
        array.write(CtrArray {
            block_start: block,
            snapshot_status: AtomicIsize::new(SNAPSHOT_ONGOING),
        });
        let slots = array.add(1).cast::<Elem>();
        for index in 0..slot_count() {
            slots.add(index).write(Elem {
                counters: [const { AtomicIsize::new(0) }; ETS_COUNTERS],
            });
        }
        ArrayPtr(array)
    }
}

/// The allocation detached by `erts_flxctr_snapshot`, freed after waking the requester.
pub(super) struct DetachedArray(pub(super) ArrayPtr);

impl Drop for DetachedArray {
    fn drop(&mut self) {
        free_array(self.0);
    }
}

// Port of erl_flxctr.c (FLXCTR_FREE), OTP-29.1.1.
pub(super) fn free_array(array: ArrayPtr) {
    erts_free(ErtsAlcType::ETS_CTRS, array.array().block_start);
}
