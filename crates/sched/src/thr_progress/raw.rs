//! Intrusive later-op list: caller-owned nodes, first/last/list_len.
//!
//! Port of erts/emulator/beam/erl_thr_progress.h (`ErtsThrPrgrLaterOp`) and
//! erl_process.c (`enqueue_later_op`, `handle_thr_prgr_later_op`), OTP-29.1.1.
//! Darwin's timed event raw operations port `erts/lib_src/pthread/ethr_event.c` (`wait__`,
//! `setup_nonblocking_pipe`) and `erts/include/internal/pthread/ethr_event.h` (`ethr_event_set__`).
//! Every `unsafe` of the later-op links and Darwin event lives here.

use std::cell::UnsafeCell;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

#[cfg(target_os = "macos")]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicI32;

#[cfg(target_os = "macos")]
const EVENT_OFF_WAITER_SELECT: i32 = -2;
#[cfg(target_os = "macos")]
const EVENT_OFF_WAITER: i32 = -1;
#[cfg(target_os = "macos")]
const EVENT_OFF: i32 = 1;
#[cfg(target_os = "macos")]
const EVENT_ON: i32 = 0;

/// Darwin's `ethr_event`, including the pipe/select state used by timed waits.
#[cfg(target_os = "macos")]
/// Port of the Darwin `ethr_event` state and pipe in erts/lib_src/pthread/ethr_event.c.
#[derive(Debug)]
pub(crate) struct DarwinEvent {
    state: AtomicI32,
    mutex: std::sync::Mutex<()>,
    condition: std::sync::Condvar,
    pipe: UnsafeCell<Option<DarwinEventPipe>>,
}

// SAFETY: one waiter owns an event; it initializes the pipe before publishing the select-wait
// state, and signalers read the pipe only after observing that state.
#[cfg(target_os = "macos")]
unsafe impl Sync for DarwinEvent {}

/// The Darwin event pipe and the dynamically sized fd sets used by `select`.
#[cfg(target_os = "macos")]
/// Port of `ethr_event_fdsets___` and `setup_nonblocking_pipe` in
/// erts/lib_src/pthread/ethr_event.c.
#[derive(Debug)]
struct DarwinEventPipe {
    read: OwnedFd,
    write: OwnedFd,
    fd_sets: UnsafeCell<Box<[libc::c_int]>>,
    masks_per_set: usize,
}

// SAFETY: the scheduler that owns an event is its sole waiter and therefore the sole writer
// of `fd_sets`; event signalers touch only the pipe and state atomic.
#[cfg(target_os = "macos")]
unsafe impl Sync for DarwinEventPipe {}

