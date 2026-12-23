//! Raw access to the intrusive timer-wheel nodes. Every `unsafe` of the timer wheel is in this
//! module.
//!
//! Port of erts/emulator/beam/erl_time.h (ErtsTWheelTimer), OTP-29.1.1. The wheel links timers
//! that live in their owners' memory (erts embeds `ErtsTWheelTimer` in `ErtsTWTimer`, ports and
//! the hl-timer service); the wheel keeps pointers to them between calls.
//!
//! Soundness: a [`TimerPtr`] is only dereferenced while its timer is linked into a live wheel
//! (or is that wheel's sentinel). A linked timer cannot move (it is `!Unpin` and is linked
//! through `Pin`) or be dropped (its `Drop` aborts while linked). The owning scheduler passes
//! the same explicit wheel to every set, cancel, bump, and teardown operation. A wheel that is
//! dropped first unlinks every timer it holds. All node fields are `Cell`s, so the wheel only
//! ever forms shared references to a timer.

use std::cell::Cell;
use std::marker::PhantomPinned;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{SLOT_INACTIVE, TimeoutProc};

/// A timer-wheel timer (`ErtsTWheelTimer`): embedded in its owner, linked into one wheel at a
/// time by [`super::TimerWheel::set_timer`].
#[repr(C)]
pub struct TWheelTimer {
    /// Timeout in absolute clock ticks.
    timeout_pos: AtomicU64,
    next: Cell<TimerPtr>,
    prev: Cell<TimerPtr>,
    timeout: Cell<Option<TimeoutProc>>,
    arg: Cell<*mut ()>,
    slot: Cell<i32>,
    _pinned: PhantomPinned,
}

impl TWheelTimer {
    /// An inactive timer (`erts_twheel_init_timer`).
    pub const fn new() -> Self {
        Self {
            timeout_pos: AtomicU64::new(0),
            next: Cell::new(TimerPtr::DANGLING),
            prev: Cell::new(TimerPtr::DANGLING),
            timeout: Cell::new(None),
            arg: Cell::new(std::ptr::null_mut()),
            slot: Cell::new(SLOT_INACTIVE),
            _pinned: PhantomPinned,
        }
    }

    /// `true` while the timer is linked into a wheel (`slot != ERTS_TW_SLOT_INACTIVE`).
    pub fn is_active(&self) -> bool {
        self.slot.get() != SLOT_INACTIVE
    }

    /// The timeout position the timer was set with (`erts_tweel_read_timeout`).
    pub fn read_timeout(&self) -> i64 {
        self.timeout_pos.load(Ordering::Relaxed) as i64
    }

    /// Read the first word of the timer without borrowing the links, which retirement overlays.
    ///
    /// # Safety
    ///
    /// `timer` must point to a timer allocation protected by thread progress, with either
    /// its wheel node or its cleanup later-op present.
    pub unsafe fn read_timeout_at(timer: *const Self) -> i64 {
        // SAFETY: both union members have an AtomicU64 at this offset.
        unsafe { &*timer.cast::<AtomicU64>() }.load(Ordering::Relaxed) as i64
    }
}

impl Default for TWheelTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for TWheelTimer {
    fn drop(&mut self) {
        if self.is_active() {
            // The wheel still points at this memory; continuing would leave it dangling.
            eprintln!("arinsal: timer-wheel timer dropped while set");
            std::process::abort();
        }
    }
}

/// A pointer to a timer linked into a wheel, or to a wheel's sentinel.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct TimerPtr(NonNull<TWheelTimer>);

impl TimerPtr {
    const DANGLING: TimerPtr = TimerPtr(NonNull::dangling());

    pub(super) fn from_pin(timer: Pin<&TWheelTimer>) -> Self {
        Self(NonNull::from(timer.get_ref()))
    }

    fn node(&self) -> &TWheelTimer {
        // SAFETY: per the module invariant the pointee is a linked timer or a live sentinel:
        // pinned, not dropped while linked, and only accessed through `Cell` fields.
        unsafe { self.0.as_ref() }
    }

    pub(super) fn timeout_pos(self) -> i64 {
        self.node().read_timeout()
    }
    pub(super) fn set_timeout_pos(self, pos: i64) {
        self.node().timeout_pos.store(pos as u64, Ordering::Relaxed);
    }
    pub(super) fn next(self) -> TimerPtr {
        self.node().next.get()
    }
    pub(super) fn set_next(self, next: TimerPtr) {
        self.node().next.set(next);
    }
    pub(super) fn prev(self) -> TimerPtr {
        self.node().prev.get()
    }
    pub(super) fn set_prev(self, prev: TimerPtr) {
        self.node().prev.set(prev);
    }
    pub(super) fn slot(self) -> i32 {
        self.node().slot.get()
    }
    pub(super) fn set_slot(self, slot: i32) {
        self.node().slot.set(slot);
    }
    pub(super) fn set_callback(self, timeout: TimeoutProc, arg: *mut ()) {
        self.node().timeout.set(Some(timeout));
        self.node().arg.set(arg);
    }

    /// Marks the timer inactive and returns its callback (`timeout_timer`). After this the
    /// pointer must not be used: the callback may free the timer.
    pub(super) fn deactivate(self) -> (TimeoutProc, *mut ()) {
        let node = self.node();
        node.slot.set(SLOT_INACTIVE);
        (
            node.timeout.get().expect("active timer has a callback"),
            node.arg.get(),
        )
    }

    /// The callback and argument of a linked timer (`tmr->timeout`, `tmr->arg`).
    pub(super) fn callback(self) -> (Option<TimeoutProc>, *mut ()) {
        let node = self.node();
        (node.timeout.get(), node.arg.get())
    }

    /// Unlinks the timer without touching any wheel (wheel teardown).
    pub(super) fn detach(self) {
        let node = self.node();
        node.slot.set(SLOT_INACTIVE);
    }
}

/// `count` empty wheel slots, in zero pages that take no memory until a timer uses them.
// Port of erts/emulator/beam/time.c (erts_create_timer_wheel, `tiw->w[i] = NULL`), OTP-29.1.1.
// Beyond erts, which writes the zeros (docs/runtime/resident-memory.md).
pub(super) fn empty_slots(count: usize) -> Box<[Cell<Option<TimerPtr>>]> {
    // SAFETY: `TimerPtr` is a transparent `NonNull`, so all zeros are `None`.
    unsafe { Box::new_zeroed_slice(count).assume_init() }
}

/// The wheel's sentinel (`ErtsTimerWheel.sentinel`), boxed so its address outlives moves of the
/// wheel; timers being triggered link to it.
pub(super) struct Sentinel(TimerPtr);

impl Sentinel {
    pub(super) fn new() -> Self {
        let node = NonNull::from(Box::leak(Box::new(TWheelTimer::new())));
        let ptr = TimerPtr(node);
        ptr.set_next(ptr);
        ptr.set_prev(ptr);
        Sentinel(ptr)
    }

    pub(super) fn ptr(&self) -> TimerPtr {
        self.0
    }
}

impl Drop for Sentinel {
    fn drop(&mut self) {
        // SAFETY: the node was leaked from a Box in `Sentinel::new` and is freed only here; the
        // wheel unlinked every timer pointing at it before dropping the sentinel.
        drop(unsafe { Box::from_raw(self.0.0.as_ptr()) });
    }
}
