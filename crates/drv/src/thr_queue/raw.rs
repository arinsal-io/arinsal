#![allow(unsafe_code)]

//! Raw node links for the one-consumer thread queue.
//!
//! Port of erts/emulator/beam/erl_thr_queue.h and erl_thr_queue.c, OTP-29.1.1.

use std::cell::{Cell, UnsafeCell};
use std::marker::PhantomPinned;
use std::pin::Pin;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering, fence};

use super::CleanState;

const MAX_CLEAN_REACHED_HEAD_COUNT: i32 = 100;
const MAX_SCHED_CLEAN_OPS: usize = 50;
const MAX_DEQUEUE_CLEAN_OPS: usize = 3;
const MAX_FINI_DEQ_OPS: usize = 50;
const CACHE_LINE_SIZE: usize = 64;

/// The `notify` callback of `ErtsThrQInit_t`, called with its `arg`.
pub type Notify = unsafe extern "C" fn(*mut ());

/// The default queue callback used when the owner handles notifications itself.
// Port of erts/emulator/beam/erl_thr_queue.c:noop_callback, OTP-29.1.1.
unsafe extern "C" fn noop_notify(_: *mut ()) {}

/// `notify_aux_work`: set MISC and poke its SSI only on the flag transition.
// Port of erts/emulator/beam/erl_process.c:1817-1821 and erts_thr_queue.c:enqueue, OTP-29.1.1.
pub(crate) unsafe extern "C" fn notify_misc_aux_work(arg: *mut ()) {
    // SAFETY: the queue was initialized with the scheduler's permanent SSI.
    let ssi = unsafe { &*arg.cast::<crate::ssi::ErtsSchedulerSleepInfo>() };
    let flag = crate::ssi::ERTS_SSI_AUX_WORK_MISC;
    if ssi.aux_work.load(Ordering::Relaxed) & flag != flag {
        let previous = ssi.aux_work.fetch_or(flag, Ordering::Release);
        if previous & flag != flag {
            crate::ssi::erts_sched_poke(ssi);
        }
    }
}

/// `ErtsThrQElement_t`.
#[repr(C)]
pub struct Element {
    next: AtomicPtr<Element>,
    data: UnsafeCell<*mut ()>,
}

// erl_alloc.c erts_alloc_init: fix_type_sizes[THR_Q_EL_SL] = sizeof(ErtsThrQElement_t).
const _: () = assert!(size_of::<Element>() == arinsal_alloc::typed::THR_Q_EL_SL_SIZE);

impl Element {
    /// Creates an unlinked node; only its eventual queue owner initializes `data`.
    // Port of erts/emulator/beam/erl_thr_queue.c:element_live_alloc, OTP-29.1.1.
    fn empty() -> Self {
        Self {
            next: AtomicPtr::new(ptr::null_mut()),
            data: UnsafeCell::new(ptr::null_mut()),
        }
    }
}

#[repr(C)]
struct TailData {
    marker: Element,
    last: AtomicPtr<Element>,
    unmanaged_refc: [AtomicUsize; 2],
    unmanaged_refc_ix: AtomicU32,
    live: Live,
    _thr_prgr_clean_scheduled: AtomicU32,
    arg: *mut (),
    notify: Notify,
}

#[repr(align(64))]
struct TailLine(TailData);

#[repr(C)]
#[derive(Clone, Copy)]
struct NextCleanup {
    thr_progress: u64,
    thr_progress_reached: i32,
    unmanaged_refc_ix: i32,
    unref_end: *mut Element,
}

/// `ErtsThrQLive_t`: the expected lifetime of a queue or of its elements.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErtsThrQLive {
    /// `ERTS_THR_Q_LIVE_UNDEF`.
    Undef = 0,
    /// `ERTS_THR_Q_LIVE_SHORT`.
    Short = 1,
    /// `ERTS_THR_Q_LIVE_LONG`.
    Long = 2,
}

type Live = ErtsThrQLive;