#[cfg(target_os = "macos")]
impl DarwinEvent {
    /// Port of `ethr_event_init`, erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub(crate) fn new() -> Self {
        Self {
            state: AtomicI32::new(EVENT_OFF),
            mutex: std::sync::Mutex::new(()),
            condition: std::sync::Condvar::new(),
            pipe: UnsafeCell::new(None),
        }
    }

    /// Port of `ethr_event_prepare_timed` and `wait__`'s lazy pipe setup,
    /// erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub(super) fn prepare_timed(&self) {
        // SAFETY: only the event's sole waiter can lazily prepare it, before publishing
        // EVENT_OFF_WAITER_SELECT; a pre-prepared event is never mutated here.
        let prepared = unsafe { (&*self.pipe.get()).is_some() };
        if !prepared {
            // SAFETY: a signaler reads this slot only after the waiter publishes
            // EVENT_OFF_WAITER_SELECT, which occurs after this initialization.
            unsafe { *self.pipe.get() = Some(DarwinEventPipe::new()) };
        }
    }

    /// Port of the prepared `e->fd`/`e->fdsets` access in `wait__` and `ethr_event_set__`.
    fn pipe(&self) -> &DarwinEventPipe {
        // SAFETY: `prepare_timed` initializes the slot before any select-wait state can be
        // observed by a signaler; the one waiter does not mutate the slot after initialization.
        unsafe {
            (&*self.pipe.get())
                .as_ref()
                .expect("timed event pipe is prepared")
        }
    }

    /// Port of `ethr_event_reset__`, erts/include/internal/pthread/ethr_event.h, OTP-29.1.1.
    pub(crate) fn reset(&self) {
        self.state.store(EVENT_OFF, Ordering::SeqCst);
    }

    /// Port of `ethr_event_set__`, erts/include/internal/pthread/ethr_event.h, OTP-29.1.1.
    pub(crate) fn signal(&self) {
        let previous = self.state.swap(EVENT_ON, Ordering::SeqCst);
        if previous == EVENT_OFF_WAITER_SELECT {
            self.pipe().signal();
        } else if previous == EVENT_OFF_WAITER {
            let _guard = self.mutex.lock().unwrap_or_else(|error| error.into_inner());
            self.condition.notify_one();
        }
    }

    /// Port of `wait__`'s indefinite pthread-condvar path,
    /// erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub(crate) fn wait(&self) {
        let mut state = self.state.load(Ordering::SeqCst);
        if state == EVENT_ON {
            return;
        }
        if state != EVENT_OFF_WAITER {
            match self.state.compare_exchange(
                state,
                EVENT_OFF_WAITER,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {}
                Err(EVENT_ON) => return,
                Err(actual) => assert_eq!(actual, state),
            }
        }

        let mut guard = self.mutex.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            state = self.state.load(Ordering::SeqCst);
            if state == EVENT_ON {
                return;
            }
            guard = self
                .condition
                .wait(guard)
                .unwrap_or_else(|error| error.into_inner());
        }
    }

    /// Port of the Darwin `select` path in `wait__`,
    /// erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub(crate) fn twait(&self, timeout: std::time::Duration) -> bool {
        let mut state = self.state.load(Ordering::SeqCst);
        if state == EVENT_ON {
            return true;
        }
        if timeout.is_zero() {
            return false;
        }

        self.prepare_timed();
        let pipe = self.pipe();
        pipe.drain();

        if state == EVENT_OFF_WAITER_SELECT {
            state = self.state.load(Ordering::SeqCst);
            if state == EVENT_ON {
                return true;
            }
        } else {
            match self.state.compare_exchange(
                state,
                EVENT_OFF_WAITER_SELECT,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {}
                Err(EVENT_ON) => return true,
                Err(actual) => assert_eq!(actual, state),
            }
        }

        pipe.select(timeout);
        self.state.load(Ordering::SeqCst) == EVENT_ON
    }
}

#[cfg(target_os = "macos")]
impl DarwinEventPipe {
    /// Port of `setup_nonblocking_pipe`, erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    fn new() -> Self {
        let mut fds = [-1; 2];
        // SAFETY: `fds` points to two writable c_int slots as required by `pipe`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            fatal_event_error("pipe");
        }
        // SAFETY: successful `pipe` initialized both descriptors and transfers ownership here.
        let read = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        // SAFETY: successful `pipe` initialized both descriptors and transfers ownership here.
        let write = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_nonblocking(read.as_raw_fd());
        set_nonblocking(write.as_raw_fd());

        let bits_per_mask = std::mem::size_of::<libc::c_int>() * 8;
        let masks_per_set = (read.as_raw_fd() as usize + bits_per_mask) / bits_per_mask;
        let min_set_masks =
            std::mem::size_of::<libc::fd_set>() / std::mem::size_of::<libc::c_int>();
        let masks_per_set = masks_per_set.max(min_set_masks);
        let fd_sets = vec![0; masks_per_set * 2].into_boxed_slice();

        Self {
            read,
            write,
            fd_sets: UnsafeCell::new(fd_sets),
            masks_per_set,
        }
    }

    /// Port of the pipe cleanup in Darwin `wait__`,
    /// erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    fn drain(&self) {
        let mut buffer = [0_u8; 64];
        loop {
            // SAFETY: the read descriptor is owned by this event and `buffer` is writable.
            let result = unsafe {
                libc::read(
                    self.read.as_raw_fd(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            if result > 0 {
                continue;
            }
            if result == 0 {
                return;
            }
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => return,
                _ => fatal_event_error_with("read", error),
            }
        }
    }

    /// Port of the timeout conversion and `select` call in Darwin `wait__`,
    /// erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    fn select(&self, timeout: std::time::Duration) {
        const MAX_SELECT_SECONDS: u128 = 31 * 24 * 60 * 60 - 1;
        const MICROS_PER_SECOND: u128 = 1_000_000;

        let timeout_us = timeout.as_nanos().div_ceil(1_000);
        let timeout_us = timeout_us - premature_timeout_us(timeout_us);
        let timeout_seconds = timeout_us / MICROS_PER_SECOND;
        let timeout_us = if timeout_seconds <= MAX_SELECT_SECONDS {
            timeout_us
        } else {
            MAX_SELECT_SECONDS * MICROS_PER_SECOND
        };
        let mut select_timeout = libc::timeval {
            tv_sec: libc::time_t::try_from(timeout_us / MICROS_PER_SECOND)
                .expect("31-day select timeout fits time_t"),
            tv_usec: libc::suseconds_t::try_from(timeout_us % MICROS_PER_SECOND)
                .expect("microsecond remainder fits suseconds_t"),
        };

        // SAFETY: the per-SSI event has one wait owner; concurrent signalers never access this
        // storage, and `select` is the only operation that mutates it.
        let fd_sets = unsafe { &mut *self.fd_sets.get() };
        let (read_set, exception_set) = fd_sets.split_at_mut(self.masks_per_set);
        read_set.fill(0);
        exception_set.fill(0);
        let fd = self.read.as_raw_fd();
        let fd_index = fd as usize;
        let bits_per_mask = std::mem::size_of::<libc::c_int>() * 8;
        set_fd(read_set, fd_index, bits_per_mask);
        set_fd(exception_set, fd_index, bits_per_mask);

        // SAFETY: the fd-set buffers are sized for this descriptor, aligned as `fd_set`, and
        // the timeval remains live for the duration of the call. `select` may modify both sets.
        let result = unsafe {
            libc::select(
                fd + 1,
                read_set.as_mut_ptr().cast::<libc::fd_set>(),
                ptr::null_mut(),
                exception_set.as_mut_ptr().cast::<libc::fd_set>(),
                &mut select_timeout,
            )
        };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                fatal_event_error_with("select", error);
            }
        }
    }

    /// Port of the event pipe write in `ethr_event_set__`,
    /// erts/include/internal/pthread/ethr_event.h, OTP-29.1.1.
    fn signal(&self) {
        loop {
            // SAFETY: the write descriptor is owned by this event and the one-byte buffer is
            // readable for the duration of the call.
            let result = unsafe { libc::write(self.write.as_raw_fd(), b"!".as_ptr().cast(), 1) };
            if result >= 0 {
                return;
            }
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => return,
                _ => fatal_event_error_with("write", error),
            }
        }
    }
}

