//! Port of erts/emulator/beam/erl_trace.c (ErtsSysMsgQ, smq_element, enqueue_sys_msg), OTP-29.1.1.

use super::super::SysMsgQ;
use crate::trace::{ErtsTraceSession, raw::reference};
use arinsal_alloc::ethread::{ErtsCnd, ErtsMtx, EthrMutexGuard};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_thr_progress::erts_cache_aligned;
use std::cell::UnsafeCell;
use std::mem::{MaybeUninit, size_of};
use std::pin::Pin;
use std::ptr::{self, NonNull};

const PRE_ALLOCATED: usize = 20;

#[repr(C)]
struct ErtsSysMsgQ {
    next: *mut ErtsSysMsgQ,
    message: SysMsgQ,
}

struct State {
    first: *mut ErtsSysMsgQ,
    last: *mut ErtsSysMsgQ,
    local: *mut ErtsSysMsgQ,
    free: *mut ErtsSysMsgQ,
    wait: bool,
    /// `active_sched` in `erl_trace.c:396`, guarded by `smq_mtx`.
    active_sched: usize,
}

pub(in crate::erl_trace) struct SysMessageQueue {
    mtx: ErtsMtx,
    cnd: ErtsCnd,
    state: UnsafeCell<State>,
    pool: UnsafeCell<[MaybeUninit<ErtsSysMsgQ>; PRE_ALLOCATED]>,
}

// SAFETY: smq_mtx serializes the shared queue and its free list. There is one dispatcher and
// its detached entries cannot be reached by any producer before the dispatcher reclaims them.
unsafe impl Sync for SysMessageQueue {}

erts_cache_aligned! {
    pub(in crate::erl_trace) static SYS_MESSAGE_QUEUE: SysMessageQueue = SysMessageQueue {
        mtx: ErtsMtx::new(),
        cnd: ErtsCnd::new(),
        state: UnsafeCell::new(State {
            first: ptr::null_mut(),
            last: ptr::null_mut(),
            local: ptr::null_mut(),
            free: ptr::null_mut(),
            wait: false,
            active_sched: 0,
        }),
        pool: UnsafeCell::new([const { MaybeUninit::uninit() }; PRE_ALLOCATED]),
    };
}

impl SysMessageQueue {
    // Port of erts/emulator/beam/erl_trace.c:2902 (init_sys_msg_dispatcher), OTP-29.1.1.
    pub(in crate::erl_trace) fn init(&'static self) {
        let mut locked = self.lock();
        let state = locked.state();
        let pool = self.pool.get().cast::<ErtsSysMsgQ>();
        for index in (0..PRE_ALLOCATED).rev() {
            let entry = pool.wrapping_add(index);
            // SAFETY: this unused static slot reserves the entry's aligned storage. Only the
            // first word is initialized while it is on the free list.
            unsafe { ptr::addr_of_mut!((*entry).next).write(state.free) };
            state.free = entry;
        }
        // The dispatcher starts with an empty queue, including after early startup diagnostics.
        locked.take_batch();
        locked.free_previous();
    }

    pub(in crate::erl_trace) fn lock(&'static self) -> QueueLock {
        // SAFETY: the queue and its pthread objects are stored at fixed addresses for VM life.
        let mtx = unsafe { Pin::new_unchecked(&self.mtx) };
        QueueLock {
            queue: self,
            guard: mtx.lock(),
        }
    }

    fn cnd(&'static self) -> Pin<&'static ErtsCnd> {
        // SAFETY: the condition variable is part of the static queue.
        unsafe { Pin::new_unchecked(&self.cnd) }
    }
}

pub(in crate::erl_trace) struct QueueLock {
    queue: &'static SysMessageQueue,
    guard: EthrMutexGuard<'static>,
}

impl QueueLock {
    fn state(&mut self) -> &mut State {
        // SAFETY: this guard holds smq_mtx and no mutable state borrow survives cnd_wait.
        unsafe { &mut *self.queue.state.get() }
    }

    pub(in crate::erl_trace) fn is_empty(&mut self) -> bool {
        self.state().first.is_null()
    }

    pub(in crate::erl_trace) fn waiting(&mut self) -> bool {
        self.state().wait
    }

    pub(in crate::erl_trace) fn set_waiting(&mut self, waiting: bool) {
        self.state().wait = waiting;
    }

    pub(in crate::erl_trace) fn wait(&mut self) {
        self.queue.cnd().wait(&mut self.guard);
    }

    pub(in crate::erl_trace) fn signal(&self) {
        self.queue.cnd().signal();
    }

    // Port of erts/emulator/beam/erl_trace.c:399 (erts_system_profile_setup_active_schedulers),
    // OTP-29.1.1.
    pub(in crate::erl_trace) fn set_active_sched(&mut self, count: usize) {
        self.state().active_sched = count;
    }

    // Port of erts/emulator/beam/erl_trace.c:1970-1980 (profile_scheduler), OTP-29.1.1.
    pub(in crate::erl_trace) fn update_active_sched(&mut self, active: bool) -> usize {
        let state = self.state();
        if active {
            state.active_sched = state.active_sched.wrapping_add(1);
        } else {
            state.active_sched = state.active_sched.wrapping_sub(1);
        }
        state.active_sched
    }

