//! Port of erts/emulator/sys/common/erl_check_io.c and erl_process.c, OTP-29.1.1.

use super::{ErtsPollSet, erts_poll_create_pollset, erts_poll_max_fds};
use arinsal_alloc::ethread::{ErtsCnd, ErtsMtx, EthrMutexGuard};
use arinsal_thr_progress::{ErtsThrPrgrCallbacks, erts_thr_progress_register_managed_thread};
use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::io;
use std::mem::MaybeUninit;
use std::ops::{Deref, DerefMut};
use std::os::fd::RawFd;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

const FD_LOCK_COUNT: usize = 128;
const FD_TABLE_MIN_LENGTH: usize = 1024;
const ERTS_ALC_T_POLLSET: u32 = arinsal_thr_progress::erl_alloc_types::type_value("POLLSET");

// Port of erts/emulator/sys/common/erl_check_io.c (erts_init_check_io: pollsetv), OTP-29.1.1.
pub(super) fn create_pollsets(len: usize) -> &'static [&'static ErtsPollSet] {
    let ptr =
        arinsal_thr_progress::raw::erts_alloc(ERTS_ALC_T_POLLSET, size_of::<&ErtsPollSet>() * len)
            .cast();
    // SAFETY: the fresh allocation has room for len pointers and belongs to this initializer.
    let slots: &mut [MaybeUninit<&ErtsPollSet>] =
        unsafe { std::slice::from_raw_parts_mut(ptr.as_ptr(), len) };
    for (id, slot) in slots.iter_mut().enumerate() {
        slot.write(erts_poll_create_pollset(id as i32));
    }
    // SAFETY: each slot has been written and the allocation lives for the node.
    unsafe { slots.assume_init_ref() }
}

/// `poll_thread(void *arg)`.
// Port of erl_process.c (poll_thread), OTP-29.1.1.
pub(super) extern "C" fn poll_thread(arg: *mut std::ffi::c_void) -> *mut std::ffi::c_void {
    // SAFETY: `erts_start_poll_threads` passes an entry of the permanent
    // `block_poll_thread_data` array.
    super::poll_thread_main(unsafe { &*arg.cast_const().cast::<PollThread>() });
    ptr::null_mut()
}

// Port of erl_process.c (poll_thread), OTP-29.1.1.
pub(super) fn register_poll_thread(
    thread_data: &'static PollThread,
) -> &'static arinsal_thr_progress::ErtsThrPrgrData {
    let callbacks = ErtsThrPrgrCallbacks {
        arg: ptr::from_ref(thread_data).cast_mut().cast(),
        wakeup: Some(pt_wake),
        prepare_wait: Some(pt_prep_wait),
        wait: Some(pt_wait),
        finalize_wait: Some(pt_fin_wait),
    };
    // SAFETY: Block-poll state is permanent. Poll startup completes registration before
    // scheduling either poll work or other managed work that can wake this thread.
    unsafe { erts_thr_progress_register_managed_thread(None, callbacks, false, true) }
}

/// `ErtsBlockPollThreadData`: the block state of one poll thread under `mtx`.
// Port of erts/emulator/beam/erl_process.c:410-415 (ErtsBlockPollThreadData), OTP-29.1.1.
pub(super) struct PollThread {
    mtx: ErtsMtx,
    cnd: ErtsCnd,
    blocked: UnsafeCell<bool>,
    id: usize,
}

// SAFETY: `blocked` is accessed only while `mtx` is held.
unsafe impl Sync for PollThread {}

impl PollThread {
    pub(super) const fn new(id: usize) -> Self {
        Self {
            mtx: ErtsMtx::new(),
            cnd: ErtsCnd::new(),
            blocked: UnsafeCell::new(false),
            id,
        }
    }

    pub(super) fn id(&self) -> usize {
        self.id
    }
}

/// # Safety
/// `arg` is the callback argument `register_poll_thread` installed.
unsafe fn poll_thread_data(arg: *mut c_void) -> &'static PollThread {
    // SAFETY: The callback argument points to the permanent, leaked PollThread.
    unsafe { &*arg.cast::<PollThread>() }
}

