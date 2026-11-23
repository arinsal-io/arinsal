//! The canceled timer queue owned by one `ErtsHLTimerService`.
//!
//! Port of `ErtsHLTCncldTmrQ` in erts/emulator/beam/erl_hl_timer.c, OTP-29.1.1.

use std::cell::UnsafeCell;
use std::sync::atomic::AtomicPtr;

use super::raw::TimerHead;

#[repr(C, align(64))]
pub(super) struct CanceledQueueTail {
    pub(super) marker: TimerHead,
    pub(super) last: AtomicPtr<()>,
}

#[repr(C)]
pub(super) struct CanceledQueueNext {
    pub(super) thr_progress: u64,
    pub(super) thr_progress_reached: i32,
    pub(super) unref_end: *mut (),
}

#[repr(C)]
pub(super) struct CanceledQueueHead {
    pub(super) first: *mut (),
    pub(super) unref_end: *mut (),
    pub(super) next: CanceledQueueNext,
    pub(super) used_marker: i32,
}

#[repr(C)]
pub(crate) struct CanceledTimerQueue {
    pub(super) tail: CanceledQueueTail,
    pub(super) head: UnsafeCell<CanceledQueueHead>,
}

impl CanceledTimerQueue {
    pub(crate) fn new() -> Self {
        Self {
            tail: CanceledQueueTail {
                marker: TimerHead::new(),
                last: AtomicPtr::new(std::ptr::null_mut()),
            },
            head: UnsafeCell::new(CanceledQueueHead {
                first: std::ptr::null_mut(),
                unref_end: std::ptr::null_mut(),
                next: CanceledQueueNext {
                    thr_progress: u64::MAX,
                    thr_progress_reached: 0,
                    unref_end: std::ptr::null_mut(),
                },
                used_marker: 0,
            }),
        }
    }

    pub(super) fn marker(&self) -> *mut () {
        std::ptr::from_ref(&self.tail.marker).cast_mut().cast()
    }
}
