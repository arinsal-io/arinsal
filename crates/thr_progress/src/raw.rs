//! Intrusive later-op list: caller-owned nodes, first/last/list_len.
//!
//! Port of erts/emulator/beam/erl_thr_progress.h (`ErtsThrPrgrLaterOp`) and
//! erl_process.c (`enqueue_later_op`, `handle_thr_prgr_later_op`), OTP-29.1.1.
//! Darwin's timed event raw operations port `erts/lib_src/pthread/ethr_event.c` (`wait__`,
//! `setup_nonblocking_pipe`) and `erts/include/internal/pthread/ethr_event.h` (`ethr_event_set__`).
//! Every `unsafe` of the later-op links and Darwin event lives here.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::cell::{RefCell, UnsafeCell};
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

#[cfg(not(target_os = "macos"))]
use rustix::thread::futex;

use super::{
    BC_FLG_NOT_BLOCKING, INTRNL, LFLG_NO_LEADER, MANAGED_OF, ManagedThread, Misc, Slot, TPD,
    ThrPrgrData, ThrProgress, UNMANAGED_BLOCKING, UNMANAGED_TPD, UNMANAGED_WAKEUP_BM_BITS,
    UnmanagedRefc, UnmanagedRegistration, UnmanagedTpd, UnmanagedWakeupData, VAL_WAITING,
    WAKEUP_DATA_SIZE, WakeupData,
};

type Callback = unsafe fn(*mut c_void);

/// The callback argument and function pointers copied into a thread-progress slot.
// Port of erts/emulator/beam/erl_thr_progress.h (ErtsThrPrgrCallbacks), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct ErtsThrPrgrCallbacks {
    /// The callback's thread-owned state.
    pub arg: *mut c_void,
    /// Wake the thread.
    pub wakeup: Option<Callback>,
    /// Publish that a managed thread is about to wait.
    pub prepare_wait: Option<Callback>,
    /// Wait until a managed thread is woken.
    pub wait: Option<Callback>,
    /// Finish a managed thread's wait.
    pub finalize_wait: Option<Callback>,
}

impl ErtsThrPrgrCallbacks {
    const EMPTY: Self = Self {
        arg: ptr::null_mut(),
        wakeup: None,
        prepare_wait: None,
        wait: None,
        finalize_wait: None,
    };

    /// Build an unmanaged thread's wakeup record.
    pub const fn unmanaged(arg: *mut c_void, wakeup: Callback) -> Self {
        Self {
            arg,
            wakeup: Some(wakeup),
            ..Self::EMPTY
        }
    }

    fn wakeup(&self) {
        // SAFETY: Registration establishes the callback and its argument's lifetime.
        unsafe { self.wakeup.expect("registered wakeup")(self.arg) }
    }

    pub(super) fn prepare_wait(&self) {
        // SAFETY: The registering thread supplied this callback for its own wait.
        unsafe { self.prepare_wait.expect("registered prepare_wait")(self.arg) }
    }

    pub(super) fn wait(&self) {
        // SAFETY: The registering thread supplied this callback for its own wait.
        unsafe { self.wait.expect("registered wait")(self.arg) }
    }

    pub(super) fn finalize_wait(&self) {
        // SAFETY: The registering thread supplied this callback for its own wait.
        unsafe { self.finalize_wait.expect("registered finalize_wait")(self.arg) }
    }
}

type CallbackSlot = UnsafeCell<ErtsThrPrgrCallbacks>;

#[repr(C)]
struct InternalHeader {
    misc: Misc,
    umrefc: [UnmanagedRefc; 2],
    thr: *const Slot,
    managed: WakeupTable<AtomicU32>,
    unmanaged: WakeupTable<UnmanagedWakeupHeader>,
}

#[repr(C)]
struct WakeupTable<Data> {
    no: u32,
    callbacks: *const CallbackSlot,
    data: [*mut Data; WAKEUP_DATA_SIZE],
}

impl<Data> WakeupTable<Data> {
    fn callback(&self, id: usize) -> *mut ErtsThrPrgrCallbacks {
        assert!(id < self.no as usize);
        // SAFETY: The callback region has exactly `no` initialized cells.
        unsafe { (*self.callbacks.add(id)).get() }
    }
}

#[repr(C)]
struct UnmanagedWakeupHeader {
    len: AtomicU32,
    high_size: u32,
    low_size: u32,
    high: *const AtomicU32,
    low: *const AtomicU32,
}

/// The cache-aligned allocation of `erts_thr_progress_init`, erl_thr_progress.c, OTP-29.1.1.
pub(super) struct Internal {
    base: NonNull<u8>,
    layout: Layout,
}

// SAFETY: The allocation remains stable when its owner moves, and Drop owns every entry.
unsafe impl Send for Internal {}
// SAFETY: Each registrant writes its own callback record before publication. The unmanaged
// argument is atomic once published. Other shared writes use atomics.
unsafe impl Sync for Internal {}