#[cfg(target_os = "macos")]
/// Port of the nonblocking `fcntl` calls in `setup_nonblocking_pipe`,
/// erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
fn set_nonblocking(fd: libc::c_int) {
    // SAFETY: `F_GETFL` consumes the third integer argument as specified by `fcntl`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    // SAFETY: the `F_SETFL` argument is the flags returned by `F_GETFL`, with O_NONBLOCK set.
    unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
}

#[cfg(target_os = "macos")]
/// Port of `ERTS_PREMATURE_TIMEOUT` in `erl_misc_utils.h`, used by Darwin `wait__`, OTP-29.1.1.
fn premature_timeout_us(timeout_us: u128) -> u128 {
    if timeout_us >= 20_000 {
        15_000
    } else if timeout_us >= 5_000 {
        3_000
    } else if timeout_us >= 1_000 {
        500
    } else {
        0
    }
}

#[cfg(target_os = "macos")]
/// Port of `FD_SET` in Darwin `wait__`, erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
fn set_fd(fd_set: &mut [libc::c_int], fd: usize, bits_per_mask: usize) {
    fd_set[fd / bits_per_mask] |= 1_i32.wrapping_shl((fd % bits_per_mask) as u32);
}

#[cfg(target_os = "macos")]
/// Port of `ETHR_FATAL_ERROR__` calls in `wait__` and `setup_nonblocking_pipe`, OTP-29.1.1.
fn fatal_event_error(operation: &str) -> ! {
    fatal_event_error_with(operation, std::io::Error::last_os_error())
}

#[cfg(target_os = "macos")]
/// Port of `ETHR_FATAL_ERROR__` calls in `wait__` and `setup_nonblocking_pipe`, OTP-29.1.1.
fn fatal_event_error_with(operation: &str, error: std::io::Error) -> ! {
    eprintln!("ethr_event {operation} failed: {error}");
    std::process::abort()
}