/// `ErtsThrQInit_t`.
#[derive(Clone, Copy, Debug)]
pub struct ErtsThrQInit {
    /// `live.queue`.
    pub live_queue: ErtsThrQLive,
    /// `live.objects`.
    pub live_objects: ErtsThrQLive,
    /// `arg` passed to `notify`.
    pub arg: *mut (),
    /// `notify`; `None` is `noop_callback`.
    pub notify: Option<Notify>,
    /// `auto_finalize_dequeue`: cleanup frees retired elements itself; otherwise the consumer
    /// collects them with [`ErtsThrQ::get_finalize_dequeue_data`].
    pub auto_finalize_dequeue: bool,
}

impl Default for ErtsThrQInit {
    /// `ERTS_THR_Q_INIT_DEFAULT`.
    fn default() -> Self {
        Self {
            live_queue: ErtsThrQLive::Undef,
            live_objects: ErtsThrQLive::Short,
            arg: ptr::null_mut(),
            notify: None,
            auto_finalize_dequeue: true,
        }
    }
}

/// `ErtsThrQPrepEnQ_t`: an element allocated by [`ErtsThrQ::prepare_enqueue`] and consumed by
/// [`ErtsThrQ::enqueue_prepared`].
#[derive(Debug)]
pub struct ErtsThrQPrepEnQ(ptr::NonNull<Element>);

/// `ErtsThrQFinDeQ_t`: retired elements of a queue without automatic dequeue finalization,
/// freed by [`erts_thr_q_finalize_dequeue`] on the thread that runs it.
#[derive(Debug)]
pub struct ErtsThrQFinDeQ {
    start: *mut Element,
    end: *mut Element,
}

impl Default for ErtsThrQFinDeQ {
    fn default() -> Self {
        Self::new()
    }
}