impl Internal {
    pub(super) fn new(schedulers: usize, managed: usize, unmanaged: usize) -> Self {
        let managed_count = u32::try_from(managed).expect("managed thread count fits in u32");
        let unmanaged_count = u32::try_from(unmanaged).expect("unmanaged thread count fits in u32");
        let schedulers = u32::try_from(schedulers).expect("scheduler count fits in u32");
        let cache_aligned = |size| Layout::from_size_align(size, 64).unwrap().pad_to_align();
        let callbacks_layout = Layout::array::<CallbackSlot>(managed + unmanaged).unwrap();
        let managed_wakeup_stride =
            cache_aligned(Layout::array::<AtomicU32>(managed + 1).unwrap().size()).size();
        let low = unmanaged.div_ceil(UNMANAGED_WAKEUP_BM_BITS).max(1);
        let high = low.div_ceil(UNMANAGED_WAKEUP_BM_BITS);
        let unmanaged_wakeup_stride = cache_aligned(
            Layout::new::<UnmanagedWakeupHeader>()
                .extend(Layout::array::<AtomicU32>(high + low).unwrap())
                .unwrap()
                .0
                .size(),
        )
        .size();

        let (layout, thr) = Layout::new::<InternalHeader>()
            .extend(Layout::array::<Slot>(managed).unwrap())
            .unwrap();
        let (layout, callbacks) = layout
            .extend(cache_aligned(callbacks_layout.size()))
            .unwrap();
        let (layout, managed_wakeup) = layout
            .extend(cache_aligned(managed_wakeup_stride * WAKEUP_DATA_SIZE))
            .unwrap();
        let (layout, unmanaged_wakeup) = layout
            .extend(cache_aligned(unmanaged_wakeup_stride * WAKEUP_DATA_SIZE))
            .unwrap();
        let layout = layout.pad_to_align();

        // SAFETY: The nonempty layout includes an aligned header even with no threads.
        let base =
            NonNull::new(unsafe { alloc(layout) }).unwrap_or_else(|| handle_alloc_error(layout));
        let internal = Self { base, layout };
        let thr = internal.at::<Slot>(thr);
        let callbacks_ptr = internal.at::<CallbackSlot>(callbacks);
        let managed_data = std::array::from_fn(|ix| {
            internal.at::<AtomicU32>(managed_wakeup + ix * managed_wakeup_stride)
        });
        let unmanaged_data = std::array::from_fn(|ix| {
            internal.at::<UnmanagedWakeupHeader>(unmanaged_wakeup + ix * unmanaged_wakeup_stride)
        });
        // SAFETY: The regions were laid out for these exact types and counts. No view has
        // escaped. Each pointer is initialized before it can be read or dropped.
        unsafe {
            internal.at::<InternalHeader>(0).write(InternalHeader {
                misc: Misc {
                    lflgs: AtomicU32::new(LFLG_NO_LEADER),
                    block_count: AtomicU32::new(BC_FLG_NOT_BLOCKING | managed_count),
                    blocker_event: AtomicPtr::new(ptr::null_mut()),
                    pref_wakeup_used: AtomicU32::new(0),
                    managed_count: AtomicU32::new(0),
                    managed_id: AtomicU32::new(schedulers),
                    unmanaged_next: AtomicU32::new(0),
                    chk_next_ix: 0,
                    umrefc_waiting: std::sync::atomic::AtomicI32::new(-1),
                    umrefc_current: AtomicU32::new(0),
                },
                umrefc: std::array::from_fn(|_| UnmanagedRefc(AtomicUsize::new(0))),
                thr,
                managed: WakeupTable {
                    no: managed_count,
                    callbacks: callbacks_ptr,
                    data: managed_data,
                },
                unmanaged: WakeupTable {
                    no: unmanaged_count,
                    callbacks: callbacks_ptr.add(managed),
                    data: unmanaged_data,
                },
            });
            for id in 0..managed {
                thr.add(id).write(Slot(AtomicU64::new(0)));
            }
            for id in 0..managed + unmanaged {
                callbacks_ptr
                    .add(id)
                    .write(UnsafeCell::new(ErtsThrPrgrCallbacks::EMPTY));
            }
            for data in managed_data {
                for index in 0..=managed {
                    data.add(index).write(AtomicU32::new(0));
                }
            }
            for header in unmanaged_data {
                let bitmap = header.add(1).cast::<AtomicU32>();
                header.write(UnmanagedWakeupHeader {
                    len: AtomicU32::new(0),
                    high_size: high as u32,
                    low_size: low as u32,
                    high: bitmap,
                    low: bitmap.add(high),
                });
                for index in 0..high + low {
                    bitmap.add(index).write(AtomicU32::new(0));
                }
            }
        }
        internal
    }

    fn at<T>(&self, offset: usize) -> *mut T {
        self.base.as_ptr().wrapping_add(offset).cast()
    }

    fn header(&self) -> &InternalHeader {
        // SAFETY: Offset zero is occupied by the initialized header for the allocation's life.
        unsafe { &*self.at(0) }
    }

    pub(super) fn misc(&self) -> &Misc {
        &self.header().misc
    }

    pub(super) fn umrefc(&self, ix: usize) -> &AtomicUsize {
        &self.header().umrefc[ix].0
    }

    pub(super) fn confirmations(&self) -> &[Slot] {
        let header = self.header();
        // SAFETY: This region has one initialized Slot per managed thread.
        unsafe { std::slice::from_raw_parts(header.thr, header.managed.no as usize) }
    }

    pub(super) fn managed_callbacks(&self, id: usize) -> &ErtsThrPrgrCallbacks {
        let slot = self.header().managed.callback(id);
        // SAFETY: The owner has copied its record, or the managed registration barrier
        // has published it to the calling thread. The record is immutable from then on.
        unsafe { &*slot }
    }

    // Port of erts/emulator/beam/erl_thr_progress.c (wakeup_managed), OTP-29.1.1.
    pub(super) fn wakeup_managed(&self, id: usize) {
        self.managed_callbacks(id).wakeup();
    }

    // Port of erts/emulator/beam/erl_thr_progress.c (wakeup_unmanaged), OTP-29.1.1.
    pub(super) fn wakeup_unmanaged(&self, id: usize) {
        let slot = self.header().unmanaged.callback(id);
        // SAFETY: Unmanaged wakeup requests are only issued by the unit tests, which
        // register before starting the managed thread. Only arg can change after that.
        // Registration guarantees
        // the callback can run with the loaded argument, including NULL after unregister.
        unsafe {
            let arg = AtomicPtr::from_ptr(&raw mut (*slot).arg).load(Ordering::Relaxed);
            (*slot).wakeup.expect("registered wakeup")(arg);
        }
    }

    pub(super) fn clear_unmanaged_callback_arg(&self, id: usize) {
        let slot = self.header().unmanaged.callback(id);
        // SAFETY: The pointer field is aligned for atomic pointer accesses and all accesses
        // after the initial copy use that atomic representation.
        unsafe {
            AtomicPtr::from_ptr(&raw mut (*slot).arg).store(ptr::null_mut(), Ordering::Relaxed)
        }
    }

    pub(super) fn managed_wakeup(&self, ix: usize) -> WakeupData<'_> {
        let table = &self.header().managed;
        let data = table.data[ix];
        // SAFETY: The indexed region holds its atomic length followed by managed thread IDs.
        unsafe {
            WakeupData {
                len: &*data,
                id: std::slice::from_raw_parts(data.add(1), table.no as usize),
            }
        }
    }

    pub(super) fn unmanaged_wakeup(&self, ix: usize) -> UnmanagedWakeupData<'_> {
        let data = self.header().unmanaged.data[ix];
        // SAFETY: The indexed region holds an initialized header and both bitmap slices,
        // and the header's pointers and lengths were set to those slices at initialization.
        unsafe {
            let header = &*data;
            UnmanagedWakeupData {
                len: &header.len,
                high: std::slice::from_raw_parts(header.high, header.high_size as usize),
                low: std::slice::from_raw_parts(header.low, header.low_size as usize),
            }
        }
    }
}

impl Drop for Internal {
    fn drop(&mut self) {
        // SAFETY: We own the allocation and its fields have no drop glue.
        unsafe { dealloc(self.base.as_ptr(), self.layout) }
    }
}