thread_local! {
    /// Port of erts/emulator/beam/erl_threads.h (`erts_tse_fetch` / `ethr_get_ts_event`).
    static TSE: super::ThreadEvent = super::ThreadEvent::new();
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_fetch`), OTP-29.1.1.
///
/// The thread-local `erts_tse` lives until thread exit (`ethr_get_ts_event`).
pub(crate) fn erts_tse_fetch() -> &'static super::ThreadEvent {
    TSE.with(|event| {
        let p = ptr::from_ref(event);
        // SAFETY: `TSE` is this thread's `erts_tse`; erts keeps that object until the
        // thread is gone, so a `'static` borrow is the fetch's lifetime.
        unsafe { &*p }
    })
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_reset`), OTP-29.1.1.
pub(crate) fn erts_tse_reset(event: &super::ThreadEvent) {
    event.reset();
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_set`), OTP-29.1.1.
pub(crate) fn erts_tse_set(event: &super::ThreadEvent) {
    event.signal();
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_wait`), OTP-29.1.1.
pub(crate) fn erts_tse_wait(event: &super::ThreadEvent) {
    event.wait();
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_return`), OTP-29.1.1: the thread-local
/// event stays with the thread, as `ethr_leave_ts_event` of a fetch from `ethr_get_ts_event`.
pub(crate) fn erts_tse_return(_event: &super::ThreadEvent) {}

/// A process lock waiter link (`lck->queue[ix]`, `wtr->next`, `wtr->prev`): a possibly-null
/// tse, read under the pix lock that guards every write of it.
// Port of erts/emulator/beam/erl_process_lock.c:189-232 (enqueue_waiter, dequeue_waiter),
// OTP-29.1.1.
pub(crate) fn proc_lock_waiter_load(
    slot: &AtomicPtr<super::ThreadEvent>,
) -> Option<&'static super::ThreadEvent> {
    // A linked tse belongs to a thread blocked in wait_for_locks until a transfer_locks
    // unlinks and wakes it, so the thread (and its thread-local event) outlives the link.
    tse_from_ptr(slot.load(Ordering::Relaxed))
}

/// `intrnl->misc.data.blocker_event` load of a possibly-null tse.
pub(crate) fn blocker_event_load(
    slot: &AtomicPtr<super::ThreadEvent>,
) -> Option<&'static super::ThreadEvent> {
    tse_from_ptr(slot.load(Ordering::Relaxed))
}

/// `erts_atomic_set_nob(&intrnl->misc.data.blocker_event, event)`.
pub(crate) fn blocker_event_store(
    slot: &AtomicPtr<super::ThreadEvent>,
    event: &super::ThreadEvent,
) {
    slot.store(ptr::from_ref(event).cast_mut(), Ordering::Relaxed);
}

/// `erts_atomic_xchg` / read-and-clear of `blocker_event` in `erts_thr_progress_unblock`.
pub(crate) fn blocker_event_take(
    slot: &AtomicPtr<super::ThreadEvent>,
) -> Option<&'static super::ThreadEvent> {
    tse_from_ptr(slot.swap(ptr::null_mut(), Ordering::Relaxed))
}

fn tse_from_ptr(event: *mut super::ThreadEvent) -> Option<&'static super::ThreadEvent> {
    if event.is_null() {
        None
    } else {
        // SAFETY: stored by `blocker_event_store` from `erts_tse_fetch`; live until take.
        Some(unsafe { &*event })
    }
}

/// `esdp->aux_work_data` later-op fields: only the owning scheduler thread mutates them.
///
/// `UnsafeCell` is the erts `awdp` pointer: `&self` on the owning `esdp` yields `&mut` of
/// the inline later-op state.
#[expect(clippy::mut_from_ref)]
pub(crate) fn aux_work_later_mut(
    later: &UnsafeCell<super::AuxWorkLater>,
) -> &mut super::AuxWorkLater {
    // SAFETY: `later` is the inline `ErtsAuxWorkData` cell; the scheduler thread that owns
    // this `esdp` is the only mutator (`enqueue_later_op` asserts `esdp && !dirty`).
    unsafe { &mut *later.get() }
}

/// Shared read of the owning scheduler's `AuxWorkLater`.
pub(crate) fn aux_work_later_ref(later: &UnsafeCell<super::AuxWorkLater>) -> &super::AuxWorkLater {
    // SAFETY: as `aux_work_later_mut`; readers are that same scheduler thread.
    unsafe { &*later.get() }
}

