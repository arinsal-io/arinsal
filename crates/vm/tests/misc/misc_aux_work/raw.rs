//! Exercise the func and arg of the erl_process.c misc aux work queue.

use arinsal_alloc::instances::get_aux_work_tid;
use arinsal_drv::misc_aux_work::{
    ErtsMiscAuxWorkFunction, erts_schedule_misc_aux_work, erts_schedule_multi_misc_aux_work,
};
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};

use super::{CALLS, misc_flag};

/// Queue a marker behind all work already published on this thread's FIFO.
pub(super) fn mark<T: Send + 'static>(tid: usize, done: Sender<T>, value: T) {
    // SAFETY: marker receives the matching sender and value.
    unsafe { schedule(tid, marker::<T>, (done, value)) };
}

unsafe fn marker<T>(arg: *mut c_void) {
    // SAFETY: mark transfers this sender and value to the callback.
    let (done, value) = *unsafe { Box::from_raw(arg.cast::<(Sender<T>, T)>()) };
    done.send(value).unwrap();
}

/// Hold a scheduler inside one queue drain until the producer has queued more work.
pub(super) fn hold(entered: Sender<u32>, released: Receiver<()>) {
    // SAFETY: hold_drain receives the matching pair of channels.
    unsafe { schedule(1, hold_drain, (entered, released)) };
}

unsafe fn hold_drain(arg: *mut c_void) {
    // SAFETY: hold transfers this pair of channels to this callback.
    let (entered, released) = *unsafe { Box::from_raw(arg.cast::<(Sender<u32>, Receiver<()>)>()) };
    entered.send(misc_flag(1)).unwrap();
    released.recv().unwrap();
}

/// Sample the misc flag when this record reaches the front of the queue.
pub(super) fn sample(order: Sender<(&'static str, u32)>, label: &'static str) {
    // SAFETY: report_flag receives the matching sender and label.
    unsafe { schedule(1, report_flag, (order, label)) };
}

type OrderSample = (Sender<(&'static str, u32)>, &'static str);

unsafe fn report_flag(arg: *mut c_void) {
    // SAFETY: sample transfers this sender and label to the callback.
    let (order, label) = *unsafe { Box::from_raw(arg.cast::<OrderSample>()) };
    order.send((label, misc_flag(1))).unwrap();
}

/// Submit the multicast from a registered thread to exercise ignore_self.
pub(super) fn count_from_scheduler(done: Sender<Option<usize>>) {
    // SAFETY: count_other_threads receives the boxed Sender<Option<usize>>.
    unsafe { schedule(1, count_other_threads, done) };
}

unsafe fn count_other_threads(arg: *mut c_void) {
    // SAFETY: count_from_scheduler transfers this sender to the callback.
    let done = unsafe { Box::from_raw(arg.cast::<Sender<Option<usize>>>()) };
    count_on_all_other_threads();
    done.send(get_aux_work_tid()).unwrap();
}

pub(super) fn count_on_all_other_threads() {
    let arg = ptr::from_ref(&CALLS).cast_mut().cast();
    // SAFETY: CALLS is static; count takes it as a shared AtomicUsize.
    unsafe { erts_schedule_multi_misc_aux_work(true, 0, 1, count, arg) };
}

unsafe fn count(arg: *mut c_void) {
    // SAFETY: the test submits a shared reference to a live AtomicUsize.
    unsafe { &*arg.cast::<AtomicUsize>() }.fetch_add(1, Ordering::Relaxed);
}

// The caller pairs the payload type with the callback that takes sole ownership.
unsafe fn schedule<T: Send + 'static>(tid: usize, func: ErtsMiscAuxWorkFunction, payload: T) {
    let arg = Box::into_raw(Box::new(payload)).cast();
    // SAFETY: the caller supplies the callback that will consume the matching boxed payload.
    unsafe { erts_schedule_misc_aux_work(tid, func, arg) };
}