/// Register a managed thread and wait for every managed callback record to be published.
///
/// # Safety
/// The scheduler ID, when supplied, must uniquely belong to this thread in this domain.
/// Cross-thread users of the callbacks must wait for managed registration to complete.
/// The callbacks must accept their argument for as long as the domain can wake the thread.
// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_register_managed_thread),
// OTP-29.1.1.
pub unsafe fn register_managed_thread(
    progress: &Arc<ThrProgress>,
    scheduler_id: Option<usize>,
    callbacks: ErtsThrPrgrCallbacks,
    pref_wakeup: bool,
    deep_sleeper: bool,
) -> ManagedThread {
    let misc = progress.intrnl.misc();
    let id = if pref_wakeup && misc.pref_wakeup_used.swap(1, Ordering::Relaxed) == 0 {
        0
    } else if let Some(id) = scheduler_id {
        id
    } else {
        misc.managed_id.fetch_add(1, Ordering::Relaxed) as usize + 1
    };
    assert!(id < progress.managed_no(), "too many managed threads");
    let managed = ManagedThread(Rc::new(RefCell::new(ThrPrgrData {
        progress: Arc::clone(progress),
        id,
        deep_sleeper,
        is_blocking: UNMANAGED_BLOCKING.replace(0),
        leader: false,
        active: true,
        confirmed: 0,
        leader_current: VAL_WAITING,
        leader_next: 0,
        chk_next_ix: 0,
        // erl_thr_progress.c (init_wakeup_request_array): no slot matches its index.
        wakeup_request: std::array::from_fn(|ix| (ix as u64).wrapping_sub(1)),
        leader_umrefc_waiting: -1,
        leader_umrefc_current: 0,
    })));
    TPD.with(|tpd| {
        assert!(
            tpd.borrow_mut().replace(managed.clone()).is_none(),
            "managed thread registered twice"
        );
    });
    MANAGED_OF.with(|of| of.set(Arc::as_ptr(progress) as usize));
    misc.lflgs.fetch_add(1, Ordering::Relaxed);

    debug_assert!(callbacks.wakeup.is_some());
    debug_assert!(callbacks.prepare_wait.is_some());
    debug_assert!(callbacks.wait.is_some());
    debug_assert!(callbacks.finalize_wait.is_some());
    let slot = progress.intrnl.header().managed.callback(id);
    // SAFETY: This thread owns its slot until it publishes the record via managed_count.
    unsafe { slot.write(callbacks) };

    callbacks.prepare_wait();
    let count = misc.managed_count.fetch_add(1, Ordering::AcqRel) as usize + 1;
    if count != progress.managed_no() {
        loop {
            callbacks.wait();
            callbacks.prepare_wait();
            if misc.managed_count.load(Ordering::Acquire) as usize == progress.managed_no() {
                break;
            }
        }
    } else {
        for registered_id in 0..count {
            if registered_id != id {
                progress.wakeup_managed(registered_id);
            }
        }
    }
    callbacks.finalize_wait();
    managed
}

/// Register a managed thread without scheduler data in the process thread-progress domain.
///
/// # Safety
/// The callback lifetime and publication requirements of [`register_managed_thread`] apply.
pub unsafe fn erts_thr_progress_register_managed_thread(
    callbacks: ErtsThrPrgrCallbacks,
    pref_wakeup: bool,
    deep_sleeper: bool,
) {
    let progress = INTRNL.get().expect("thread progress initialized");
    // SAFETY: There is no scheduler ID. The caller supplies valid callbacks and argument.
    unsafe { register_managed_thread(progress, None, callbacks, pref_wakeup, deep_sleeper) };
}

/// Register an unmanaged thread in a thread-progress domain.
///
/// # Safety
/// The wakeup function must accept its argument concurrently, and must accept null after
/// unregistration. The argument must stay valid for any wakeup already in flight.
// Port of erts/emulator/beam/erl_thr_progress.c (erts_thr_progress_register_unmanaged_thread),
// OTP-29.1.1.
pub unsafe fn register_unmanaged_thread(
    progress: &Arc<ThrProgress>,
    callbacks: ErtsThrPrgrCallbacks,
) -> UnmanagedRegistration {
    assert!(TPD.with(|tpd| tpd.borrow().is_none()));
    assert!(UNMANAGED_TPD.with(|tpd| tpd.borrow().is_none()));
    let id = progress
        .intrnl
        .misc()
        .unmanaged_next
        .fetch_add(1, Ordering::Relaxed) as usize;
    let slot = progress.intrnl.header().unmanaged.callback(id);
    UNMANAGED_TPD.with(|tpd| {
        *tpd.borrow_mut() = Some(UnmanagedTpd {
            progress: Arc::clone(progress),
            id,
            wakeup_request: std::array::from_fn(|ix| (ix as u64).wrapping_sub(1)),
        });
    });
    debug_assert!(callbacks.wakeup.is_some());
    // SAFETY: Unmanaged IDs are assigned once. Only the owning thread can publish a
    // request for this slot, after the copy.
    unsafe { slot.write(callbacks) };
    UnmanagedRegistration {
        progress: Arc::clone(progress),
        id,
        _same_thread: std::marker::PhantomData,
    }
}

/// Register an unmanaged thread in the process thread-progress domain.
///
/// # Safety
/// The callback lifetime requirements of [`register_unmanaged_thread`] apply.
pub unsafe fn erts_thr_progress_register_unmanaged_thread(
    callbacks: ErtsThrPrgrCallbacks,
) -> UnmanagedRegistration {
    let progress = INTRNL.get().expect("thread progress initialized");
    // SAFETY: The caller supplies a valid wakeup function and argument for this registration.
    unsafe { register_unmanaged_thread(progress, callbacks) }
}

#[cfg(test)]
pub(super) mod test_registrations {
    use super::*;
    use crate::ThreadEvent;
    use crate::tests::{Probe, UNREGISTERED_WAKEUP};
    use std::sync::atomic::AtomicBool;

    pub(crate) fn register_event(
        progress: &Arc<ThrProgress>,
        id: Option<usize>,
        pref_wakeup: bool,
    ) -> ManagedThread {
        unsafe fn wakeup(arg: *mut c_void) {
            // SAFETY: The argument is the registered thread's permanent event.
            unsafe { &*arg.cast::<ThreadEvent>() }.signal();
        }
        unsafe fn wait(arg: *mut c_void) {
            // SAFETY: The argument is the registered thread's permanent event.
            unsafe { &*arg.cast::<ThreadEvent>() }.wait();
        }
        let event = Box::leak(Box::new(ThreadEvent::new()));
        let callbacks = ErtsThrPrgrCallbacks {
            arg: ptr::from_ref(event).cast_mut().cast(),
            wakeup: Some(wakeup),
            prepare_wait: Some(|_| {}),
            wait: Some(wait),
            finalize_wait: Some(|_| {}),
        };
        // SAFETY: Tests give every thread its own slot, and the event outlives the domain.
        unsafe { register_managed_thread(progress, id, callbacks, pref_wakeup, false) }
    }

    pub(crate) fn register_probe(
        progress: &Arc<ThrProgress>,
        probe: &'static Probe,
        id: Option<usize>,
        pref_wakeup: bool,
    ) -> ManagedThread {
        unsafe fn wakeup(arg: *mut c_void) {
            // SAFETY: The argument is the permanent probe supplied at registration.
            unsafe { &*arg.cast::<Probe>() }.event.signal();
        }
        unsafe fn wait(arg: *mut c_void) {
            // SAFETY: The argument is the permanent probe supplied at registration.
            let probe = unsafe { &*arg.cast::<Probe>() };
            probe.waiting.send(()).unwrap();
            probe.event.wait();
        }
        let callbacks = ErtsThrPrgrCallbacks {
            arg: ptr::from_ref(probe).cast_mut().cast(),
            wakeup: Some(wakeup),
            prepare_wait: Some(|_| {}),
            wait: Some(wait),
            finalize_wait: Some(|_| {}),
        };
        // SAFETY: Tests give every thread its own slot, and the probe outlives the domain.
        unsafe { register_managed_thread(progress, id, callbacks, pref_wakeup, true) }
    }