/// Port of erts/emulator/beam/erl_threads.h (`ERTS_THR_INSTRUCTION_BARRIER` /
/// `ETHR_INSTRUCTION_BARRIER`), OTP-29.1.1.
pub(crate) fn instruction_barrier() {
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: `isb sy` is ETHR_INSTRUCTION_BARRIER on aarch64; it only serializes
        // instruction fetch on this thread.
        unsafe {
            core::arch::asm!("isb sy", options(nostack, preserves_flags));
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: `cpuid` with leaf 0 is ETHR_INSTRUCTION_BARRIER on x86_64; it serializes
        // instruction fetch. The intrinsic saves/restores rbx for LLVM.
        // `__cpuid` is a safe wrapper around the instruction; leaf 0 is ETHR_INSTRUCTION_BARRIER.
        let _ = core::arch::x86_64::__cpuid(0);
    }
}

/// A caller-owned later-op node (`ErtsThrPrgrLaterOp`).
///
/// Port of erts/emulator/beam/erl_thr_progress.h (`struct ErtsThrPrgrLaterOp_`), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ErtsThrPrgrLaterOp {
    /// `later`: the thread-progress value this op waits for.
    pub later: u64,
    /// `func`: runs `data` once progress has reached `later`.
    pub func: Option<fn(*mut ())>,
    /// `data`: the argument of `func`, usually the object that owns this node.
    pub data: *mut (),
    /// `next`: intrusive singly-linked list, owned by `ErtsAuxWorkData.later_op`.
    pub next: *mut ErtsThrPrgrLaterOp,
}

impl ErtsThrPrgrLaterOp {
    /// An unlinked node. `enqueue_later_op` fills every field.
    pub const fn new() -> Self {
        Self {
            later: 0,
            func: None,
            data: ptr::null_mut(),
            next: ptr::null_mut(),
        }
    }

    /// Address of this caller-owned node for `enqueue_later_op` (`&lop` in erts).
    pub fn as_list_node(&self) -> *mut Self {
        ptr::from_ref(self).cast_mut()
    }
}

impl Default for ErtsThrPrgrLaterOp {
    fn default() -> Self {
        Self::new()
    }
}

// SAFETY: erts treats the node as a plain C struct. The enqueueing thread owns it until
// `handle_thr_prgr_later_op` unlinks it and calls `func`; `func` may free the object that
// contains the node. The list is touched only by its scheduler.
unsafe impl Send for ErtsThrPrgrLaterOp {}
// SAFETY: as for `Send`: shared reads of an enqueued node are `later`/`func`/`data`/`next`
// while the node sits in a list the owner has not yet run.
unsafe impl Sync for ErtsThrPrgrLaterOp {}

/// `awdp->later_op.{first, last, list_len}`.
///
/// Port of erts/emulator/beam/erl_process.h (`ErtsAuxWorkData.later_op`), OTP-29.1.1.
pub(crate) struct LaterOpList {
    pub(crate) first: *mut ErtsThrPrgrLaterOp,
    pub(crate) last: *mut ErtsThrPrgrLaterOp,
    pub(crate) list_len: usize,
}

