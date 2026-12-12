//! Port of erts/emulator/beam/erl_alloc_util.c (blockscan dispatch), OTP-29.1.1.

use super::BlockscanScanner;
use std::ffi::c_void;
use std::ptr::NonNull;

/// Submit the existing scanner to the aux work thread that can enqueue it for yielding work.
// Port of erts/emulator/beam/erl_alloc_util.c:7443-7474 (`blockscan_dispatch`), OTP-29.1.1.
pub(super) fn blockscan_dispatch(scanner: Box<BlockscanScanner>, aux_work_tid: usize) {
    let arg = Box::into_raw(scanner).cast();
    // SAFETY: the target thread takes sole ownership of the existing scanner allocation.
    unsafe { crate::erts_schedule_misc_aux_work(aux_work_tid, blockscan_sched_trampoline, arg) };
}

/// The current scanner and the tail of its intrusive scanner queue.
// Port of erts/emulator/beam/erl_alloc_util.h (ErtsAlcuBlockscanYieldData), OTP-29.1.1.
#[derive(Default)]
pub(super) struct BlockscanYieldQueue {
    current: Option<NonNull<BlockscanScanner>>,
    last: Option<NonNull<BlockscanScanner>>,
    pub(super) pending_next_op: Option<arinsal_alloc::BlockscanOp>,
}

impl BlockscanYieldQueue {
    /// Borrow the active scanner while its owner is processing auxiliary work.
    pub(super) fn current_mut(&mut self) -> Option<&mut BlockscanScanner> {
        // SAFETY: the aux work thread exclusively owns the linked scanner allocations.
        self.current.map(|mut scanner| unsafe { scanner.as_mut() })
    }

    /// Remove the current scanner and take over the next linked scanner.
    // Port of erts/emulator/beam/erl_alloc_util.c (next_scanner_after_thr_prgr), OTP-29.1.1.
    pub(super) fn advance(&mut self) -> Box<BlockscanScanner> {
        let current = self.current.expect("advance the active scanner");
        // SAFETY: removal transfers this live Box allocation back out of the scheduler list.
        let mut scanner = unsafe { Box::from_raw(current.as_ptr()) };
        self.current = scanner.scanner_queue.take();
        if self.current.is_none() {
            debug_assert_eq!(self.last, Some(current));
            self.last = None;
        }
        scanner
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c:7419-7441 (blockscan_sched_trampoline), OTP-29.1.1.
unsafe fn blockscan_sched_trampoline(arg: *mut c_void) {
    // SAFETY: blockscan_dispatch transferred the unique, unlinked scanner to this callback.
    let scanner = unsafe { NonNull::new_unchecked(arg.cast::<BlockscanScanner>()) };
    crate::erl_process::with_current_alcu_blockscan(|aux_work_data, yield_data| {
        let mut queue = yield_data.queue.borrow_mut();
        debug_assert_eq!(queue.current.is_none(), queue.last.is_none());
        if let Some(mut last) = queue.last {
            // SAFETY: the tail belongs to this aux thread and is exclusively borrowed here.
            let link = unsafe { &mut last.as_mut().scanner_queue };
            debug_assert!(link.is_none());
            *link = Some(scanner);
        } else {
            queue.current = Some(scanner);
        }
        queue.last = Some(scanner);
        drop(queue);
        crate::erl_process::erts_more_yield_aux_work(aux_work_data);
    });
}
