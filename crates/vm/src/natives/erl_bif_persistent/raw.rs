// Port of erts/emulator/beam/erl_bif_persistent.c (active table and later ops), OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_pterm::{
    EraseContext, PutContext, PutNewConflict, TableRef, TableUpdate, global_store,
};
use arinsal_sched::ProcRef;
use arinsal_term::Term;
use std::ptr::NonNull;

use super::{Process, scheduled_deleter};

// Port of erl_bif_persistent.c (struct update_queue_item).
#[repr(C)]
struct Waiter {
    process: ProcRef<Process>,
    next: Option<UpdateQueueItem>,
}

#[repr(transparent)]
pub(super) struct UpdateQueueItem(NonNull<Waiter>);

// SAFETY: the link owns its reference and next link under update_table_permission_mtx.
unsafe impl Send for UpdateQueueItem {}

impl UpdateQueueItem {
    pub(super) fn new(process: ProcRef<Process>, next: Option<Self>) -> Self {
        let bytes = std::mem::size_of::<Waiter>();
        let ty = ErtsAlcType::PERSISTENT_LOCK_Q;
        let node = erts_alloc_fnf(ty, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ty, bytes))
            .cast::<Waiter>();
        // SAFETY: this is a fresh, aligned block with room for one waiter.
        unsafe { node.as_ptr().write(Waiter { process, next }) };
        Self(node)
    }

    pub(super) fn take(&mut self) -> (ProcRef<Process>, Option<Self>) {
        // SAFETY: the detached node owns these fields and is unlinked under the permission mutex.
        let Waiter { process, next } = unsafe { self.0.as_ptr().read() };
        (process, next)
    }

    pub(super) fn free(self) {
        erts_free(ErtsAlcType::PERSISTENT_LOCK_Q, self.0.cast());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Updater(NonNull<()>);

// SAFETY: the permission mutex protects this identity. Only the later op uses the owned
// reference after suspend_updater increments its count.
unsafe impl Send for Updater {}

impl Updater {
    pub(super) fn new(address: *mut ()) -> Self {
        Self(NonNull::new(address).expect("updater process"))
    }

    pub(super) fn take_suspended(self) -> ProcRef<Process> {
        // SAFETY: suspend_updater saved a counted reference in this updater pointer.
        unsafe { ProcRef::from_raw(self.0.as_ptr()) }
    }
}

pub(super) fn trap_table() -> TableRef {
    // SAFETY: the calling BIF has seized update permission, which its magic binary releases.
    unsafe { global_store().trap_table() }
}

pub(super) fn put_context(
    key: Term,
    term: Term,
    only_new: bool,
) -> Result<Option<PutContext>, PutNewConflict> {
    // SAFETY: put_common holds update permission and disables GC while this state is trapped.
    unsafe { global_store().put_context(key, term, only_new) }
}

pub(super) fn erase_context(key: Term) -> Option<EraseContext> {
    // SAFETY: persistent_term_erase_1 holds update permission until copying and publication finish.
    unsafe { global_store().erase_context(key) }
}

pub(super) fn clear_context() -> TableUpdate {
    // SAFETY: erase_persistent_terms holds update permission until clearing the table.
    unsafe { global_store().clear_context() }
}

pub(super) fn update_data(update: TableUpdate) -> *mut () {
    // SAFETY: the calling BIF holds update permission and schedules table_updater with this data.
    unsafe { global_store().schedule_update(update) }
}

pub(super) fn table_updater(data: *mut ()) {
    // SAFETY: the updater holds permission into this thread-progress callback.
    let delete = unsafe { global_store().table_updater(data) };
    if let Some((data, later_op, bytes)) = delete {
        let scheduled = if let Some(bytes) = bytes {
            arinsal_sched::erts_schedule_thr_prgr_later_cleanup_op_current::<Process>(
                scheduled_deleter,
                data,
                later_op,
                bytes,
            )
        } else {
            arinsal_sched::erts_schedule_thr_prgr_later_op_current::<Process>(
                scheduled_deleter,
                data,
                later_op,
            )
        };
        assert!(scheduled, "persistent-term delete op runs on a scheduler");
    }
}

pub(super) fn delete_ready(data: *mut ()) -> usize {
    // SAFETY: this is the scheduled_deleter callback data after its thread-progress point.
    unsafe { global_store().scheduled_deleter(data) }
}