    pub(crate) fn register_unmanaged_probe(
        progress: &Arc<ThrProgress>,
        woke: &'static AtomicBool,
    ) -> UnmanagedRegistration {
        unsafe fn wakeup(arg: *mut c_void) {
            // SAFETY: The argument is null or the permanent test flag.
            if let Some(woke) = unsafe { arg.cast::<AtomicBool>().as_ref() } {
                woke.store(true, Ordering::SeqCst);
            } else {
                UNREGISTERED_WAKEUP.store(true, Ordering::Relaxed);
            }
        }
        let callbacks =
            ErtsThrPrgrCallbacks::unmanaged(ptr::from_ref(woke).cast_mut().cast(), wakeup);
        // SAFETY: The flag outlives outstanding wakeups and wakeup handles null.
        unsafe { register_unmanaged_thread(progress, callbacks) }
    }
}

#[cfg(test)]
#[test]
fn internal_regions_use_erts_cache_line_boundaries() {
    let internal = Internal::new(16, 31, 1025);
    let header = internal.header();
    let base = internal.base.as_ptr().addr();
    let end = base + internal.layout.size();
    let regions = [
        std::ptr::from_ref(&header.misc).addr(),
        std::ptr::from_ref(&header.umrefc[0]).addr(),
        std::ptr::from_ref(&header.umrefc[1]).addr(),
        header.thr.addr(),
        header.managed.callbacks.addr(),
        header.managed.data[0].addr(),
        header.managed.data[1].addr(),
        header.managed.data[2].addr(),
        header.managed.data[3].addr(),
        header.unmanaged.data[0].addr(),
        header.unmanaged.data[1].addr(),
        header.unmanaged.data[2].addr(),
        header.unmanaged.data[3].addr(),
    ];
    assert!(
        regions
            .iter()
            .all(|addr| (*addr % 64 == 0) && (base..end).contains(addr))
    );
    assert!(regions.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(
        internal
            .confirmations()
            .iter()
            .all(|slot| std::ptr::from_ref(slot).addr() % 64 == 0)
    );
    similar_asserts::assert_eq!(internal.managed_wakeup(0).id.len(), 31);
    similar_asserts::assert_eq!(internal.unmanaged_wakeup(0).high.len(), 2);
    similar_asserts::assert_eq!(internal.unmanaged_wakeup(0).low.len(), 33);
}

#[cfg(target_os = "macos")]
use std::pin::Pin;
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
// Port of erts/include/internal/pthread/ethr_event.h:ethr_event, OTP-29.1.1.
#[repr(C)]
pub struct DarwinEvent {
    state: AtomicI32,
    mutex: UnsafeCell<libc::pthread_mutex_t>,
    condition: UnsafeCell<libc::pthread_cond_t>,
    fd: UnsafeCell<[libc::c_int; 2]>,
    fdsets: UnsafeCell<*mut DarwinEventFdSets>,
}

// SAFETY: the pin prevents moving pthread state while live; no borrow of the pipe escapes.
#[cfg(target_os = "macos")]
unsafe impl Send for DarwinEvent {}

// SAFETY: one waiter initializes fd/fdsets before publishing the select-wait state. Signalers
// read only the published write descriptor and use pthread for condvar access.
#[cfg(target_os = "macos")]
unsafe impl Sync for DarwinEvent {}

#[cfg(target_os = "macos")]
impl std::fmt::Debug for DarwinEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DarwinEvent")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

// Port of erts/lib_src/pthread/ethr_event.c:ethr_event_fdsets___, OTP-29.1.1.
#[cfg(target_os = "macos")]
#[repr(C)]
struct DarwinEventFdSets {
    read: *mut libc::fd_set,
    except: *mut libc::fd_set,
    size: usize,
    masks: [libc::c_int; 1],
}

#[cfg(target_os = "macos")]
impl Default for DarwinEvent {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(target_os = "macos")]
impl DarwinEvent {
    /// Port of `ethr_event_init`, erts/lib_src/pthread/ethr_event.c, OTP-29.1.1. The pthread
    /// objects are statically initialized, so the event may move until its first wait.
    pub const fn new() -> Self {
        Self {
            state: AtomicI32::new(EVENT_OFF),
            mutex: UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER),
            condition: UnsafeCell::new(libc::PTHREAD_COND_INITIALIZER),
            fd: UnsafeCell::new([-1; 2]),
            fdsets: UnsafeCell::new(ptr::null_mut()),
        }
    }

    /// Port of `ethr_event_prepare_timed` and `wait__`'s lazy pipe setup,
    /// erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub(super) fn prepare_timed(self: Pin<&Self>) {
        // SAFETY: only the event's sole waiter can lazily prepare it, before publishing
        // EVENT_OFF_WAITER_SELECT; a pre-prepared event is never mutated here.
        unsafe {
            if (*self.fd.get())[0] == -1 {
                *self.fd.get() = open_event_pipe();
                *self.fdsets.get() = DarwinEventFdSets::new((*self.fd.get())[0]);
            }
        }
    }

    /// Port of `ethr_event_reset__`, erts/include/internal/pthread/ethr_event.h, OTP-29.1.1.
    pub fn reset(&self) {
        self.state.store(EVENT_OFF, Ordering::SeqCst);
    }

    /// Port of `ethr_event_set__`, erts/include/internal/pthread/ethr_event.h, OTP-29.1.1.
    pub fn signal(self: Pin<&Self>) {
        let previous = self.state.swap(EVENT_ON, Ordering::SeqCst);
        if previous == EVENT_OFF_WAITER_SELECT {
            // SAFETY: the waiter assigned this descriptor before publishing select-wait state.
            let write = unsafe { (*self.fd.get())[1] };
            signal_event_pipe(write);
        } else if previous == EVENT_OFF_WAITER {
            // SAFETY: the pinned event owns initialized pthread objects.
            unsafe {
                check_event_result(
                    "pthread_mutex_lock",
                    libc::pthread_mutex_lock(self.mutex.get()),
                );
                check_event_result(
                    "pthread_cond_signal",
                    libc::pthread_cond_signal(self.condition.get()),
                );
                check_event_result(
                    "pthread_mutex_unlock",
                    libc::pthread_mutex_unlock(self.mutex.get()),
                );
            }
        }
    }

    /// Port of `wait__`'s indefinite pthread-condvar path,
    /// erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub fn wait(self: Pin<&Self>) {
        let state = self.state.load(Ordering::SeqCst);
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

        // SAFETY: the pinned event owns initialized pthread objects, and the same thread
        // locks, waits on, and unlocks the mutex.
        unsafe {
            check_event_result(
                "pthread_mutex_lock",
                libc::pthread_mutex_lock(self.mutex.get()),
            );
            while self.state.load(Ordering::Relaxed) != EVENT_ON {
                check_event_result(
                    "pthread_cond_wait",
                    libc::pthread_cond_wait(self.condition.get(), self.mutex.get()),
                );
            }
            std::sync::atomic::fence(Ordering::Acquire);
            check_event_result(
                "pthread_mutex_unlock",
                libc::pthread_mutex_unlock(self.mutex.get()),
            );
        }
    }

    /// Port of `ethr_event_swait` in erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub fn swait(self: Pin<&Self>, spincount: i32) {
        if !event_spin(spincount, || self.state.load(Ordering::Relaxed) == EVENT_ON) {
            self.wait();
        }
    }

    /// Port of the Darwin `select` path in `wait__` (including `restart_select` with
    /// `ERTS_USE_PREMATURE_TIMEOUT`), erts/lib_src/pthread/ethr_event.c:540-663, OTP-29.1.1.
    pub(crate) fn twait(self: Pin<&Self>, timeout: std::time::Duration) -> crate::WaitResult {
        let mut state = self.state.load(Ordering::SeqCst);
        if state == EVENT_ON {
            return crate::WaitResult::Signaled;
        }
        if timeout.is_zero() {
            return crate::WaitResult::TimedOut;
        }

        let start = std::time::Instant::now();
        self.prepare_timed();
        // SAFETY: the sole waiter prepared both fields and they remain live with the event.
        let (fd, fdsets) = unsafe { ((*self.fd.get())[0], *self.fdsets.get()) };

        loop {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return crate::WaitResult::TimedOut;
            }
            drain_event_pipe(fd);

            if state == EVENT_OFF_WAITER_SELECT {
                state = self.state.load(Ordering::SeqCst);
                if state == EVENT_ON {
                    return crate::WaitResult::Signaled;
                }
            } else {
                match self.state.compare_exchange(
                    state,
                    EVENT_OFF_WAITER_SELECT,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => {}
                    Err(EVENT_ON) => return crate::WaitResult::Signaled,
                    Err(actual) => assert_eq!(actual, state),
                }
            }

            // SAFETY: the sole waiter owns the initialized fd sets across this select call.
            let res = unsafe { DarwinEventFdSets::select(fdsets, fd, remaining) };
            state = self.state.load(Ordering::SeqCst);
            if state == EVENT_ON {
                return crate::WaitResult::Signaled;
            }
            // ERTS_USE_PREMATURE_TIMEOUT: restart_select verifies elapsed >= timeout.
            if res == crate::WaitResult::TimedOut {
                continue;
            }
            return res;
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for DarwinEvent {
    // Port of erts/lib_src/pthread/ethr_event.c:ethr_event_destroy, OTP-29.1.1.
    fn drop(&mut self) {
        // SAFETY: the event is uniquely owned here, including its optional fdset and descriptors.
        unsafe {
            let [read, write] = *self.fd.get_mut();
            if read != -1 {
                libc::close(read);
                libc::close(write);
            }
            libc::free((*self.fdsets.get_mut()).cast());
            check_event_result(
                "pthread_mutex_destroy",
                libc::pthread_mutex_destroy(self.mutex.get()),
            );
            check_event_result(
                "pthread_cond_destroy",
                libc::pthread_cond_destroy(self.condition.get()),
            );
        }
    }
}

#[cfg(target_os = "macos")]
fn check_event_result(operation: &str, result: libc::c_int) {
    if result != 0 {
        fatal_event_error_with(operation, std::io::Error::from_raw_os_error(result));
    }
}

#[cfg(target_os = "macos")]
impl DarwinEventFdSets {
    // Port of the Darwin fd-set allocation in setup_nonblocking_pipe, OTP-29.1.1.
    fn new(fd: libc::c_int) -> *mut Self {
        let bits_per_mask = std::mem::size_of::<libc::c_int>() * 8;
        let masks_per_set = (fd as usize + bits_per_mask) / bits_per_mask;
        let min_set_masks =
            std::mem::size_of::<libc::fd_set>() / std::mem::size_of::<libc::c_int>();
        let masks_per_set = masks_per_set.max(min_set_masks);
        let size = masks_per_set * 2 * size_of::<libc::c_int>();
        let allocation_size = size_of::<Self>() + size - size_of::<libc::c_int>();
        // SAFETY: the C-sized allocation includes storage for both trailing sets.
        let fdsets = unsafe { libc::malloc(allocation_size).cast::<Self>() };
        if fdsets.is_null() {
            check_event_result("malloc", libc::ENOMEM);
        }

        // SAFETY: the allocation is aligned and has room for the header and both sets.
        unsafe {
            let masks = ptr::addr_of_mut!((*fdsets).masks).cast::<libc::c_int>();
            (*fdsets).read = masks.cast();
            (*fdsets).except = masks.add(masks_per_set).cast();
            (*fdsets).size = size;
        }
        fdsets
    }

    /// Port of the timeout conversion and `select` call in Darwin `wait__`,
    /// erts/lib_src/pthread/ethr_event.c:556-644, OTP-29.1.1.
    unsafe fn select(
        fdsets: *mut Self,
        fd: libc::c_int,
        timeout: std::time::Duration,
    ) -> crate::WaitResult {
        const MAX_SELECT_SECONDS: u128 = 31 * 24 * 60 * 60 - 1;
        const MICROS_PER_SECOND: u128 = 1_000_000;

        let timeout_us = timeout.as_nanos().div_ceil(1_000);
        let timeout_us = timeout_us - premature_timeout_us(timeout_us);
        let timeout_seconds = timeout_us / MICROS_PER_SECOND;
        let (tv_sec, tv_usec, select_timeout_res) = if timeout_seconds <= MAX_SELECT_SECONDS {
            (
                timeout_seconds,
                timeout_us % MICROS_PER_SECOND,
                crate::WaitResult::TimedOut,
            )
        } else {
            (MAX_SELECT_SECONDS, 0, crate::WaitResult::Interrupted)
        };
        let select_timeout = libc::timeval {
            tv_sec: libc::time_t::try_from(tv_sec).expect("31-day select timeout fits time_t"),
            tv_usec: libc::suseconds_t::try_from(tv_usec)
                .expect("microsecond remainder fits suseconds_t"),
        };

        // ethr_event.c is compiled with _DARWIN_UNLIMITED_SELECT, so its select takes fd sets
        // past FD_SETSIZE; rustix calls that variant (select$DARWIN_EXTSN). The pipe can lie
        // past FD_SETSIZE when the emulator starts with over 1024 files open.
        let select_timeout = rustix::event::Timespec {
            tv_sec: select_timeout.tv_sec,
            tv_nsec: i64::from(select_timeout.tv_usec) * 1_000,
        };
        // SAFETY: the allocation gives the sole waiter two nonoverlapping fd sets sized for fd,
        // as `c_int` masks, which on Darwin have the layout of rustix's `FdSetElement`.
        let result = unsafe {
            let n = (*fdsets).size / (2 * size_of::<libc::c_int>());
            let read = (*fdsets).read;
            let except = (*fdsets).except;
            for set in [read, except] {
                let masks = set.cast::<libc::c_int>();
                masks.write_bytes(0, n);
                let masks = std::slice::from_raw_parts_mut(masks, n);
                set_fd(masks, fd as usize, libc::c_int::BITS as usize);
            }
            rustix::event::select(
                fd + 1,
                Some(std::slice::from_raw_parts_mut(read.cast(), n)),
                None,
                Some(std::slice::from_raw_parts_mut(except.cast(), n)),
                Some(&select_timeout),
            )
        };
        match result {
            Ok(0) => select_timeout_res,
            Ok(_) | Err(rustix::io::Errno::INTR) => crate::WaitResult::Interrupted,
            Err(error) => fatal_event_error_with("select", error.into()),
        }
    }
}

// Port of erts/lib_src/pthread/ethr_event.c:setup_nonblocking_pipe, OTP-29.1.1.
#[cfg(target_os = "macos")]
fn open_event_pipe() -> [libc::c_int; 2] {
    let mut fd = [-1; 2];
    // SAFETY: `fd` points to two writable c_int slots as required by `pipe`.
    if unsafe { libc::pipe(fd.as_mut_ptr()) } != 0 {
        fatal_event_error("pipe");
    }
    set_nonblocking(fd[0]);
    set_nonblocking(fd[1]);
    fd
}

// Port of the pipe cleanup in erts/lib_src/pthread/ethr_event.c:wait__, OTP-29.1.1.
#[cfg(target_os = "macos")]
fn drain_event_pipe(fd: libc::c_int) {
    let mut buffer = [0_u8; 64];
    loop {
        // SAFETY: the read descriptor is owned by the event and `buffer` is writable.
        let result = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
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

// Port of the event pipe write in erts/include/internal/pthread/ethr_event.h:ethr_event_set__,
// OTP-29.1.1.
#[cfg(target_os = "macos")]
fn signal_event_pipe(fd: libc::c_int) {
    loop {
        // SAFETY: the descriptor belongs to the event and the one-byte buffer is readable.
        let result = unsafe { libc::write(fd, b"!".as_ptr().cast(), 1) };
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

/// Port of `ETHR_FATAL_ERROR__` calls in `wait__` and `setup_nonblocking_pipe`, OTP-29.1.1.
fn fatal_event_error_with(operation: &str, error: std::io::Error) -> ! {
    eprintln!("ethr_event {operation} failed: {error}");
    std::process::abort()
}

/// `ETHR_EVENT_OFF_WAITER__`: off, and the waiter has committed to `FUTEX_WAIT`.
#[cfg(not(target_os = "macos"))]
const FUTEX_EVENT_OFF_WAITER: u32 = -1_i32 as u32;
/// `ETHR_EVENT_OFF__`.
#[cfg(not(target_os = "macos"))]
const FUTEX_EVENT_OFF: u32 = 1;
/// `ETHR_EVENT_ON__`.
#[cfg(not(target_os = "macos"))]
const FUTEX_EVENT_ON: u32 = 0;

/// The Linux futex `ethr_event`: one futex word that is ON, OFF, or OFF with a waiter. A set
/// enters the kernel only when the waiter has committed to sleep.
// Port of erts/include/internal/pthread/ethr_event.h:27-100 (ETHR_LINUX_FUTEX_IMPL__:
// ethr_event, ethr_event_set__, ethr_event_reset__) and erts/lib_src/pthread/ethr_event.c:35-190
// (ethr_event_init, wait__), OTP-29.1.1.
#[cfg(not(target_os = "macos"))]
#[derive(Debug)]
#[repr(transparent)]
pub struct FutexEvent {
    futex: AtomicU32,
}

#[cfg(not(target_os = "macos"))]
impl Default for FutexEvent {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(not(target_os = "macos"))]
impl FutexEvent {
    /// `ethr_event_init`: the event starts off.
    pub const fn new() -> Self {
        Self {
            futex: AtomicU32::new(FUTEX_EVENT_OFF),
        }
    }

    /// `ethr_event_reset__`: `ethr_atomic32_set(OFF)` then `ETHR_MEMORY_BARRIER`.
    pub fn reset(&self) {
        self.futex.store(FUTEX_EVENT_OFF, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    /// `ethr_event_set__`: `ethr_atomic32_xchg_mb(ON)`; `FUTEX_WAKE` one only when the old
    /// value says a waiter sleeps.
    pub fn signal(&self) {
        if self.futex.swap(FUTEX_EVENT_ON, Ordering::SeqCst) == FUTEX_EVENT_OFF_WAITER
            && let Err(error) = futex::wake(&self.futex, futex::Flags::PRIVATE, 1)
        {
            fatal_event_error_with("futex wake", error.into());
        }
    }

    /// `ethr_event_wait`: `wait__(e, 0, -1)`.
    pub fn wait(&self) {
        self.wait__(None);
    }

    /// Port of `ethr_event_swait` in erts/lib_src/pthread/ethr_event.c, OTP-29.1.1.
    pub fn swait(&self, spincount: i32) {
        if !event_spin(spincount, || {
            self.futex.load(Ordering::Relaxed) == FUTEX_EVENT_ON
        }) {
            self.wait__(None);
        }
    }

    /// `ethr_event_twait`: `wait__(e, 0, timeout)`.
    pub(crate) fn twait(&self, timeout: std::time::Duration) -> crate::WaitResult {
        self.wait__(Some(timeout))
    }

    /// `wait__` with `spincount == 0`, the only count `ethr_event_wait`/`ethr_event_twait`
    /// pass: no spin, the timeout counted from the call on the monotonic clock.
    fn wait__(&self, timeout: Option<std::time::Duration>) -> crate::WaitResult {
        let timed = timeout.map(|timeout| (timeout, std::time::Instant::now()));
        let mut val;
        loop {
            val = self.futex.load(Ordering::Relaxed);
            if val == FUTEX_EVENT_ON {
                break;
            }
            let ts = match timed {
                None => None,
                Some((timeout, start)) => {
                    // set_timeout: `time = timeout - (now - start)`, expired at `time <= 0`.
                    let time = timeout.saturating_sub(start.elapsed());
                    if time.is_zero() {
                        val = self.futex.load(Ordering::Relaxed);
                        if val == FUTEX_EVENT_ON {
                            break;
                        }
                        return crate::WaitResult::TimedOut;
                    }
                    Some(futex::Timespec {
                        tv_sec: time.as_secs() as _,
                        tv_nsec: time.subsec_nanos() as _,
                    })
                }
            };
            if val != FUTEX_EVENT_OFF_WAITER {
                match self.futex.compare_exchange(
                    FUTEX_EVENT_OFF,
                    FUTEX_EVENT_OFF_WAITER,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => {}
                    Err(FUTEX_EVENT_ON) => break,
                    Err(actual) => {
                        debug_assert_eq!(actual, FUTEX_EVENT_OFF);
                    }
                }
            }
            match futex::wait(
                &self.futex,
                futex::Flags::PRIVATE,
                FUTEX_EVENT_OFF_WAITER,
                ts.as_ref(),
            ) {
                Ok(()) | Err(rustix::io::Errno::AGAIN) => {}
                Err(rustix::io::Errno::TIMEDOUT) => return crate::WaitResult::TimedOut,
                Err(rustix::io::Errno::INTR) => return crate::WaitResult::Interrupted,
                Err(error) => fatal_event_error_with("futex wait", error.into()),
            }
        }
        // return_event_on: ETHR_MEMBAR(ETHR_LoadLoad|ETHR_LoadStore).
        std::sync::atomic::fence(Ordering::Acquire);
        crate::WaitResult::Signaled
    }
}

// Port of the ETHR_SPIN_BODY loop in erts/lib_src/pthread/ethr_event.c:wait__, OTP-29.1.1.
fn event_spin(spincount: i32, is_on: impl Fn() -> bool) -> bool {
    for iteration in 1..=spincount {
        if is_on() {
            std::sync::atomic::fence(Ordering::Acquire);
            return true;
        }
        std::hint::spin_loop();
        if iteration % 50 == 0 {
            std::thread::yield_now();
        }
    }
    false
}

thread_local! {
    /// Port of erts/emulator/beam/erl_threads.h (`erts_tse_fetch` / `ethr_get_ts_event`).
    static TSE: super::ThreadEvent = super::ThreadEvent::new();
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_fetch`), OTP-29.1.1.
///
/// The thread-local `erts_tse` lives until thread exit (`ethr_get_ts_event`).
pub fn erts_tse_fetch() -> &'static super::ThreadEvent {
    TSE.with(|event| {
        let p = ptr::from_ref(event);
        // SAFETY: `TSE` is this thread's `erts_tse`; erts keeps that object until the
        // thread is gone, so a `'static` borrow is the fetch's lifetime.
        unsafe { &*p }
    })
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_reset`), OTP-29.1.1.
pub fn erts_tse_reset(event: &super::ThreadEvent) {
    event.reset();
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_set`), OTP-29.1.1.
pub fn erts_tse_set(event: &super::ThreadEvent) {
    event.signal();
}

/// Wait for the event to be set, returning zero or `EINTR`.
// Port of erts/emulator/beam/erl_threads.h:2484-2492 (erts_tse_wait), OTP-29.1.1.
pub fn erts_tse_wait(event: &super::ThreadEvent) -> libc::c_int {
    #[cfg(target_os = "macos")]
    {
        event.wait();
        0
    }
    #[cfg(not(target_os = "macos"))]
    {
        if event.event().wait__(None) == crate::WaitResult::Signaled {
            0
        } else {
            libc::EINTR
        }
    }
}

/// Port of erts/emulator/beam/erl_threads.h (`erts_tse_return`), OTP-29.1.1: the thread-local
/// event stays with the thread, as `ethr_leave_ts_event` of a fetch from `ethr_get_ts_event`.
pub fn erts_tse_return(_event: &super::ThreadEvent) {}

/// A process lock waiter link (`lck->queue[ix]`, `wtr->next`, `wtr->prev`): a possibly-null
/// tse, read under the pix lock that guards every write of it.
// Port of erts/emulator/beam/erl_process_lock.c:189-232 (enqueue_waiter, dequeue_waiter),
// OTP-29.1.1.
pub fn proc_lock_waiter_load(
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

/// `erts_atomic_read_nob` followed by `erts_atomic_set_nob` in `erts_thr_progress_unblock`.
pub(crate) fn blocker_event_take(
    slot: &AtomicPtr<super::ThreadEvent>,
) -> Option<&'static super::ThreadEvent> {
    let event = blocker_event_load(slot);
    slot.store(ptr::null_mut(), Ordering::Relaxed);
    event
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
pub fn aux_work_later_mut(later: &UnsafeCell<super::AuxWorkLater>) -> &mut super::AuxWorkLater {
    // SAFETY: `later` is the inline `ErtsAuxWorkData` cell; the scheduler thread that owns
    // this `esdp` is the only mutator (`enqueue_later_op` asserts `esdp && !dirty`).
    unsafe { &mut *later.get() }
}

/// Shared read of the owning scheduler's `AuxWorkLater`.
pub fn aux_work_later_ref(later: &UnsafeCell<super::AuxWorkLater>) -> &super::AuxWorkLater {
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
pub struct ErtsThrPrgrLaterOp {
    /// `later`: the thread-progress value this op waits for.
    pub later: AtomicU64,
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
            later: AtomicU64::new(0),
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
pub enum LaterOpHandle {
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
            let op_later = (*lop).later.load(Ordering::Relaxed);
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
    aux_work.fetch_and(!later_op_flag, Ordering::Relaxed);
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
    lop: *mut ErtsThrPrgrLaterOp,
) {
    // SAFETY: the caller lends unlinked storage with an initialized first atomic word.
    // A retiring wheel timer may still have deadline readers of that word until progress.
    unsafe {
        (&*lop.cast::<AtomicU64>()).store(later, Ordering::Relaxed);
        (&raw mut (*lop).func).write(Some(func));
        (&raw mut (*lop).data).write(data);
        (&raw mut (*lop).next).write(ptr::null_mut());
    }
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
pub struct LaterOpArgs {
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
        enqueue(list, later, self.func, self.data, self.lop);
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
        let event = std::pin::pin!(DarwinEvent::new());
        let event = event.as_ref();
        assert_eq!(event.twait(Duration::ZERO), crate::WaitResult::TimedOut);
        event.signal();
        assert_eq!(event.twait(Duration::ZERO), crate::WaitResult::Signaled);
    }

    #[test]
    fn timed_select_wakes_through_the_pipe() {
        let event = Arc::pin(DarwinEvent::new());
        event.as_ref().prepare_timed();
        let notifier_event = event.clone();
        let notifier = std::thread::spawn(move || {
            while notifier_event.state.load(Ordering::SeqCst) != EVENT_OFF_WAITER_SELECT {
                std::thread::yield_now();
            }
            notifier_event.as_ref().signal();
        });

        assert_eq!(
            event.as_ref().twait(Duration::from_secs(1)),
            crate::WaitResult::Signaled
        );
        notifier.join().expect("event notifier thread");
    }

    #[test]
    fn timed_select_returns_on_timeout() {
        let event = std::pin::pin!(DarwinEvent::new());
        assert_eq!(
            event.as_ref().twait(Duration::from_millis(2)),
            crate::WaitResult::TimedOut
        );
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod futex_event_tests {
    use super::{FUTEX_EVENT_OFF_WAITER, FUTEX_EVENT_ON, FutexEvent};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[test]
    fn timed_wait_checks_a_pending_set_before_zero_timeout() {
        let event = FutexEvent::new();
        assert_eq!(event.twait(Duration::ZERO), crate::WaitResult::TimedOut);
        event.signal();
        assert_eq!(event.twait(Duration::ZERO), crate::WaitResult::Signaled);
        // The event stays set until a reset, as ethr_event does.
        assert_eq!(event.twait(Duration::ZERO), crate::WaitResult::Signaled);
        event.reset();
        assert_eq!(event.twait(Duration::ZERO), crate::WaitResult::TimedOut);
    }

    #[test]
    fn set_wakes_a_committed_waiter() {
        let event = Arc::new(FutexEvent::new());
        let notifier_event = Arc::clone(&event);
        let notifier = std::thread::spawn(move || {
            while notifier_event.futex.load(Ordering::SeqCst) != FUTEX_EVENT_OFF_WAITER {
                std::thread::yield_now();
            }
            notifier_event.signal();
        });
        event.wait();
        assert_eq!(event.futex.load(Ordering::SeqCst), FUTEX_EVENT_ON);
        notifier.join().expect("event notifier thread");
    }

    #[test]
    fn timed_wait_returns_on_timeout() {
        let event = FutexEvent::new();
        assert_eq!(
            event.twait(Duration::from_millis(2)),
            crate::WaitResult::TimedOut
        );
        assert_eq!(event.futex.load(Ordering::SeqCst), FUTEX_EVENT_OFF_WAITER);
    }
}

/// `erts_mtx_t` (`rq->mtx`; the lock of each `p->sig_inq_buffers` slot): an `ethr_mutex` using
/// the platform pthread mutex implementation.
// Port of erts/lib_src/common/ethr_mutex.c (`ethr_mutex_init`, `ethr_mutex_destroy`) and
// erts/include/internal/ethr_mutex.h (`ethr_mutex_lock`, `ethr_mutex_trylock`, `ethr_mutex_unlock`),
// OTP-29.1.1.
// The lock is the first field of `ErtsRunQueue` (erl_process.h) inside `ErtsAlignedRunQueue`.
#[repr(C)]
pub struct RawRqMutex {
    #[cfg(unix)]
    raw: UnsafeCell<libc::pthread_mutex_t>,
    #[cfg(not(unix))]
    raw: parking_lot::Mutex<()>,
}

// SAFETY: mutex operations synchronize concurrent threads.
unsafe impl Send for RawRqMutex {}
// SAFETY: as above.
unsafe impl Sync for RawRqMutex {}

/// Proof that the mutex is held; dropping it is `erts_mtx_unlock`.
pub struct RawRqGuard<'a> {
    mutex: &'a RawRqMutex,
}

impl RawRqMutex {
    /// `erts_mtx_init`.
    pub const fn new() -> Self {
        // PTHREAD_MUTEX_INITIALIZER is POSIX-defined as `pthread_mutex_init(.., NULL)`, the call
        // `ethr_mutex_init` makes.
        #[cfg(unix)]
        let raw = UnsafeCell::new(libc::PTHREAD_MUTEX_INITIALIZER);
        #[cfg(not(unix))]
        let raw = parking_lot::Mutex::new(());
        Self { raw }
    }

    /// `erts_mtx_lock`.
    #[inline]
    pub fn lock(&self) -> RawRqGuard<'_> {
        #[cfg(unix)]
        {
            // SAFETY: `raw` was initialized in `new` and lives as long as `self`.
            let rc = unsafe { libc::pthread_mutex_lock(self.raw.get()) };
            assert_eq!(rc, 0, "pthread_mutex_lock");
        }
        #[cfg(not(unix))]
        std::mem::forget(self.raw.lock());
        RawRqGuard { mutex: self }
    }

    /// `erts_mtx_trylock`: `None` is EBUSY.
    #[inline]
    pub fn try_lock(&self) -> Option<RawRqGuard<'_>> {
        #[cfg(unix)]
        {
            // SAFETY: `raw` was initialized in `new` and lives as long as `self`.
            let rc = unsafe { libc::pthread_mutex_trylock(self.raw.get()) };
            match rc {
                0 => {}
                libc::EBUSY => return None,
                _ => panic!("pthread_mutex_trylock: {rc}"),
            }
        }
        #[cfg(not(unix))]
        std::mem::forget(self.raw.try_lock()?);
        Some(RawRqGuard { mutex: self })
    }

    /// `erts_mtx_unlock` of a lock whose guard was forgotten.
    ///
    /// # Safety
    /// The calling thread locked this mutex and forgot the guard of that lock.
    #[inline]
    pub unsafe fn unlock(&self) {
        drop(RawRqGuard { mutex: self });
    }
}

impl Default for RawRqMutex {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(unix)]
impl Drop for RawRqMutex {
    fn drop(&mut self) {
        // SAFETY: no guard exists (they borrow the mutex) and it was initialized in `new`.
        let rc = unsafe { libc::pthread_mutex_destroy(self.raw.get()) };
        assert_eq!(rc, 0, "pthread_mutex_destroy");
    }
}

impl Drop for RawRqGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: this guard owns the lock it releases.
        unsafe {
            let rc = libc::pthread_mutex_unlock(self.mutex.raw.get());
            assert_eq!(rc, 0, "pthread_mutex_unlock");
        }
        #[cfg(not(unix))]
        // SAFETY: this guard owns the lock whose guard `lock` forgot.
        unsafe {
            self.mutex.raw.force_unlock();
        }
    }
}

/// `erts_mtx_t` paired with the data it protects (a `p->sig_inq_buffers` slot).
// Port of erts/include/internal/ethr_mutex.h (`ethr_mutex`), OTP-29.1.1.
#[repr(C)]
pub struct RqMutex<T> {
    raw: RawRqMutex,
    data: UnsafeCell<T>,
}

// SAFETY: access to `data` is only through a guard, which holds the lock.
unsafe impl<T: Send> Send for RqMutex<T> {}
// SAFETY: as above.
unsafe impl<T: Send> Sync for RqMutex<T> {}

/// The lock held; dropping it is `erts_mtx_unlock`.
pub struct RqGuard<'a, T> {
    _guard: RawRqGuard<'a>,
    data: &'a UnsafeCell<T>,
}

impl<T> RqMutex<T> {
    pub const fn new(data: T) -> Self {
        Self {
            raw: RawRqMutex::new(),
            data: UnsafeCell::new(data),
        }
    }

    /// Initialize the protected fields before publishing the lock.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// `erts_mtx_lock`.
    #[inline]
    pub fn lock(&self) -> RqGuard<'_, T> {
        RqGuard {
            _guard: self.raw.lock(),
            data: &self.data,
        }
    }

    /// `erts_mtx_trylock`: `None` is EBUSY.
    #[inline]
    pub fn try_lock(&self) -> Option<RqGuard<'_, T>> {
        Some(RqGuard {
            _guard: self.raw.try_lock()?,
            data: &self.data,
        })
    }
}

impl<T> std::ops::Deref for RqGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        // SAFETY: `_guard` holds the lock.
        unsafe { &*self.data.get() }
    }
}

impl<T> std::ops::DerefMut for RqGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: `_guard` holds the lock, exclusively.
        unsafe { &mut *self.data.get() }
    }
}

#[cfg(test)]
mod rq_mutex_tests {
    use std::sync::Arc;
    use std::thread;

    use super::RqMutex;

    #[test]
    fn lock_try_lock_and_unlock() {
        let mutex = RqMutex::new(0);
        let mut guard = mutex.lock();
        assert!(mutex.try_lock().is_none());
        *guard = 1;
        drop(guard);

        let guard = mutex.try_lock().expect("unlocked mutex");
        assert_eq!(*guard, 1);
    }

    #[test]
    fn lock_serializes_contended_updates() {
        let mutex = Arc::new(RqMutex::new(0));
        thread::scope(|scope| {
            for _ in 0..4 {
                let mutex = Arc::clone(&mutex);
                scope.spawn(move || {
                    for _ in 0..1_000 {
                        *mutex.lock() += 1;
                    }
                });
            }
        });

        assert_eq!(*mutex.lock(), 4_000);
    }
}