impl ErtsThrQFinDeQ {
    /// An empty chain (`erts_thr_q_finalize_dequeue_state_init`).
    // Port of erts/emulator/beam/erl_thr_queue.c:625 (erts_thr_q_finalize_dequeue_state_init),
    // OTP-29.1.1.
    pub const fn new() -> Self {
        Self {
            start: ptr::null_mut(),
            end: ptr::null_mut(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DequeueFinalize {
    automatic: i32,
    start: *mut Element,
    end: *mut Element,
}

#[repr(C)]
struct Head {
    head: AtomicPtr<Element>,
    live: Live,
    first: Cell<*mut Element>,
    unref_end: Cell<*mut Element>,
    clean_reached_head_count: Cell<i32>,
    deq_fini: Cell<DequeueFinalize>,
    next: Cell<NextCleanup>,
    used_marker: Cell<i32>,
    arg: *mut (),
    notify: Notify,
}

#[repr(C)]
struct QueueState {
    finalizing: Cell<i32>,
    live: Live,
    blk: *mut (),
}

/// `ErtsThrQ_t`: cache-line-separated producer tail and consumer-owned cleanup state.
#[repr(C, align(64))]
pub struct ErtsThrQ {
    tail: TailLine,
    head: Head,
    q: QueueState,
    _pin: PhantomPinned,
}

// SAFETY: producer-visible state is atomic; consumer state is accessed only by the designated
// queue consumer, the same external single-consumer condition required by `erl_thr_queue.c`.
unsafe impl Send for ErtsThrQ {}
// SAFETY: as for `Send`; shared producer calls access atomic links and callbacks, while one queue
// owner accesses the consumer state.
unsafe impl Sync for ErtsThrQ {}
// SAFETY: payloads are transferred through the atomic MPSC links and returned once to the
// designated consumer. The queue is not exposed outside the scheduler crate.
unsafe impl<T: Send> Send for super::ThrQueue<T> {}
// SAFETY: producers publish `Send` payloads; only the queue's selected scheduler drains it.
unsafe impl<T: Send> Sync for super::ThrQueue<T> {}

const _: () = assert!(std::mem::align_of::<TailLine>() == CACHE_LINE_SIZE);
const _: () = assert!(std::mem::size_of::<TailLine>().is_multiple_of(CACHE_LINE_SIZE));

impl ErtsThrQ {
    /// Builds the pinned queue header and initializes the embedded marker.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_initialize, OTP-29.1.1.
    pub fn new(qi: &ErtsThrQInit) -> Pin<Box<Self>> {
        let mut queue = Box::pin(Self::unlinked(qi));
        queue.as_mut().initialize_marker();
        queue
    }

    /// Build the queue header before placing it at its permanent address.
    // Port of erts/emulator/beam/erl_thr_queue.c:116 (erts_thr_q_initialize), OTP-29.1.1.
    pub fn unlinked(qi: &ErtsThrQInit) -> Self {
        let notify = qi.notify.unwrap_or(noop_notify);
        Self {
            tail: TailLine(TailData {
                marker: Element::empty(),
                last: AtomicPtr::new(ptr::null_mut()),
                unmanaged_refc: [AtomicUsize::new(0), AtomicUsize::new(0)],
                unmanaged_refc_ix: AtomicU32::new(0),
                live: qi.live_objects,
                _thr_prgr_clean_scheduled: AtomicU32::new(0),
                arg: qi.arg,
                notify,
            }),
            head: Head {
                head: AtomicPtr::new(ptr::null_mut()),
                live: qi.live_objects,
                first: Cell::new(ptr::null_mut()),
                unref_end: Cell::new(ptr::null_mut()),
                clean_reached_head_count: Cell::new(0),
                deq_fini: Cell::new(DequeueFinalize {
                    automatic: i32::from(qi.auto_finalize_dequeue),
                    start: ptr::null_mut(),
                    end: ptr::null_mut(),
                }),
                next: Cell::new(NextCleanup {
                    thr_progress: crate::thr_progress::current_value(),
                    thr_progress_reached: 1,
                    unmanaged_refc_ix: 1,
                    unref_end: ptr::null_mut(),
                }),
                used_marker: Cell::new(1),
                arg: qi.arg,
                notify,
            },
            q: QueueState {
                finalizing: Cell::new(0),
                live: qi.live_queue,
                blk: ptr::null_mut(),
            },
            _pin: PhantomPinned,
        }
    }

    /// Link the embedded marker once the queue header can no longer move.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_initialize, OTP-29.1.1.
    pub fn initialize_marker(self: Pin<&mut Self>) {
        // SAFETY: `queue` is pinned, so its embedded marker address remains stable for its life.
        let queue_mut = unsafe { self.get_unchecked_mut() };
        let marker = ptr::from_mut(&mut queue_mut.tail.0.marker);
        queue_mut.tail.0.last.store(marker, Ordering::Relaxed);
        queue_mut.head.head.store(marker, Ordering::Relaxed);
        queue_mut.head.first.set(marker);
        queue_mut.head.unref_end.set(marker);
        let mut next = queue_mut.head.next.get();
        next.unref_end = marker;
        queue_mut.head.next.set(next);
    }

    /// Allocates one element and publishes its owned payload.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_enqueue, OTP-29.1.1.
    pub(crate) fn enqueue<T>(&self, item: Box<T>) {
        self.enqueue_data(Box::into_raw(item).cast());
    }

    /// Publish an opaque data pointer in a queue element.
    // Port of erts/emulator/beam/erl_thr_queue.c:549 (erts_thr_q_enqueue), OTP-29.1.1.
    pub fn enqueue_data(&self, data: *mut ()) {
        enqueue(self, data, allocate_element(self.tail.0.live));
    }

    /// Allocate the element a later [`ErtsThrQ::enqueue_prepared`] links, on this thread.
    // Port of erts/emulator/beam/erl_thr_queue.c:555 (erts_thr_q_prepare_enqueue), OTP-29.1.1.
    pub fn prepare_enqueue(&self) -> ErtsThrQPrepEnQ {
        ErtsThrQPrepEnQ(
            ptr::NonNull::new(allocate_element(self.tail.0.live))
                .expect("element allocation is non-null"),
        )
    }

    /// Publish `data` in the element `prep` from [`ErtsThrQ::prepare_enqueue`] of this queue.
    // Port of erts/emulator/beam/erl_thr_queue.c:633 (erts_thr_q_enqueue_prepared), OTP-29.1.1.
    pub fn enqueue_prepared(&self, data: *mut (), prep: ErtsThrQPrepEnQ) {
        enqueue(self, data, prep.0.as_ptr());
    }

    /// Take the elements cleanup retired since the last call (queues without automatic dequeue
    /// finalization); `true` when there were any.
    // Port of erts/emulator/beam/erl_thr_queue.c:561 (erts_thr_q_get_finalize_dequeue_data),
    // OTP-29.1.1.
    pub fn get_finalize_dequeue_data(&self, fdp: &mut ErtsThrQFinDeQ) -> bool {
        let deq_fini = self.head.deq_fini.get();
        fdp.start = deq_fini.start;
        fdp.end = deq_fini.end;
        if !fdp.end.is_null() {
            // SAFETY: retired elements are off the queue chain and owned by the consumer.
            unsafe { (*fdp.end).next.store(ptr::null_mut(), Ordering::Relaxed) };
        }
        self.head.deq_fini.set(DequeueFinalize {
            automatic: deq_fini.automatic,
            start: ptr::null_mut(),
            end: ptr::null_mut(),
        });
        !fdp.start.is_null()
    }

    /// Removes one payload and performs the bounded automatic cleanup pass.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_dequeue, OTP-29.1.1.
    pub(crate) fn dequeue<T>(&self) -> Option<T> {
        let data = self.dequeue_data()?;
        // SAFETY: each non-marker element contains one published `Box<T>` and has one consumer.
        Some(*unsafe { Box::from_raw(data.cast::<T>()) })
    }

    /// Remove one opaque data pointer, leaving ownership to the queue's caller.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_dequeue, OTP-29.1.1.
    pub fn dequeue_data(&self) -> Option<*mut ()> {
        dequeue(self)
    }

    /// Runs the scheduler's bounded element cleanup pass.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_clean, OTP-29.1.1.
    pub fn clean(&self) -> CleanState {
        clean(self, MAX_SCHED_CLEAN_OPS, false)
    }

    /// Checks queue contents, optionally stepping over an empty trailing marker.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_inspect, OTP-29.1.1.
    pub fn inspect(&self, ensure_empty: bool) -> CleanState {
        inspect(self, ensure_empty)
    }

    /// Returns the next progress value stored in `head.next`.
    // Port of erts/emulator/beam/erl_thr_queue.h:erts_thr_q_need_thr_progress, OTP-29.1.1.
    pub fn need_thr_progress(&self) -> u64 {
        self.head.next.get().thr_progress
    }

    /// Drains and cleans the queue after the owner has excluded every producer.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_finalize, OTP-29.1.1.
    pub(crate) fn finalize<T>(&self) -> CleanState {
        self.q.finalizing.set(1);
        while self.dequeue::<T>().is_some() {}
        clean(self, MAX_SCHED_CLEAN_OPS, false)
    }

    /// Releases the remaining retired chain after finalization has excluded all queue users.
    // Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_finalize/destroy, OTP-29.1.1.
    pub(crate) fn reclaim_finalized_tail(&self) {
        debug_assert_eq!(self.q.live as i32, Live::Undef as i32);
        debug_assert!(self.q.blk.is_null());
        let marker = ptr::from_ref(&self.tail.0.marker).cast_mut();
        let head = self.head.head.load(Ordering::Relaxed);
        let mut element = self.head.first.get();
        while !element.is_null() && element != head {
            // SAFETY: finalization has exclusive queue ownership; `first` identifies retired
            // elements, and reading `next` before freeing preserves the intrusive chain walk.
            let next = unsafe { (*element).next.load(Ordering::Relaxed) };
            if element != marker {
                free_element(self.head.live, element);
            }
            element = next;
        }
        if !head.is_null() {
            // SAFETY: all producers and consumers have ended; the current head is the final
            // retained queue node and can be freed after its successor is saved.
            let mut element = head;
            while !element.is_null() {
                // SAFETY: finalization excludes all producers and consumers, and this node has
                // not yet been reclaimed from the retained head chain.
                let next = unsafe { (*element).next.load(Ordering::Relaxed) };
                if element != marker {
                    free_element(self.head.live, element);
                }
                element = next;
            }
        }
    }
}

/// Creates the scheduler-preferred element pool.
// Port of erts/emulator/beam/erl_thr_queue.c:init_sl_element_alloc, OTP-29.1.1.
pub(super) fn init_sl_element_alloc(schedulers: usize) {
    assert!(
        arinsal_alloc::typed::init_thr_q_element_alloc(std::mem::size_of::<Element>(), schedulers),
        "erts_thr_q_init runs once, after erts_thr_progress_init"
    );
}

/// Allocates an `ErtsThrQElement_t` of the element class `live`.
// Port of erts/emulator/beam/erl_thr_queue.c:220 (element_live_alloc), OTP-29.1.1.
fn allocate_element(live: Live) -> *mut Element {
    let size = std::mem::size_of::<Element>();
    let payload = match live {
        Live::Short => arinsal_alloc::typed::thr_q_element_alloc(size)
            .expect("erts_thr_q element allocation succeeds"),
        Live::Undef | Live::Long => {
            let kind = arinsal_alloc::typed::ErtsAlcType::THR_Q_EL;
            arinsal_alloc::typed::erts_alloc_fnf(kind, size)
                .unwrap_or_else(|_| arinsal_alloc::typed::erts_alloc_enomem(kind, size))
        }
    };
    let element = payload.cast::<Element>().as_ptr();
    // SAFETY: the allocator returns a word-aligned payload of the requested size.
    unsafe { element.write(Element::empty()) };
    element
}

/// Frees an element after queue cleanup has crossed its reference boundary.
// Port of erts/emulator/beam/erl_thr_queue.c:240 (element_live_free), OTP-29.1.1.
fn free_element(live: Live, element: *mut Element) {
    // SAFETY: callers pass only non-null nodes allocated by `allocate_element(live)`.
    let payload = unsafe { std::ptr::NonNull::new_unchecked(element.cast::<u8>()) };
    match live {
        Live::Short => arinsal_alloc::typed::thr_q_element_free(payload),
        Live::Undef | Live::Long => {
            arinsal_alloc::typed::erts_free(arinsal_alloc::typed::ErtsAlcType::THR_Q_EL, payload)
        }
    }
}

/// Append the chain `fdp1` to `fdp0`.
// Port of erts/emulator/beam/erl_thr_queue.c:588 (erts_thr_q_append_finalize_dequeue_data),
// OTP-29.1.1.
pub fn erts_thr_q_append_finalize_dequeue_data(fdp0: &mut ErtsThrQFinDeQ, fdp1: &ErtsThrQFinDeQ) {
    if !fdp1.start.is_null() {
        if fdp0.end.is_null() {
            fdp0.start = fdp1.start;
        } else {
            // SAFETY: `fdp0.end` is a retired element owned by the chain's holder.
            unsafe { (*fdp0.end).next.store(fdp1.start, Ordering::Relaxed) };
        }
        fdp0.end = fdp1.end;
    }
}

/// Free up to `ERTS_THR_Q_MAX_FINI_DEQ_OPS` retired elements; `true` when more remain.
// Port of erts/emulator/beam/erl_thr_queue.c:601 (erts_thr_q_finalize_dequeue), OTP-29.1.1.
pub fn erts_thr_q_finalize_dequeue(state: &mut ErtsThrQFinDeQ) -> bool {
    let mut start = state.start;
    if !start.is_null() {
        for _ in 0..MAX_FINI_DEQ_OPS {
            if start.is_null() {
                break;
            }
            let element = start;
            // SAFETY: the chain holds retired elements; cleanup stored each element's class in
            // its data word, and the successor is read before the element is freed.
            let live = unsafe {
                start = (*element).next.load(Ordering::Relaxed);
                *(*element).data.get() as usize
            };
            let live = if live == Live::Short as usize {
                Live::Short
            } else if live == Live::Long as usize {
                Live::Long
            } else {
                Live::Undef
            };
            free_element(live, element);
        }
        state.start = start;
        if !start.is_null() {
            return true;
        }
        state.end = ptr::null_mut();
    }
    false
}

/// Links one node at the producer tail and advances `last` after publication.
// Port of erts/emulator/beam/erl_thr_queue.c:enqueue_managed, OTP-29.1.1.
fn enqueue_managed(q: &ErtsThrQ, this: *mut Element) -> *mut Element {
    // SAFETY: the producer owns `this` and initializes it before publishing the link.
    unsafe { (*this).next.store(ptr::null_mut(), Ordering::Relaxed) };
    let mut last = q.tail.0.last.load(Ordering::Relaxed);
    loop {
        // SAFETY: `last` is in the live queue chain; unmanaged reference accounting keeps it
        // alive while an unmanaged producer may still dereference it.
        let link = unsafe { &(*last).next };
        match link.compare_exchange(ptr::null_mut(), this, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => break,
            Err(actual) => last = actual,
        }
    }
    loop {
        // SAFETY: `this` remains live while its producer finishes publishing the tail.
        if !unsafe { (*this).next.load(Ordering::Acquire) }.is_null() {
            return q.tail.0.last.load(Ordering::Acquire);
        }
        match q
            .tail
            .0
            .last
            .compare_exchange(last, this, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => return this,
            Err(actual) => last = actual,
        }
    }
}

/// Inserts the embedded marker at the tail and advances a consumer head over it if adjacent.
// Port of erts/emulator/beam/erl_thr_queue.c:enqueue_marker, OTP-29.1.1.
fn enqueue_marker(q: &ErtsThrQ, headp: Option<&mut *mut Element>) -> *mut Element {
    debug_assert_eq!(q.head.used_marker.get(), 0);
    let head = headp
        .as_ref()
        .map_or_else(|| q.head.head.load(Ordering::Relaxed), |p| **p);
    q.head.used_marker.set(1);
    let marker = ptr::from_ref(&q.tail.0.marker).cast_mut();
    let last = enqueue_managed(q, marker);
    let maybe_notify = marker == last;
    // SAFETY: the single consumer's `head` remains live while marker adjacency is checked.
    let next = unsafe { (*head).next.load(Ordering::Acquire) };
    if next == marker {
        q.head.head.store(marker, Ordering::Relaxed);
        if let Some(headp) = headp {
            *headp = marker;
        }
    } else if maybe_notify {
        notify(q.head.notify, q.head.arg);
    }
    last
}

/// Advances the consumer-only retired list and selects the ERTS cleanup state.
// Port of erts/emulator/beam/erl_thr_queue.c:clean, OTP-29.1.1.
fn clean(q: &ErtsThrQ, max_ops: usize, do_notify: bool) -> CleanState {
    let marker = ptr::from_ref(&q.tail.0.marker).cast_mut();
    let mut ops = 0;
    while ops < max_ops {
        let head = q.head.head.load(Ordering::Relaxed);
        let first = q.head.first.get();
        if first == head {
            let count = q.head.clean_reached_head_count.get() + 1;
            q.head.clean_reached_head_count.set(count);
            if count >= MAX_CLEAN_REACHED_HEAD_COUNT {
                q.head.clean_reached_head_count.set(0);
                break;
            }
            return inspect_head(q, head, do_notify).unwrap_or(CleanState::Clean);
        }
        if first == q.head.unref_end.get() {
            break;
        }
        if first == marker {
            q.head.used_marker.set(0);
            // SAFETY: the embedded marker remains live; cleanup only advances its own cursor.
            q.head
                .first
                .set(unsafe { (*first).next.load(Ordering::Relaxed) });
            continue;
        }
        // SAFETY: only the consumer advances and frees `first`, after loading its successor.
        let next = unsafe { (*first).next.load(Ordering::Relaxed) };
        q.head.first.set(next);
        let mut deq_fini = q.head.deq_fini.get();
        if deq_fini.automatic != 0 {
            free_element(q.head.live, first);
        } else {
            // SAFETY: `first` is retired: no producer or the consumer's head references it.
            // The chain keeps its class in the data word and skips the embedded marker.
            unsafe {
                (*first).data.get().write(q.head.live as usize as *mut ());
                if deq_fini.start.is_null() {
                    deq_fini.start = first;
                } else if (*deq_fini.end).next.load(Ordering::Relaxed) == marker {
                    (*deq_fini.end).next.store(first, Ordering::Relaxed);
                }
            }
            deq_fini.end = first;
            q.head.deq_fini.set(deq_fini);
        }
        ops += 1;
    }

    let mut last = q.tail.0.last.load(Ordering::Relaxed);
    let first = q.head.first.get();
    if first == last && last == marker && first == marker {
        debug_assert!(q.q.blk.is_null());
        return CleanState::Clean;
    }

    let mut next = q.head.next.get();
    if next.thr_progress_reached != 0 || crate::thr_progress::has_reached_value(next.thr_progress) {
        next.thr_progress_reached = 1;
        q.head.next.set(next);
        let refc_ix = next.unmanaged_refc_ix as usize;
        if q.tail.0.unmanaged_refc[refc_ix].load(Ordering::Acquire) == 0 {
            q.head.clean_reached_head_count.set(0);
            q.head.unref_end.set(next.unref_end);
            if q.head.used_marker.get() == 0 && next.unref_end == last {
                last = enqueue_marker(q, None);
            }
            if next.unref_end == last {
                fence(Ordering::SeqCst);
            } else {
                next.unref_end = last;
                next.thr_progress = crate::thr_progress::later_value();
                q.tail
                    .0
                    .unmanaged_refc_ix
                    .store(refc_ix as u32, Ordering::Release);
                next.unmanaged_refc_ix = 1 - refc_ix as i32;
                next.thr_progress_reached = 0;
                q.head.next.set(next);
            }
        }
    }

    let head = q.head.head.load(Ordering::Relaxed);
    if q.head.first.get() == head {
        if q.head.used_marker.get() == 0 {
            // SAFETY: `head` is the current consumer head and remains live.
            if unsafe { (*head).next.load(Ordering::Acquire) }.is_null() {
                let mut current_head = head;
                enqueue_marker(q, Some(&mut current_head));
                if current_head == marker {
                    return clean_need_progress_or_dirty(q, do_notify);
                }
            }
        }
        if q.q.finalizing.get() != 0 {
            let last = q.tail.0.last.load(Ordering::Relaxed);
            if q.head.first.get() != last || last != marker {
                return dirty(q, do_notify);
            }
        }
        return CleanState::Clean;
    }
    if q.head.first.get() != q.head.unref_end.get() {
        return dirty(q, do_notify);
    }
    clean_need_progress_or_dirty(q, do_notify)
}

/// Inspects the current head after cleanup reached it.
// Port of erts/emulator/beam/erl_thr_queue.c:clean (`inspect_head`), OTP-29.1.1.
fn inspect_head(q: &ErtsThrQ, head: *mut Element, do_notify: bool) -> Option<CleanState> {
    if q.head.used_marker.get() == 0 {
        // SAFETY: `head` is the current consumer head and remains live.
        if unsafe { (*head).next.load(Ordering::Acquire) }.is_null() {
            let mut current_head = head;
            enqueue_marker(q, Some(&mut current_head));
            if current_head == ptr::from_ref(&q.tail.0.marker).cast_mut() {
                return Some(clean_need_progress_or_dirty(q, do_notify));
            }
        }
    }
    None
}

/// Returns DIRTY only after the captured epoch and unmanaged producer slot have cleared.
// Port of erts/emulator/beam/erl_thr_queue.c:clean (`check_thr_progress`), OTP-29.1.1.
fn clean_need_progress_or_dirty(q: &ErtsThrQ, do_notify: bool) -> CleanState {
    let next = q.head.next.get();
    let refc_ix = next.unmanaged_refc_ix as usize;
    if next.thr_progress_reached != 0
        && q.tail.0.unmanaged_refc[refc_ix].load(Ordering::Acquire) == 0
    {
        dirty(q, do_notify)
    } else {
        CleanState::NeedThrProgress
    }
}

/// Notifies the queue owner when cleanup found pending work.
// Port of erts/emulator/beam/erl_thr_queue.c:clean (`dirty` label), OTP-29.1.1.
fn dirty(q: &ErtsThrQ, do_notify: bool) -> CleanState {
    if do_notify {
        notify(q.head.notify, q.head.arg);
    }
    CleanState::Dirty
}

/// Inspects the queue without traversing its full element chain.
// Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_inspect, OTP-29.1.1.
fn inspect(q: &ErtsThrQ, ensure_empty: bool) -> CleanState {
    let mut head = q.head.head.load(Ordering::Relaxed);
    if ensure_empty {
        // SAFETY: the consumer owns this head; producers only append through its atomic link.
        let mut next = unsafe { (*head).next.load(Ordering::Acquire) };
        if !next.is_null() {
            let marker = ptr::from_ref(&q.tail.0.marker).cast_mut();
            if next != marker {
                return CleanState::Dirty;
            }
            head = next;
            q.head.head.store(head, Ordering::Relaxed);
            // SAFETY: the embedded marker remains live for the queue lifetime.
            next = unsafe { (*head).next.load(Ordering::Acquire) };
            if !next.is_null() {
                return CleanState::Dirty;
            }
        }
    }
    if q.head.first.get() == head {
        if q.head.used_marker.get() == 0 {
            // SAFETY: `head` is the current consumer head and remains live.
            if unsafe { (*head).next.load(Ordering::Acquire) }.is_null() {
                return CleanState::Dirty;
            }
        }
        return CleanState::Clean;
    }
    if q.head.first.get() != q.head.unref_end.get() {
        return CleanState::Dirty;
    }
    clean_need_progress_or_dirty(q, false)
}

/// Dequeues one element, skipping the marker, then runs ERTS' automatic cleanup budget.
// Port of erts/emulator/beam/erl_thr_queue.c:erts_thr_q_dequeue, OTP-29.1.1.
fn dequeue(q: &ErtsThrQ) -> Option<*mut ()> {
    let mut head = q.head.head.load(Ordering::Relaxed);
    // SAFETY: the sole consumer advances `head`; acquire pairs with producer link publication.
    let mut next = unsafe { (*head).next.load(Ordering::Acquire) };
    if next.is_null() {
        return None;
    }
    head = next;
    q.head.head.store(head, Ordering::Relaxed);
    let marker = ptr::from_ref(&q.tail.0.marker).cast_mut();
    if head == marker {
        // SAFETY: the marker is embedded in the live queue header.
        next = unsafe { (*head).next.load(Ordering::Acquire) };
        if next.is_null() {
            return None;
        }
        head = next;
        q.head.head.store(head, Ordering::Relaxed);
    }
    // SAFETY: producers initialize payload before publishing the release link; one consumer
    // takes this pointer exactly once, and the node remains allocated as the new head.
    let data = unsafe { *(*head).data.get() };
    let max_ops = if q.head.deq_fini.get().automatic != 0 {
        MAX_DEQUEUE_CLEAN_OPS
    } else {
        MAX_SCHED_CLEAN_OPS
    };
    clean(q, max_ops, true);
    Some(data)
}

/// Publishes `data` in `this`, accounting for an unmanaged producer, and notifies the consumer
/// on the queue's empty-to-nonempty transition.
// Port of erts/emulator/beam/erl_thr_queue.c:504 (enqueue), OTP-29.1.1.
fn enqueue(q: &ErtsThrQ, data: *mut (), this: *mut Element) {
    debug_assert_eq!(q.q.finalizing.get(), 0);
    // SAFETY: this producer owns the fresh or prepared, unpublished node until the link CAS
    // publishes it.
    unsafe { (*this).data.get().write(data) };
    let unmanaged = !crate::thr_progress::is_managed_thread();
    let mut refc_ix = 0;
    if unmanaged {
        refc_ix = q.tail.0.unmanaged_refc_ix.load(Ordering::Acquire) as usize;
        loop {
            q.tail.0.unmanaged_refc[refc_ix].fetch_add(1, Ordering::Acquire);
            let actual_ix = q.tail.0.unmanaged_refc_ix.load(Ordering::Acquire) as usize;
            if actual_ix == refc_ix {
                break;
            }
            q.tail.0.unmanaged_refc[refc_ix].fetch_sub(1, Ordering::Release);
            refc_ix = actual_ix;
        }
    }
    let mut should_notify = enqueue_managed(q, this) == this;
    if unmanaged {
        if should_notify {
            q.tail.0.unmanaged_refc[refc_ix].fetch_sub(1, Ordering::Release);
        } else if q.tail.0.unmanaged_refc[refc_ix].fetch_sub(1, Ordering::Release) == 1 {
            should_notify = true;
        }
    }
    if should_notify {
        notify(q.tail.0.notify, q.tail.0.arg);
    }
}

/// Invokes the queue callback paired with its opaque initialization argument.
// Port of erts/emulator/beam/erl_thr_queue.c:enqueue (notify call), OTP-29.1.1.
fn notify(notify: Notify, arg: *mut ()) {
    // SAFETY: queue initialization pairs the callback with a live SSI pointer, or the no-op
    // callback with null; `ThrQueue` retains the SSI through finalization.
    unsafe { notify(arg) };
}