// Port of erl_process.c (pt_wake), OTP-29.1.1.
unsafe fn pt_wake(arg: *mut c_void) {
    // SAFETY: thread progress passes back the argument of register_poll_thread.
    let bpt = unsafe { poll_thread_data(arg) };
    let _held = Pin::static_ref(&bpt.mtx).lock();
    // SAFETY: `_held` protects `blocked`.
    unsafe { *bpt.blocked.get() = false };
    Pin::static_ref(&bpt.cnd).signal();
}

// Port of erl_process.c (pt_prep_wait), OTP-29.1.1.
unsafe fn pt_prep_wait(arg: *mut c_void) {
    // SAFETY: thread progress passes back the argument of register_poll_thread.
    let bpt = unsafe { poll_thread_data(arg) };
    let _held = Pin::static_ref(&bpt.mtx).lock();
    // SAFETY: `_held` protects `blocked`.
    unsafe { *bpt.blocked.get() = true };
}

// Port of erl_process.c (pt_wait), OTP-29.1.1.
unsafe fn pt_wait(arg: *mut c_void) {
    // SAFETY: thread progress passes back the argument of register_poll_thread.
    let bpt = unsafe { poll_thread_data(arg) };
    let mut held = Pin::static_ref(&bpt.mtx).lock();
    // SAFETY: `held` protects `blocked`; erts_cnd_wait reacquires it before returning.
    while unsafe { *bpt.blocked.get() } {
        Pin::static_ref(&bpt.cnd).wait(&mut held);
    }
}

// Port of erl_process.c (pt_fin_wait), OTP-29.1.1.
fn pt_fin_wait(_: *mut c_void) {}
const FD_TABLE_EXP_THRESHOLD: usize = 2048 * 1024;

/// Cache-line-aligned `erts_mtx_t` stripe (`drv_ev_state.locks[i]`).
// Port of erts/emulator/sys/common/erl_check_io.c:208-211 (drv_ev_state_shared.locks), OTP-29.1.1.
#[repr(align(64))]
struct CacheAlignedLock(ErtsMtx);

const _: () = assert!(std::mem::size_of::<CacheAlignedLock>() == 64);

/// Dense descriptor state with the fd-hashed locking used by Unix erts.
// Port of erts/emulator/sys/common/erl_check_io.c (grow_drv_ev_state, fd_mtx), OTP-29.1.1.
pub(super) struct FdStateTable<T> {
    states: UnsafeCell<Vec<T>>,
    len: AtomicUsize,
    grow_lock: ErtsMtx,
    locks: [CacheAlignedLock; FD_LOCK_COUNT],
    max_fds: usize,
}

// SAFETY: Access to each element requires its fd stripe. Reallocation takes every stripe.
unsafe impl<T: Send> Send for FdStateTable<T> {}
// SAFETY: Element access and vector growth are synchronized by the fd stripes.
unsafe impl<T: Send> Sync for FdStateTable<T> {}

impl<T: Default> Default for FdStateTable<T> {
    fn default() -> Self {
        Self {
            states: UnsafeCell::new(Vec::new()),
            len: AtomicUsize::new(0),
            grow_lock: ErtsMtx::new(),
            locks: [const { CacheAlignedLock(ErtsMtx::new()) }; FD_LOCK_COUNT],
            max_fds: erts_poll_max_fds(),
        }
    }
}