impl LaterOpList {
    pub(crate) const fn empty() -> Self {
        Self {
            first: ptr::null_mut(),
            last: ptr::null_mut(),
            list_len: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.first.is_null()
    }
}

impl Default for LaterOpList {
    fn default() -> Self {
        Self::empty()
    }
}

/// Result of draining later operations from `ErtsAuxWorkData`.
pub(crate) enum LaterOpHandle {
    /// The drain reached its limit and more nodes remain.
    More,
    /// The first node waits for a later progress value.
    Waiting,
    /// The list is empty.
    Empty,
}

/// Port of `handle_thr_prgr_later_op` without retaining a Rust borrow across `lop->func`.
/// The C callback may enqueue another operation on this same scheduler's list.
///
/// Port of erts/emulator/beam/erl_process.c:2281-2321 (`handle_thr_prgr_later_op`), OTP-29.1.1:
/// unlink `first` then call `lop->func`; a nested `enqueue_later_op` appends to the live
/// `awdp->later_op` and sets `ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP` before this function looks
/// at `first` again. Only when `first` is still null after the callback does erts reset
/// `size`/`last` and `unset_aux_work_flags`.
pub(crate) fn handle_thr_prgr_later_op(
    later: &UnsafeCell<super::AuxWorkLater>,
    current: u64,
    minimum: usize,
    cleanup_threshold: usize,
    has_reached_this: fn(u64, u64) -> bool,
    aux_work: &AtomicU32,
    later_op_flag: u32,
) -> LaterOpHandle {
    let later = later.get();
    // SAFETY: the owning scheduler thread is the only mutator of its inline AuxWorkData. The
    // pointer is kept raw across callbacks so an op may enqueue on this list after unlink.
    // `list_len` is the erts node count (`Uint list_len`), not the cleanup-op byte `size`.
    unsafe {
        let limit = (*later).later_op.list.list_len / 8 + minimum;
        for _ in 0..limit {
            let lop = (*later).later_op.list.first;
            if lop.is_null() {
                later_op_list_became_empty(later, cleanup_threshold, aux_work, later_op_flag);
                return LaterOpHandle::Empty;
            }
            let op_later = (*lop).later;
            if !has_reached_this(current, op_later) {
                return LaterOpHandle::Waiting;
            }
            unlink_first(&mut (*later).later_op.list);
            exec(lop);
            if (*later).later_op.list.first.is_null() {
                later_op_list_became_empty(later, cleanup_threshold, aux_work, later_op_flag);
                return LaterOpHandle::Empty;
            }
        }
    }
    LaterOpHandle::More
}

/// Port of erl_process.c:2312-2317: empty list after a later-op callback (or at entry).
fn later_op_list_became_empty(
    later: *mut super::AuxWorkLater,
    cleanup_threshold: usize,
    aux_work: &AtomicU32,
    later_op_flag: u32,
) {
    // SAFETY: the owning scheduler thread is the only mutator; `first` is already null.
    unsafe {
        (*later).later_op.size = cleanup_threshold;
        (*later).later_op.list.last = ptr::null_mut();
    }
    aux_work.fetch_and(!later_op_flag, Ordering::AcqRel);
}

/// Reset `current_thr_prgr` in the scheduler-owned `ErtsAuxWorkData`.
pub(crate) fn aux_work_later_current_reset(later: &UnsafeCell<super::AuxWorkLater>) {
    // SAFETY: only the scheduler that owns this inline AuxWorkData resets its cached value.
    unsafe { (*later.get()).current_thr_prgr = super::VAL_WAITING }
}

/// Read and cache `current_thr_prgr` in the scheduler-owned `ErtsAuxWorkData`.
pub(crate) fn aux_work_later_current(later: &UnsafeCell<super::AuxWorkLater>, current: u64) -> u64 {
    // SAFETY: only the scheduler that owns this inline AuxWorkData accesses its cached value.
    unsafe {
        let later = &mut *later.get();
        if later.current_thr_prgr == super::VAL_WAITING {
            later.current_thr_prgr = current;
        }
        later.current_thr_prgr
    }
}

/// Port of erts/emulator/beam/erl_process.c (`enqueue_later_op` list linking), OTP-29.1.1.
pub(crate) fn enqueue(
    list: &mut LaterOpList,
    later: u64,
    func: fn(*mut ()),
    data: *mut (),
    lop: &mut ErtsThrPrgrLaterOp,
) {
    lop.func = Some(func);
    lop.data = data;
    lop.later = later;
    lop.next = ptr::null_mut();
    let lop = ptr::from_mut(lop);
    // erts `enqueue_later_op` of a node still in this list writes `last->next = lop` after
    // `lop->next = NULL`. When that node is already `last`, the list becomes a self-loop and
    // `handle_thr_prgr_later_op` unlinks past `list_len` (`list_len -= 1` overflow).
    debug_assert!(
        list.first != lop && list.last != lop,
        "enqueue_later_op of a node still in this list"
    );
    if list.last.is_null() {
        list.first = lop;
    } else {
        // SAFETY: `last` is a live caller-owned node still in this list.
        unsafe { (*list.last).next = lop };
    }
    list.last = lop;
    list.list_len += 1;
}

/// `lop->data` of a later-op callback in tests (`parent`/`child` state).
#[cfg(test)]
pub(crate) fn later_data_mut<'a, T>(data: *mut ()) -> &'a mut T {
    debug_assert!(!data.is_null());
    // SAFETY: `data` is the object the test stored as `later_data` and keeps alive until
    // every later op of that test has run.
    unsafe { &mut *data.cast() }
}

/// `awdp` pointer a later-op callback uses to nest `enqueue_later_op`.
#[cfg(test)]
pub(crate) fn aux_work_from_ptr(
    awdp: *mut super::AuxWorkLater,
) -> &'static mut super::AuxWorkLater {
    debug_assert!(!awdp.is_null());
    // SAFETY: `awdp` is the `UnsafeCell` the test thread owns for the drain; erts
    // `enqueue_later_op` from `lop->func` mutates the same `ErtsAuxWorkData`.
    unsafe { &mut *awdp }
}