    // Port of erl_trace.c (enqueue_sys_msg_unlocked), OTP-29.1.1.
    pub(in crate::erl_trace) fn push(
        &mut self,
        mut message: SysMsgQ,
        session: Option<&ErtsTraceSession>,
    ) {
        let state = self.state();
        let entry = if state.free.is_null() {
            let size = size_of::<ErtsSysMsgQ>();
            erts_alloc_fnf(ErtsAlcType::SYS_MSG_Q, size)
                .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::SYS_MSG_Q, size))
                .cast::<ErtsSysMsgQ>()
                .as_ptr()
        } else {
            let entry = state.free;
            // SAFETY: a free entry's link is initialized before it joins the free list.
            state.free = unsafe { ptr::addr_of!((*entry).next).read() };
            entry
        };
        message.session = session.map(reference);
        // SAFETY: entry is uniquely owned storage from the allocator or the locked free list.
        unsafe {
            entry.write(ErtsSysMsgQ {
                next: ptr::null_mut(),
                message,
            });
        }
        if state.last.is_null() {
            state.first = entry;
        } else {
            // SAFETY: the lock protects the initialized tail of the pending list.
            unsafe { (*state.last).next = entry };
        }
        state.last = entry;
        self.signal();
    }

    // Port of erl_trace.c (sys_msg_dispatcher_func, free the previous batch), OTP-29.1.1.
    pub(in crate::erl_trace) fn free_previous(&mut self) {
        let pool = self.queue.pool.get().cast::<ErtsSysMsgQ>();
        let pool = pool..pool.wrapping_add(PRE_ALLOCATED);
        let state = self.state();
        while let Some(entry) = NonNull::new(state.local) {
            let ptr = entry.as_ptr();
            // SAFETY: the previous dispatch ended or the dispatcher has yet to start.
            // Each initialized entry and its message are owned here.
            unsafe {
                state.local = (*ptr).next;
                ptr::drop_in_place(ptr::addr_of_mut!((*ptr).message));
            }
            if pool.contains(&ptr) {
                // SAFETY: the reclaimed static entry has no live payload and is locked.
                unsafe { ptr::addr_of_mut!((*ptr).next).write(state.free) };
                state.free = ptr;
            } else {
                erts_free(ErtsAlcType::SYS_MSG_Q, entry.cast());
            }
        }
    }

    // Port of erl_trace.c (sys_msg_dispatcher_func, fetch pending queue), OTP-29.1.1.
    pub(in crate::erl_trace) fn take_batch(&mut self) -> Batch {
        let state = self.state();
        state.local = state.first;
        state.first = ptr::null_mut();
        state.last = ptr::null_mut();
        Batch(state.local)
    }
}

pub(in crate::erl_trace) struct Batch(*mut ErtsSysMsgQ);

impl Batch {
    /// `progress` before each entry, then `dispatch` of the entry.
    pub(in crate::erl_trace) fn for_each(
        self,
        progress: impl FnMut(),
        dispatch: impl FnMut(&mut SysMsgQ),
    ) {
        foreach_entry(self.0, progress, dispatch);
    }
}

/// `f` of each entry of the list from `current`, in order, with `before` run before an entry
/// is borrowed.
fn foreach_entry(
    mut current: *mut ErtsSysMsgQ,
    mut before: impl FnMut(),
    mut f: impl FnMut(&mut SysMsgQ),
) {
    while let Some(mut entry) = NonNull::new(current) {
        before();
        // SAFETY: the entries stay initialized and allocated while they are walked, and no
        // other thread uses them. The sole dispatcher walks its detached batch, which no
        // producer's first or last pointer reaches, and frees it only at its next mutex
        // acquisition. `debug_foreach` holds smq_mtx, which keeps producers off the pending
        // list, and thread progress is blocked, which stops the dispatcher in `before` (its
        // thread progress update), in a wait, or in the block of sys_msg_disp_failure; it
        // touches no entry until the walk has ended.
        let entry = unsafe { entry.as_mut() };
        f(&mut entry.message);
        current = entry.next;
    }
}

/// `func(from, to, msg, bp)` for every queued system message that still carries its message:
/// the pending queue, then the dispatcher's current batch. The caller blocks thread progress,
/// which stops the dispatcher (a managed thread) between messages.
// Port of erts/emulator/beam/erl_trace.c:2866 (erts_debug_foreach_sys_msg_in_q), OTP-29.1.1.
pub(in crate::erl_trace) fn erts_debug_foreach_sys_msg_in_q(
    queue: &'static SysMessageQueue,
    mut func: impl FnMut(&SysMsgQ),
) {
    assert!(
        arinsal_thr_progress::erts_thr_progress_is_blocking(),
        "Not blocking thread progress"
    );
    // SAFETY: thread progress is blocked, so no producer holds smq_mtx inside `push` and the
    // dispatcher is parked at a progress point outside its dispatch of an entry; both lists
    // and their entries stay unchanged until the block ends.
    let state = unsafe { &*queue.state.get() };
    for first in [state.first, state.local] {
        let mut sm = first;
        while let Some(entry) = NonNull::new(sm) {
            // SAFETY: as above; every linked entry is initialized.
            let entry = unsafe { entry.as_ref() };
            func(&entry.message);
            sm = entry.next;
        }
    }
}