impl<T: Default> FdStateTable<T> {
    /// Lock and return the state for one fd. The global grow lock is absent from this path.
    #[inline]
    pub(super) fn lock_slots(&'static self, fd: RawFd) -> io::Result<FdStateGuard<'static, T>> {
        if fd < 0 {
            return Err(negative_fd_error());
        }
        let index = fd as usize;
        if index >= self.len.load(Ordering::Acquire) {
            self.grow_fd_table(fd, index)?;
        }
        // SAFETY: index was already published or initialized by grow_fd_table.
        Ok(unsafe { self.lock_slot(index) })
    }

    /// Lock a descriptor whose select state has already been initialized.
    // Port of erts/emulator/sys/common/erl_check_io.c (fd_mtx, get_drv_ev_state), OTP-29.1.1.
    #[inline]
    pub(super) fn lock_existing(&'static self, fd: RawFd) -> FdStateGuard<'static, T> {
        let index = fd as usize;
        assert!(index < self.len.load(Ordering::Acquire));
        // SAFETY: the published length covers the slot and the table never shrinks.
        unsafe { self.lock_slot(index) }
    }

    #[inline]
    unsafe fn lock_slot(&'static self, index: usize) -> FdStateGuard<'static, T> {
        let guard = Pin::static_ref(&self.locks[index % FD_LOCK_COUNT].0).lock();
        // SAFETY: the initialized index is protected by its stripe, which also prevents growth.
        let state = unsafe { (&mut *self.states.get()).as_mut_ptr().add(index) };
        FdStateGuard {
            state,
            _guard: guard,
        }
    }

    /// `drv_ev_state_len()`: the number of descriptor slots.
    // Port of erts/emulator/sys/common/erl_check_io.c (drv_ev_state_len), OTP-29.1.1.
    #[inline]
    pub(super) fn len(&self) -> usize {
        self.len.load(Ordering::Relaxed)
    }

    pub(super) fn with_all_states<R>(&'static self, f: impl FnOnce(&[T]) -> R) -> R {
        let _locks: [EthrMutexGuard<'static>; FD_LOCK_COUNT] =
            std::array::from_fn(|index| Pin::static_ref(&self.locks[index].0).lock());
        // SAFETY: All stripes are held, preventing vector reallocation and mutable element
        // access while the shared slice is in use.
        let states = unsafe { &*self.states.get() };
        f(states)
    }

    // Port of erts/emulator/sys/common/erl_check_io.c (grow_drv_ev_state): serialize growers,
    // lock every fd stripe, realloc and zero/init the new range, then publish the new length.
    #[cold]
    #[inline(never)]
    fn grow_fd_table(&'static self, fd: RawFd, index: usize) -> io::Result<()> {
        if index >= self.max_fds {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "fd={fd} is larger than the largest allowed fd={}",
                    self.max_fds - 1
                ),
            ));
        }
        let _grow = Pin::static_ref(&self.grow_lock).lock();
        let old_len = self.len.load(Ordering::Relaxed);
        if index < old_len {
            return Ok(());
        }

        let _locks: [EthrMutexGuard<'static>; FD_LOCK_COUNT] =
            std::array::from_fn(|index| Pin::static_ref(&self.locks[index].0).lock());
        let need_len = index + 1;
        let mut new_len;
        if need_len < FD_TABLE_MIN_LENGTH {
            new_len = FD_TABLE_MIN_LENGTH;
        } else {
            new_len = old_len.max(FD_TABLE_MIN_LENGTH);
            loop {
                new_len = if new_len < FD_TABLE_EXP_THRESHOLD {
                    new_len.saturating_mul(2)
                } else {
                    new_len.saturating_add(FD_TABLE_EXP_THRESHOLD)
                };
                if new_len >= need_len {
                    break;
                }
            }
        }
        new_len = new_len.min(self.max_fds);
        // SAFETY: All fd stripes are held, so no element reference or vector access can race
        // this resize. Grow lock serializes the only mutating vector operation.
        unsafe {
            let states = &mut *self.states.get();
            states.reserve_exact(new_len - old_len);
            states.resize_with(new_len, T::default);
        }
        self.len.store(new_len, Ordering::Release);
        Ok(())
    }
}

#[cold]
#[inline(never)]
fn negative_fd_error() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "negative descriptor")
}

pub(crate) struct FdStateGuard<'a, T> {
    state: *mut T,
    _guard: EthrMutexGuard<'a>,
}

impl<T> Deref for FdStateGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: The held fd stripe pins the vector allocation and exclusively owns this fd.
        unsafe { &*self.state }
    }
}

impl<T> DerefMut for FdStateGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: The held fd stripe is the exclusive lock for this fd's state.
        unsafe { &mut *self.state }
    }
}