/// `ThrProgress` pointer stored next to a test later-op node.
#[cfg(test)]
pub(crate) fn progress_from_ptr(
    progress: *const super::ThrProgress,
) -> &'static super::ThrProgress {
    debug_assert!(!progress.is_null());
    // SAFETY: `progress` is the `Arc` the test thread holds until unregister.
    unsafe { &*progress }
}

/// Walk `first`/`next` and check it against `list_len`/`last` (tprof-like drain invariant).
#[cfg(test)]
pub(crate) fn list_len_matches_chain(list: &LaterOpList) -> bool {
    let mut n = 0usize;
    let mut p = list.first;
    let mut last = ptr::null_mut();
    while !p.is_null() {
        n = n.saturating_add(1);
        last = p;
        // SAFETY: `p` is a live node in this list; stop if a cycle would overflow the count.
        p = unsafe { (*p).next };
        if n > list.list_len.saturating_add(1) {
            return false;
        }
    }
    n == list.list_len && last == list.last
}

/// Port of the `awdp->later_op.first = lop->next` unlink in `handle_thr_prgr_later_op`.
fn unlink_first(list: &mut LaterOpList) -> *mut ErtsThrPrgrLaterOp {
    debug_assert!(!list.first.is_null());
    let lop = list.first;
    // SAFETY: `first` is a live node; `next` is either null or the next live node.
    unsafe {
        list.first = (*lop).next;
        if list.first.is_null() {
            list.last = ptr::null_mut();
        }
        list.list_len -= 1;
    }
    lop
}

/// Load `func`/`data` then call, so `func` may free the node (erts `lop->func(lop->data)`).
fn exec(lop: *mut ErtsThrPrgrLaterOp) {
    debug_assert!(!lop.is_null());
    // SAFETY: `lop` was just unlinked and is still the live caller-owned node. `func` and
    // `data` are copied before the call; `func` may free the object that contains `lop`.
    unsafe {
        let func = (*lop).func;
        let data = (*lop).data;
        func.expect("enqueue_later_op filled func")(data);
    }
}

/// Arguments of `enqueue_later_op` moved to a normal scheduler via
/// `erts_schedule_misc_aux_work` (erl_process.c: dirty / non-scheduler callers).
#[derive(Debug)]
pub(crate) struct LaterOpArgs {
    pub func: fn(*mut ()),
    pub data: *mut (),
    pub lop: *mut ErtsThrPrgrLaterOp,
    pub size: Option<usize>,
}

// SAFETY: the pointers are the same caller-owned node and `data` erts passes through
// `erts_schedule_misc_aux_work` onto a normal scheduler, which then enqueues them.
unsafe impl Send for LaterOpArgs {}

impl LaterOpArgs {
    /// Link this deferred node into the scheduler's later-op list (`enqueue_later_op`).
    pub(crate) fn enqueue(self, list: &mut LaterOpList, later: u64) {
        debug_assert!(!self.lop.is_null());
        // SAFETY: `lop` is the live caller-owned node stored when this `LaterOpArgs` was built.
        enqueue(list, later, self.func, self.data, unsafe { &mut *self.lop });
    }
}

#[cfg(all(test, target_os = "macos"))]
mod darwin_event_tests {
    use super::{DarwinEvent, EVENT_OFF_WAITER_SELECT};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[test]
    fn timed_select_checks_a_pending_set_before_zero_timeout() {
        let event = DarwinEvent::new();
        assert!(!event.twait(Duration::ZERO));
        event.signal();
        assert!(event.twait(Duration::ZERO));
    }

    #[test]
    fn timed_select_wakes_through_the_pipe() {
        let event = Arc::new(DarwinEvent::new());
        event.prepare_timed();
        let notifier_event = Arc::clone(&event);
        let notifier = std::thread::spawn(move || {
            while notifier_event.state.load(Ordering::SeqCst) != EVENT_OFF_WAITER_SELECT {
                std::thread::yield_now();
            }
            notifier_event.signal();
        });

        assert!(event.twait(Duration::from_secs(1)));
        notifier.join().expect("event notifier thread");
    }

    #[test]
    fn timed_select_returns_on_timeout() {
        let event = DarwinEvent::new();
        assert!(!event.twait(Duration::from_millis(2)));
    }
}
