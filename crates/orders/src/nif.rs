//! The owner of a resource type: the load that takes the type over changes it while the schedulers
//! stand still, a thread that does not stand still reads it, and it is released after thread
//! progress. Walked are the items of `nif/src/resources.rs`, `raw.rs` and `lib.rs` that build.rs
//! names; below is what they use of the rest of the runtime.

use crate::model::atomic::{AtomicIsize, AtomicPtr, Ordering};
use crate::model::{self, Memory};
use crate::thr_progress as arinsal_thr_progress;
use crate::thr_progress::{AuxWorkLater, ErtsThrPrgrData, ErtsThrPrgrLaterOp};
use std::cell::{Cell, UnsafeCell};
use std::ffi::c_void;

mod boxes;
mod raw;
mod resources;

/// `struct erl_module_nif`, as far as the owner of a type goes.
pub struct ErtsModuleNif {
    refc: AtomicIsize,
    dynlib_refc: AtomicIsize,
    handle: AtomicPtr<c_void>,
    /// The structure itself.
    lib: Memory,
    /// The code that `dlopen` mapped.
    pub code: Memory,
}

#[allow(
    clippy::missing_safety_doc,
    clippy::undocumented_unsafe_blocks,
    reason = "shipped text"
)]
impl ErtsModuleNif {
    /// A library that its module instance refers to.
    pub fn new() -> Self {
        Self {
            refc: AtomicIsize::new(1),
            dynlib_refc: AtomicIsize::new(1),
            handle: AtomicPtr::new(std::ptr::null_mut()),
            lib: Memory::new(),
            code: Memory::new(),
        }
    }
    /// The purge has cleared it before the instance drops its reference.
    fn erts_nif_get_module(&self) -> *const c_void {
        std::ptr::null()
    }
}
include!(concat!(env!("OUT_DIR"), "/nif_module.rs"));

/// The last reference to the native code is gone: here the library is closed at once.
fn close_dynlib(lib: *mut ErtsModuleNif) {
    // SAFETY: the libraries of the tests live until the end of the order.
    unsafe { &*lib }.code.release();
}

unsafe fn free_lib(lib: *mut ErtsModuleNif) {
    // SAFETY: as in `close_dynlib`.
    unsafe { &*lib }.lib.release();
}

/// `erts_schedule_thr_prgr_later_cleanup_op` of erl_process/aux_work_raw.rs with the two functions
/// it calls: the same three calls of thread progress, on the scheduler of [`SCHEDULER`].
fn erts_schedule_thr_prgr_later_cleanup_op(
    func: fn(*mut ()),
    data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
    size: usize,
) {
    let (later, tpd) = SCHEDULER.get().expect("on a scheduler");
    let awdp = arinsal_thr_progress::raw::aux_work_later_mut(later);
    let value = arinsal_thr_progress::enqueue_later_op(awdp, tpd, || {}, func, data, lop);
    arinsal_thr_progress::haw_thr_prgr_later_cleanup_op_wakeup(tpd, awdp, value, size);
}

type LaterOps = (&'static UnsafeCell<AuxWorkLater>, &'static ErtsThrPrgrData);
static SCHEDULER: model::LocalKey<Cell<Option<LaterOps>>> = model::LocalKey {
    init: || Cell::new(None),
};
