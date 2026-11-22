// Port of erts/emulator/beam/erl_hl_timer.c (`proc_btm_rbt_*`), OTP-29.1.1.
//! Raw intrusive process BIF-timer tree nodes.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (`proc_btm_rbt_*`), OTP-29.1.1. Each node is
//! embedded in its timer allocation and linked into the receiving process under its BTM lock.
//! A timer allocation remains live until its wheel and process-tree references are released.

use std::cell::Cell;
use std::cell::UnsafeCell;
use std::marker::PhantomPinned;
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering, fence};

use parking_lot::Mutex;

use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};

use crate::{ErasedProcRef, ProcBtm, ProcRef, SignalMessage, Task, twheel::TWheelTimer};

use super::TimerPayload;

const ERTS_TMR_ROFLG_PORT: u32 = 1 << 16;

#[repr(C)]
union TimerData {
    arg: usize,
    next: *mut (),
}

#[repr(C)]
union TimerReceiver {
    proc: *mut (),
    port: *mut (),
    name: u64,
    callback: Option<unsafe extern "Rust" fn(*mut ())>,
}

/// The `ErtsTmrHead` prefix shared by wheel and high-level timers.
#[repr(C)]
pub(super) struct TimerHead {
    roflgs: Cell<u32>,
    refc: AtomicU32,
    u: TimerData,
    receiver: TimerReceiver,
}

impl TimerHead {
    fn new() -> Self {
        Self {
            roflgs: Cell::new(0),
            refc: AtomicU32::new(0),
            u: TimerData { arg: 0 },
            receiver: TimerReceiver {
                port: std::ptr::null_mut(),
            },
        }
    }

    fn set_port(&mut self, port: *mut (), epoch: u64) {
        self.roflgs.set(ERTS_TMR_ROFLG_PORT);
        self.u = TimerData {
            arg: epoch as usize,
        };
        self.receiver = TimerReceiver { port };
    }

    fn take_port(&self, owner: &mut Option<Arc<dyn crate::RunPort>>) -> Option<PortTimerReceiver> {
        if self.roflgs.get() & ERTS_TMR_ROFLG_PORT == 0 {
            return None;
        }
        // SAFETY: `set_port` initializes the active union members before publishing the flag;
        // this scheduler thread owns the timer entry while taking the receiver.
        let port = unsafe { self.receiver.port };
        // SAFETY: `set_port` initialized `arg` for every port timer.
        let epoch = unsafe { self.u.arg as u64 };
        self.roflgs.set(0);
        let owner = owner
            .take()
            .expect("a port timer head retains its receiver");
        Some(PortTimerReceiver::from_head_parts(port, epoch, owner))
    }

    fn clear_port(&self, owner: &mut Option<Arc<dyn crate::RunPort>>) {
        self.roflgs.set(0);
        *owner = None;
    }

    fn set_reference_count(&self, references: u32) {
        self.refc.store(references, Ordering::Relaxed);
    }

    fn retain_reference(&self) {
        self.refc.fetch_add(1, Ordering::Relaxed);
    }

    fn release_reference(&self) -> bool {
        let previous = self.refc.fetch_sub(1, Ordering::Release);
        assert!(previous > 0, "timer reference underflow");
        if previous == 1 {
            fence(Ordering::Acquire);
            true
        } else {
            false
        }
    }

    fn references(&self) -> u32 {
        self.refc.load(Ordering::Acquire)
    }
}

/// The `Port *` receiver of an OTP port timer, retained through the owning run-queue port.
pub struct PortTimerReceiver {
    port: NonNull<()>,
    epoch: u64,
    owner: Arc<dyn crate::RunPort>,
}

// SAFETY: the owner keeps the pointed-to port allocation alive; the timeout callback is
// serialized by that port's task queue and may run on any scheduler.
unsafe impl Send for PortTimerReceiver {}

impl PortTimerReceiver {
    /// Build an OTP-shaped port timer receiver.
    ///
    /// # Safety
    /// `port` must point to the port represented by `owner` and remain valid while `owner` is
    /// held. `erts_port_timeout_proc` must accept this port header and `epoch`.
    pub unsafe fn new(port: *mut (), epoch: u64, owner: Arc<dyn crate::RunPort>) -> Self {
        Self {
            port: NonNull::new(port).expect("a port timer has a port receiver"),
            epoch,
            owner,
        }
    }

    fn into_parts(self) -> (NonNull<()>, u64, Arc<dyn crate::RunPort>) {
        (self.port, self.epoch, self.owner)
    }

    fn from_head_parts(port: *mut (), epoch: u64, owner: Arc<dyn crate::RunPort>) -> Self {
        Self {
            port: NonNull::new(port).expect("a port timer head has a receiver"),
            epoch,
            owner,
        }
    }

    pub(crate) fn timeout(self) {
        unsafe extern "Rust" {
            fn erts_port_timeout_proc(port: *mut (), epoch: u64);
        }

        // SAFETY: construction requires the exact live port header and the retained owner keeps
        // it alive through the callback. OTP's port_timeout_proc schedules its timeout task.
        unsafe { erts_port_timeout_proc(self.port.as_ptr(), self.epoch) };
        drop(self.owner);
    }
}

/// Accesses the timer service embedded in its scheduler data.
///
/// Port of erts/emulator/beam/erl_process.h (`ErtsSchedulerData.timer_wheel`), OTP-29.1.1.
/// The scheduler thread is the sole owner. Timer callbacks that re-enter timer insertion use
/// the wheel and service-data pointers supplied by the active wheel walk instead of acquiring
/// this pointer again.
pub(crate) fn with_scheduler_timer_service<M: SignalMessage, R>(
    service: &UnsafeCell<crate::TimerService<M>>,
    f: impl FnOnce(&mut crate::TimerService<M>) -> R,
) -> R {
    let service_ptr = service.get();
    // SAFETY: the cell is embedded in the owning scheduler's data, accessed only by that
    // scheduler thread. The scheduler does not re-enter this accessor while a service borrow is
    // live; callbacks re-enter the wheel through the exclusive pointers passed by bump_timers.
    f(unsafe { &mut *service_ptr })
}

// TimerRef's Arinsal marker travels with the scheduler word while the tree key is `refn[3]`.
const REF_KEY_FLAG: u32 = 1 << 31;
const BIF_TIMER_ACTIVE: u32 = 0;
const BIF_TIMER_CANCELED: u32 = 1;
const BIF_TIMER_TIMED_OUT: u32 = 2;
const BTM_NOT_IN_TREE: usize = usize::MAX;

/// The receiving process retained by one BIF timer allocation and its BTM lock.
pub(crate) struct BifTimerOwner<M: SignalMessage> {
    btm: NonNull<Mutex<ProcBtm<M>>>,
    state: NonNull<AtomicU32>,
    _process: ErasedProcRef,
}

// SAFETY: `_process` retains the process allocation, and `btm` is only dereferenced to acquire
// the process's BTM mutex. The mutex serializes every access to `ProcBtm`.
unsafe impl<M: SignalMessage> Send for BifTimerOwner<M> {}
// SAFETY: as for `Send`; shared copies only retain the same process and lock its BTM mutex.
unsafe impl<M: SignalMessage> Sync for BifTimerOwner<M> {}

impl<M: SignalMessage> Clone for BifTimerOwner<M> {
    fn clone(&self) -> Self {
        Self {
            btm: self.btm,
            state: self.state,
            _process: self._process.clone(),
        }
    }
}

impl<M: SignalMessage> BifTimerOwner<M> {
    pub(crate) fn from_process<T: Task<Message = M>>(process: &ProcRef<T>) -> Self {
        Self {
            btm: NonNull::from(&process.btm),
            state: NonNull::from(process.input.state()),
            _process: process.clone().erase(),
        }
    }

    pub(crate) fn is_exiting(&self) -> bool {
        // SAFETY: `_process` retains the process allocation containing this state word.
        unsafe { self.state.as_ref() }.load(Ordering::Acquire) & crate::psflg::EXITING != 0
    }

    pub(crate) fn with_btm<R>(&self, f: impl FnOnce(&mut ProcBtm<M>) -> R) -> R {
        // SAFETY: the retained process reference keeps the embedded mutex alive; the pointer
        // was derived from this process's `btm` field and is only used under that mutex.
        let btm = unsafe { self.btm.as_ref() };
        f(&mut btm.lock())
    }
}

/// The intrusive `ErtsBifTimer.btm.proc_tree` node.
pub(crate) struct BifTimerNode<M: SignalMessage> {
    key: [u32; 3],
    worker: u32,
    state: AtomicU32,
    parent: usize,
    left: *mut Self,
    right: *mut Self,
    owner: Option<BifTimerOwner<M>>,
    _pinned: PhantomPinned,
}

// SAFETY: a node is moved only as a pinned box; its owner retains the process, and its links are
// read or written only while holding that process's BTM mutex.
unsafe impl<M: SignalMessage> Send for BifTimerNode<M> {}

impl<M: SignalMessage> BifTimerNode<M> {
    fn empty(key: u64, worker: usize) -> Self {
        Self {
            key: ref_words(key),
            worker: worker as u32 | (u32::from(key & super::REF_KEY_TIMER_BIT != 0) * REF_KEY_FLAG),
            state: AtomicU32::new(BIF_TIMER_ACTIVE),
            parent: 0,
            left: std::ptr::null_mut(),
            right: std::ptr::null_mut(),
            owner: None,
            _pinned: PhantomPinned,
        }
    }

    #[cfg(test)]
    fn new(key: u64, worker: usize) -> Pin<Box<Self>> {
        Box::pin(Self::empty(key, worker))
    }

    pub(crate) fn owner(&self) -> Option<BifTimerOwner<M>> {
        self.owner.clone()
    }

    pub(crate) fn set_owner(self: Pin<&mut Self>, owner: BifTimerOwner<M>) {
        // SAFETY: only this node's non-link owner field is changed; pinning protects its address.
        unsafe { self.get_unchecked_mut() }.owner = Some(owner);
    }

    pub(crate) fn clear_owner(self: Pin<&mut Self>) {
        // SAFETY: the node is unlinked before its process reference is released.
        unsafe { self.get_unchecked_mut() }.owner = None;
    }

    /// Mark the process-tree half destroyed and return the wheel identity for its callback.
    // Port of erts/emulator/beam/erl_hl_timer.c (exit_cancel_bif_timer), OTP-29.1.1.
    pub(crate) fn exit_cancel(self: Pin<&mut Self>) -> (u64, usize, bool) {
        // SAFETY: the process BTM lock protects the intrusive links and owner.
        let node = unsafe { self.get_unchecked_mut() };
        debug_assert_ne!(node.parent, BTM_NOT_IN_TREE);
        let id = ref_key(node.key, node.worker & REF_KEY_FLAG != 0);
        let worker = (node.worker & !REF_KEY_FLAG) as usize;
        let canceled = node
            .state
            .compare_exchange(
                BIF_TIMER_ACTIVE,
                BIF_TIMER_CANCELED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok();
        node.parent = BTM_NOT_IN_TREE;
        (id, worker, canceled)
    }

    pub(crate) fn retain_timer_btm_reference(&self) {
        self.timer_entry().retain_bif_reference();
    }

    /// Release the process-tree reference from the containing timer allocation.
    // Port of erts/emulator/beam/erl_hl_timer.c (timer_pre_dec_refc), OTP-29.1.1.
    pub(crate) fn release_timer_btm_reference(&self) -> bool {
        self.timer_entry().release_reference()
    }

    fn timer_entry(&self) -> &Entry<M> {
        let offset = std::mem::offset_of!(Entry<M>, bif_node);
        let entry = std::ptr::from_ref(self)
            .cast::<u8>()
            .wrapping_sub(offset)
            .cast::<Entry<M>>();
        // SAFETY: caller methods are used only for `bif_node` embedded in a live pinned `Entry`.
        unsafe { &*entry }
    }

    pub(crate) fn in_process_tree(&self) -> bool {
        self.parent != BTM_NOT_IN_TREE
    }

    pub(crate) fn mark_not_in_process_tree(self: Pin<&mut Self>) {
        // SAFETY: callers hold the process BTM lock while changing tree membership.
        unsafe { self.get_unchecked_mut() }.parent = BTM_NOT_IN_TREE;
    }

    /// `tmr->btm.state`: only the active state can be canceled or time out.
    // Port of erts/emulator/beam/erl_hl_timer.c (cancel_bif_timer, bif_timer_timeout),
    // OTP-29.1.1.
    pub(crate) fn cancel(&self) -> bool {
        self.state
            .compare_exchange(
                BIF_TIMER_ACTIVE,
                BIF_TIMER_CANCELED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// `bif_timer_timeout` wins only while the timer remains active.
    pub(crate) fn time_out(&self) -> bool {
        self.state
            .compare_exchange(
                BIF_TIMER_ACTIVE,
                BIF_TIMER_TIMED_OUT,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// `access_btm` reports time left only while the timer is active.
    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm), OTP-29.1.1.
    pub(crate) fn is_active(&self) -> bool {
        self.state.load(Ordering::Acquire) == BIF_TIMER_ACTIVE
    }

    /// Cleanup on the wheel owner after another scheduler canceled this timer.
    pub(crate) fn cancel_if_active(&self) -> bool {
        self.state
            .compare_exchange(
                BIF_TIMER_ACTIVE,
                BIF_TIMER_CANCELED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
            || self.state.load(Ordering::Acquire) == BIF_TIMER_CANCELED
    }
}

#[cfg(test)]
mod port_timer_receiver_tests {
    use super::PortTimerReceiver;
    use crate::{PortExecution, PortRunQueue, RunPort};
    use std::sync::Arc;

    struct TestPort(PortRunQueue);

    impl RunPort for TestPort {
        fn run_queue(&self) -> &PortRunQueue {
            &self.0
        }

        fn execute(&self, _scheduler_id: usize) -> PortExecution {
            unreachable!()
        }
    }

    #[test]
    fn timeout_calls_the_fixed_erts_port_symbol() {
        crate::timer_test_support::reset_port_timeout();
        let port = Arc::new(TestPort(PortRunQueue::new(0)));
        let pointer = Arc::as_ptr(&port).cast_mut().cast::<()>();
        // SAFETY: the test symbol records the pointer without dereferencing it, and `port`
        // remains strongly owned until after `timeout` returns.
        let receiver = unsafe { PortTimerReceiver::new(pointer, 73, port) };
        receiver.timeout();
        similar_asserts::assert_eq!(
            crate::timer_test_support::port_timeout(),
            (pointer.addr(), 73)
        );
    }
}

/// One pinned timer allocation with distinct wheel and process-tree references.
#[repr(C)]
pub(super) struct Entry<M: SignalMessage> {
    head: TimerHead,
    tw: TWheelTimer,
    id: Cell<u64>,
    deadline: Cell<u64>,
    hlt: Cell<bool>,
    tree_node: Cell<u32>,
    tree_prev: Cell<u32>,
    tree_next: Cell<u32>,
    bif_node: BifTimerNode<M>,
    payload: UnsafeCell<Option<TimerPayload<M>>>,
    port_owner: Option<Arc<dyn crate::RunPort>>,
    triggered: Cell<bool>,
    _pinned: PhantomPinned,
}

// SAFETY: the allocation is only reached by its scheduler thread. The one mutable access path
// to its payload is through `Pin<&mut Entry>` while the scheduler owns the timer wheel.
unsafe impl<M: SignalMessage> Send for Entry<M> {}

impl<M: SignalMessage> Entry<M> {
    pub(super) fn new() -> Pin<Box<Self>> {
        Box::pin(Self {
            head: TimerHead::new(),
            tw: TWheelTimer::new(),
            id: Cell::new(0),
            deadline: Cell::new(0),
            hlt: Cell::new(false),
            tree_node: Cell::new(u32::MAX),
            tree_prev: Cell::new(u32::MAX),
            tree_next: Cell::new(u32::MAX),
            bif_node: BifTimerNode::empty(0, 0),
            payload: UnsafeCell::new(None),
            port_owner: None,
            triggered: Cell::new(false),
            _pinned: PhantomPinned,
        })
    }

    pub(super) fn initialize(
        self: Pin<&mut Self>,
        id: u64,
        deadline: u64,
        hlt: bool,
        payload: TimerPayload<M>,
        port_receiver: Option<PortTimerReceiver>,
    ) {
        // SAFETY: only Cell values and the movable payload are changed; pinned nodes stay put.
        let this = unsafe { self.get_unchecked_mut() };
        this.id.set(id);
        this.deadline.set(deadline);
        this.hlt.set(hlt);
        this.tree_node.set(u32::MAX);
        this.tree_prev.set(u32::MAX);
        this.tree_next.set(u32::MAX);
        this.triggered.set(false);
        this.head.roflgs.set(0);
        this.head.set_reference_count(1);
        this.port_owner = None;
        if let Some(receiver) = port_receiver {
            let (port, epoch, owner) = receiver.into_parts();
            this.head.set_port(port.as_ptr(), epoch);
            this.port_owner = Some(owner);
        }
        *this.payload.get_mut() = Some(payload);
        this.bif_node.reset(id, 0);
    }

    pub(super) fn take_port_receiver(self: Pin<&mut Self>) -> Option<PortTimerReceiver> {
        // SAFETY: only the owning wheel takes the receiver while mutably borrowing its entry.
        let this = unsafe { self.get_unchecked_mut() };
        this.head.take_port(&mut this.port_owner)
    }

    pub(super) fn clear_port_receiver(self: Pin<&mut Self>) {
        // SAFETY: only the owning wheel retires or reinitializes this entry.
        let this = unsafe { self.get_unchecked_mut() };
        this.head.clear_port(&mut this.port_owner);
    }

    pub(super) fn id(&self) -> u64 {
        self.id.get()
    }

    pub(super) fn deadline(&self) -> u64 {
        self.deadline.get()
    }

    pub(super) fn hlt(&self) -> bool {
        self.hlt.get()
    }

    pub(super) fn tree_node(&self) -> u32 {
        self.tree_node.get()
    }

    pub(super) fn set_tree_node(&self, value: u32) {
        self.tree_node.set(value);
    }

    pub(super) fn tree_prev(&self) -> u32 {
        self.tree_prev.get()
    }

    pub(super) fn set_tree_prev(&self, value: u32) {
        self.tree_prev.set(value);
    }

    pub(super) fn tree_next(&self) -> u32 {
        self.tree_next.get()
    }

    pub(super) fn set_tree_next(&self, value: u32) {
        self.tree_next.set(value);
    }

    pub(super) fn triggered(&self) -> bool {
        self.triggered.get()
    }

    pub(super) fn set_triggered(&self, value: bool) {
        self.triggered.set(value);
    }

    pub(super) fn tw(self: Pin<&Self>) -> Pin<&TWheelTimer> {
        // SAFETY: `tw` is embedded in this pinned timer allocation.
        unsafe { self.map_unchecked(|entry| &entry.tw) }
    }

    pub(super) fn bif_node(self: Pin<&mut Self>) -> Pin<&mut BifTimerNode<M>> {
        // SAFETY: `bif_node` is embedded in this pinned timer allocation.
        unsafe { self.map_unchecked_mut(|entry| &mut entry.bif_node) }
    }

    pub(super) fn reset_bif_node(self: Pin<&mut Self>, worker: usize) {
        let id = self.id();
        // SAFETY: reset changes only the unlinked node's fields and leaves its address fixed.
        unsafe { self.get_unchecked_mut() }
            .bif_node
            .reset(id, worker);
    }

    pub(super) fn bif_node_ref(self: Pin<&Self>) -> &BifTimerNode<M> {
        &self.get_ref().bif_node
    }

    pub(super) fn payload(&self) -> Option<&TimerPayload<M>> {
        // SAFETY: immutable access is used only when the owning wheel is immutably borrowed.
        unsafe { (&*self.payload.get()).as_ref() }
    }

    pub(super) fn take_payload(self: Pin<&mut Self>) -> Option<TimerPayload<M>> {
        // SAFETY: only the owning wheel mutably borrows the pinned timer allocation.
        unsafe { self.get_unchecked_mut().payload.get_mut().take() }
    }
    pub(super) fn retain_bif_reference(&self) {
        self.head.retain_reference();
    }

    pub(super) fn release_wheel_reference(&self) -> bool {
        self.release_reference()
    }

    fn release_reference(&self) -> bool {
        self.head.release_reference()
    }

    pub(super) fn references(&self) -> u32 {
        self.head.references()
    }

    pub(super) fn wheel_active(self: Pin<&Self>) -> bool {
        if self.hlt() {
            self.tree_node() != u32::MAX
        } else {
            self.tw().is_active()
        }
    }

    pub(super) fn clear_owner(self: Pin<&mut Self>) {
        self.bif_node().clear_owner();
    }
}

impl<M: SignalMessage> BifTimerNode<M> {
    fn reset(&mut self, key: u64, worker: usize) {
        // SAFETY: reset is called only after the previous membership has been removed.
        debug_assert!(self.owner.is_none());
        self.key = ref_words(key);
        self.worker =
            worker as u32 | (u32::from(key & super::REF_KEY_TIMER_BIT != 0) * REF_KEY_FLAG);
        self.state.store(BIF_TIMER_ACTIVE, Ordering::Relaxed);
        self.parent = 0;
        self.left = std::ptr::null_mut();
        self.right = std::ptr::null_mut();
    }
}

/// What [`BifTimerTree::access_remote`] found for a timer in the caller's own tree.
pub(crate) struct RemoteBtmAccess {
    /// `access_btm`'s result: the time left, `None` for -1 (not active, or the cancel lost).
    pub(crate) time_left: Option<u64>,
    /// A won cancel of a timer on another wheel: `(id, worker)` for `queue_canceled_timer`.
    pub(crate) queue: Option<(u64, usize)>,
}

/// `Process.bif_timers`, protected by `ERTS_PROC_LOCK_BTM`.
pub(crate) struct BifTimerTree<M: SignalMessage> {
    root: *mut BifTimerNode<M>,
}

/// Stack cursor for one invocation of the process BIF-timer tree destruction walk.
#[derive(Clone, Copy, Default)]
pub(crate) struct BifTimerYieldCursor {
    x: *mut (),
    up: bool,
}

/// Allocated continuation for a process BIF-timer tree destruction walk that yielded.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsBifTimerYieldState), OTP-29.1.1.
pub struct BifTimerYieldState(AllocBlock);

impl BifTimerYieldState {
    const WORDS: usize = 2;

    pub(crate) fn new(cursor: BifTimerYieldCursor) -> Self {
        let mut block = AllocBlock::new(ErtsAlcType::BTM_YIELD_STATE, Self::WORDS)
            .expect("erts_alloc ERTS_ALC_T_BTM_YIELD_STATE");
        Self::write_cursor(&mut block, cursor);
        Self(block)
    }

    pub(crate) fn cursor(&self) -> BifTimerYieldCursor {
        let words = self.0.as_slice();
        BifTimerYieldCursor {
            x: words[0] as usize as *mut (),
            up: words[1] != 0,
        }
    }

    pub(crate) fn set_cursor(&mut self, cursor: BifTimerYieldCursor) {
        Self::write_cursor(&mut self.0, cursor);
    }

    fn write_cursor(block: &mut AllocBlock, cursor: BifTimerYieldCursor) {
        let words = block.as_mut_slice();
        words[0] = cursor.x as usize as u64;
        words[1] = u64::from(cursor.up);
    }
}

// SAFETY: resumed under the same process BTM lock; the cursor points to a pinned unprocessed
// timer node that remains linked in the process tree.
unsafe impl Send for BifTimerYieldState {}

// SAFETY: the root and node links are only accessed under `Process.btm`'s mutex.
unsafe impl<M: SignalMessage> Send for BifTimerTree<M> {}

impl<M: SignalMessage> Default for BifTimerTree<M> {
    fn default() -> Self {
        Self {
            root: std::ptr::null_mut(),
        }
    }
}

impl<M: SignalMessage> BifTimerTree<M> {
    pub(crate) fn len(&self) -> usize {
        let mut len = 0;
        self.for_each(|_, _| len += 1);
        len
    }

    pub(crate) fn insert(&mut self, node: Pin<&mut BifTimerNode<M>>) {
        // Port of erts/emulator/beam/erl_hl_timer.c:580-637 (proc_btm_rbt_insert),
        // using erl_rbtree.h, OTP-29.1.1.
        // SAFETY: the caller owns a pinned timer node for the duration of insertion.
        let node = unsafe { Pin::get_unchecked_mut(node) as *mut BifTimerNode<M> };
        assert!(parent(node).is_null() && left(node).is_null() && right(node).is_null());

        let mut parent_node = std::ptr::null_mut();
        let mut cursor = self.root;
        while !cursor.is_null() {
            parent_node = cursor;
            cursor = if refn_is_lt(node_key(node), node_key(cursor)) {
                left(cursor)
            } else {
                right(cursor)
            };
        }
        set_parent(node, parent_node);
        set_left(node, std::ptr::null_mut());
        set_right(node, std::ptr::null_mut());
        set_red(node, true);
        if parent_node.is_null() {
            self.root = node;
        } else if refn_is_lt(node_key(node), node_key(parent_node)) {
            set_left(parent_node, node);
        } else {
            set_right(parent_node, node);
        }
        self.insert_fixup(node);
    }

    /// Destroy the process BTM tree in OTP's post-order walk, resuming at its saved cursor.
    // Port of erts/emulator/beam/erl_rbtree.h (foreach_unordered__,
    // proc_btm_rbt_foreach_destroy_yielding), OTP-29.1.1.
    pub(crate) fn foreach_destroy_yielding(
        &mut self,
        state: &mut BifTimerYieldCursor,
        mut reds: isize,
        mut op: impl FnMut(Pin<&mut BifTimerNode<M>>, isize) -> isize,
    ) -> isize {
        let resume = !state.x.is_null();
        let mut x = if resume {
            debug_assert!(state.up);
            state.x.cast::<BifTimerNode<M>>()
        } else {
            self.root
        };
        if x.is_null() {
            return reds;
        }

        if resume {
            // `foreach_unordered__` jumps directly to `restart_up`, before the reduction check.
            // The saved callback is therefore always completed on resume.
            // SAFETY: the saved cursor remains an unprocessed node in the process tree.
            let p = parent(x);
            // SAFETY: BIF timer nodes are embedded in pinned timer allocations.
            reds -= op(unsafe { Pin::new_unchecked(&mut *x) }, reds);
            if p.is_null() {
                self.root = std::ptr::null_mut();
                state.x = std::ptr::null_mut();
                state.up = false;
                return if reds <= 0 { 1 } else { reds };
            }
            let sibling = right(p);
            if !sibling.is_null() && sibling != x {
                x = sibling;
            } else {
                x = p;
                loop {
                    if reds <= 0 {
                        state.x = x.cast();
                        state.up = true;
                        return 0;
                    }
                    // SAFETY: the node is an unprocessed ancestor in the process tree.
                    let p = parent(x);
                    // SAFETY: BIF timer nodes are embedded in pinned timer allocations.
                    reds -= op(unsafe { Pin::new_unchecked(&mut *x) }, reds);
                    if p.is_null() {
                        self.root = std::ptr::null_mut();
                        state.x = std::ptr::null_mut();
                        state.up = false;
                        return if reds <= 0 { 1 } else { reds };
                    }
                    let sibling = right(p);
                    if !sibling.is_null() && sibling != x {
                        x = sibling;
                        break;
                    }
                    x = p;
                }
            }
        }

        loop {
            loop {
                let child = left(x);
                if !child.is_null() {
                    x = child;
                    continue;
                }
                let child = right(x);
                if child.is_null() {
                    break;
                }
                x = child;
            }

            loop {
                if reds <= 0 {
                    state.x = x.cast();
                    state.up = true;
                    return 0;
                }
                // Capture the parent before the callback can retire the timer allocation.
                // SAFETY: `x` is a live node reachable from the tree under its BTM lock.
                let p = parent(x);
                // SAFETY: BIF timer nodes are embedded in pinned timer allocations.
                reds -= op(unsafe { Pin::new_unchecked(&mut *x) }, reds);
                if p.is_null() {
                    self.root = std::ptr::null_mut();
                    state.x = std::ptr::null_mut();
                    state.up = false;
                    return if reds <= 0 { 1 } else { reds };
                }
                let sibling = right(p);
                if !sibling.is_null() && sibling != x {
                    x = sibling;
                    break;
                }
                x = p;
            }
        }
    }

    pub(crate) fn remove(&mut self, node: Pin<&mut BifTimerNode<M>>) {
        // Port of erts/emulator/beam/erl_hl_timer.c:580-637 (proc_btm_rbt_delete),
        // using erl_rbtree.h, OTP-29.1.1.
        // SAFETY: the caller owns a pinned timer node for the duration of removal.
        let node = unsafe { Pin::get_unchecked_mut(node) as *mut BifTimerNode<M> };
        self.delete(node);
    }

    /// `proc_btm_rbt_delete` of a linked node; the node stays pinned in its timer allocation.
    fn delete(&mut self, node: *mut BifTimerNode<M>) {
        let mut moved = node;
        let mut moved_red = is_red(moved);
        let child;
        let child_parent;
        if left(node).is_null() {
            child = right(node);
            child_parent = parent(node);
            self.transplant(node, child);
        } else if right(node).is_null() {
            child = left(node);
            child_parent = parent(node);
            self.transplant(node, child);
        } else {
            moved = minimum(right(node));
            moved_red = is_red(moved);
            child = right(moved);
            if parent(moved) == node {
                child_parent = moved;
                if !child.is_null() {
                    set_parent(child, moved);
                }
            } else {
                child_parent = parent(moved);
                self.transplant(moved, child);
                let node_right = right(node);
                set_right(moved, node_right);
                set_parent(node_right, moved);
            }
            self.transplant(node, moved);
            let node_left = left(node);
            set_left(moved, node_left);
            set_parent(node_left, moved);
            set_red(moved, is_red(node));
        }
        if !moved_red {
            self.delete_fixup(child, child_parent);
        }
        set_parent(node, std::ptr::null_mut());
        set_left(node, std::ptr::null_mut());
        set_right(node, std::ptr::null_mut());
        set_red(node, false);
    }

    /// `proc_btm_rbt_lookup(c_p->bif_timers, trefn)`.
    // Port of erts/emulator/beam/erl_rbtree.h (rbt_lookup) as erl_hl_timer.c instantiates it
    // for proc_btm, OTP-29.1.1.
    fn lookup(&self, key: u64) -> Option<*mut BifTimerNode<M>> {
        let key = ref_words(key);
        let mut x = self.root;
        while !x.is_null() {
            let x_key = node_key(x);
            if x_key == key {
                return Some(x);
            }
            x = if refn_is_lt(key, x_key) {
                left(x)
            } else {
                right(x)
            };
        }
        None
    }

    /// The caller's half of `try_access_sched_remote_btm`, under the caller's BTM lock: the
    /// timer aimed at the caller is looked up in its own tree and read or canceled in place
    /// (`access_btm`), whichever scheduler's wheel holds it. `None` when the tree does not hold
    /// it (a request to the owning scheduler is needed); otherwise the time left (`None` for
    /// -1) and, for a cancel that won, the `(id, worker)` to put on the owner's canceled-timer
    /// queue (`queue_canceled_timer`).
    // Port of erts/emulator/beam/erl_hl_timer.c (try_access_sched_remote_btm, access_btm,
    // cancel_bif_timer, get_time_left), OTP-29.1.1.
    pub(crate) fn access_remote(
        &mut self,
        key: u64,
        cancel: bool,
        now: u64,
    ) -> Option<RemoteBtmAccess> {
        let x = self.lookup(key)?;
        let node = node_ref(x);
        // `timeout` is set before the node is linked and never changes while it is.
        let time_left = node.timer_entry().deadline().saturating_sub(now);
        if !cancel {
            return Some(RemoteBtmAccess {
                time_left: node.is_active().then_some(time_left),
                queue: None,
            });
        }
        // cancel_bif_timer: the state CAS decides between this cancel and the timeout.
        if !node.cancel() {
            return Some(RemoteBtmAccess {
                time_left: None,
                queue: None,
            });
        }
        self.delete(x);
        // `tmr->btm.proc_tree.parent = ERTS_HLT_PFIELD_NOT_IN_TABLE`.
        set_parent(x, BTM_NOT_IN_TREE as *mut BifTimerNode<M>);
        let _ = node.release_timer_btm_reference();
        let id = ref_key(node.key, node.worker & REF_KEY_FLAG != 0);
        let worker = (node.worker & !REF_KEY_FLAG) as usize;
        Some(RemoteBtmAccess {
            time_left: Some(time_left),
            queue: Some((id, worker)),
        })
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> Vec<(u64, usize)> {
        let mut result = Vec::new();
        self.for_each(|key, worker| result.push((key, worker)));
        result
    }

    /// Traverse each timer without an auxiliary stack.
    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_foreach), OTP-29.1.1.
    pub(crate) fn for_each(&self, mut op: impl FnMut(u64, usize)) {
        let mut node = self.root;
        if node.is_null() {
            return;
        }
        loop {
            while !left(node).is_null() {
                node = left(node);
            }
            let child = right(node);
            if !child.is_null() {
                node = child;
                continue;
            }
            loop {
                let entry = node_ref(node);
                op(
                    ref_key(entry.key, entry.worker & REF_KEY_FLAG != 0),
                    (entry.worker & !REF_KEY_FLAG) as usize,
                );
                let p = parent(node);
                if p.is_null() {
                    return;
                }
                let sibling = right(p);
                if !sibling.is_null() && sibling != node {
                    node = sibling;
                    break;
                }
                node = p;
            }
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_insert), OTP-29.1.1.
    fn insert_fixup(&mut self, mut node: *mut BifTimerNode<M>) {
        while is_red(parent(node)) {
            let p = parent(node);
            let g = parent(p);
            if p == left(g) {
                let uncle = right(g);
                if is_red(uncle) {
                    set_red(p, false);
                    set_red(uncle, false);
                    set_red(g, true);
                    node = g;
                } else {
                    if node == right(p) {
                        node = p;
                        self.rotate_left(node);
                    }
                    let p = parent(node);
                    let g = parent(p);
                    set_red(p, false);
                    set_red(g, true);
                    self.rotate_right(g);
                }
            } else {
                let uncle = left(g);
                if is_red(uncle) {
                    set_red(p, false);
                    set_red(uncle, false);
                    set_red(g, true);
                    node = g;
                } else {
                    if node == left(p) {
                        node = p;
                        self.rotate_right(node);
                    }
                    let p = parent(node);
                    let g = parent(p);
                    set_red(p, false);
                    set_red(g, true);
                    self.rotate_left(g);
                }
            }
        }
        set_red(self.root, false);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_insert), OTP-29.1.1.
    fn rotate_left(&mut self, x: *mut BifTimerNode<M>) {
        let y = right(x);
        let beta = left(y);
        set_right(x, beta);
        set_parent(beta, x);
        let p = parent(x);
        set_parent(y, p);
        if p.is_null() {
            self.root = y;
        } else if x == left(p) {
            set_left(p, y);
        } else {
            set_right(p, y);
        }
        set_left(y, x);
        set_parent(x, y);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_insert), OTP-29.1.1.
    fn rotate_right(&mut self, x: *mut BifTimerNode<M>) {
        let y = left(x);
        let beta = right(y);
        set_left(x, beta);
        set_parent(beta, x);
        let p = parent(x);
        set_parent(y, p);
        if p.is_null() {
            self.root = y;
        } else if x == right(p) {
            set_right(p, y);
        } else {
            set_left(p, y);
        }
        set_right(y, x);
        set_parent(x, y);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_delete), OTP-29.1.1.
    fn transplant(&mut self, old: *mut BifTimerNode<M>, new: *mut BifTimerNode<M>) {
        let p = parent(old);
        if p.is_null() {
            self.root = new;
        } else if old == left(p) {
            set_left(p, new);
        } else {
            set_right(p, new);
        }
        set_parent(new, p);
    }

    // Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_delete), OTP-29.1.1.
    fn delete_fixup(&mut self, mut node: *mut BifTimerNode<M>, mut p: *mut BifTimerNode<M>) {
        while node != self.root && !is_red(node) {
            if p.is_null() {
                break;
            }
            if node == left(p) {
                let mut sibling = right(p);
                if is_red(sibling) {
                    set_red(sibling, false);
                    set_red(p, true);
                    self.rotate_left(p);
                    sibling = right(p);
                }
                if !is_red(left(sibling)) && !is_red(right(sibling)) {
                    set_red(sibling, true);
                    node = p;
                    p = parent(node);
                } else {
                    if !is_red(right(sibling)) {
                        let sibling_left = left(sibling);
                        set_red(sibling_left, false);
                        set_red(sibling, true);
                        self.rotate_right(sibling);
                        sibling = right(p);
                    }
                    set_red(sibling, is_red(p));
                    set_red(p, false);
                    set_red(right(sibling), false);
                    self.rotate_left(p);
                    node = self.root;
                    p = std::ptr::null_mut();
                }
            } else {
                let mut sibling = left(p);
                if is_red(sibling) {
                    set_red(sibling, false);
                    set_red(p, true);
                    self.rotate_right(p);
                    sibling = left(p);
                }
                if !is_red(right(sibling)) && !is_red(left(sibling)) {
                    set_red(sibling, true);
                    node = p;
                    p = parent(node);
                } else {
                    if !is_red(left(sibling)) {
                        let sibling_right = right(sibling);
                        set_red(sibling_right, false);
                        set_red(sibling, true);
                        self.rotate_left(sibling);
                        sibling = left(p);
                    }
                    set_red(sibling, is_red(p));
                    set_red(p, false);
                    set_red(left(sibling), false);
                    self.rotate_right(p);
                    node = self.root;
                    p = std::ptr::null_mut();
                }
            }
        }
        set_red(node, false);
    }
}

// Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_delete), OTP-29.1.1.
fn minimum<M: SignalMessage>(mut node: *mut BifTimerNode<M>) -> *mut BifTimerNode<M> {
    while !left(node).is_null() {
        node = left(node);
    }
    node
}

// Port of erts/emulator/beam/erl_rbtree.h (proc_btm_rbt_insert/delete), OTP-29.1.1.
fn node_key<M: SignalMessage>(node: *mut BifTimerNode<M>) -> [u32; 3] {
    node_ref(node).key
}

/// A linked node of the process tree, read under its BTM lock.
fn node_ref<'a, M: SignalMessage>(node: *mut BifTimerNode<M>) -> &'a BifTimerNode<M> {
    // SAFETY: callers pass a non-null node held by a live timer or reachable from the root of
    // a process tree whose BTM lock they hold; the tree reference keeps its timer allocated.
    unsafe { &*node }
}

// Port of erts/emulator/beam/erl_hl_timer.c:319-337 (refn_is_lt/refn_is_eq), OTP-29.1.1.
fn refn_is_lt(x: [u32; 3], y: [u32; 3]) -> bool {
    x[2] < y[2] || (x[2] == y[2] && (x[1] < y[1] || (x[1] == y[1] && x[0] < y[0])))
}

// Port of erts/emulator/beam/erl_bif_unique.h (erts_get_ref_numbers_value), OTP-29.1.1.
fn ref_key(words: [u32; 3], marked: bool) -> u64 {
    crate::unique::ordinary_ref_key(words) | (u64::from(marked) * super::REF_KEY_TIMER_BIT)
}

// Port of erts/emulator/beam/erl_bif_unique.h (erts_set_ref_numbers), OTP-29.1.1.
fn ref_words(key: u64) -> [u32; 3] {
    crate::unique::ordinary_ref_words(key & !super::REF_KEY_TIMER_BIT)
}

// Port of erts/emulator/beam/erl_hl_timer.c (proc_btm_rbt_* parent accessors), OTP-29.1.1.
fn parent<M: SignalMessage>(node: *mut BifTimerNode<M>) -> *mut BifTimerNode<M> {
    if node.is_null() {
        std::ptr::null_mut()
    } else {
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        let parent = unsafe { (*node).parent };
        if parent == BTM_NOT_IN_TREE {
            std::ptr::null_mut()
        } else {
            (parent & !3) as *mut BifTimerNode<M>
        }
    }
}

fn left<M: SignalMessage>(node: *mut BifTimerNode<M>) -> *mut BifTimerNode<M> {
    if node.is_null() {
        std::ptr::null_mut()
    } else {
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        unsafe { (*node).left }
    }
}

fn right<M: SignalMessage>(node: *mut BifTimerNode<M>) -> *mut BifTimerNode<M> {
    if node.is_null() {
        std::ptr::null_mut()
    } else {
        // SAFETY: non-null tree nodes stay allocated while they are linked.
        unsafe { (*node).right }
    }
}

fn is_red<M: SignalMessage>(node: *mut BifTimerNode<M>) -> bool {
    if node.is_null() {
        false
    } else {
        // SAFETY: non-null tree nodes stay allocated while the tree's BTM lock is held.
        unsafe { (*node).parent & 1 != 0 }
    }
}

fn set_parent<M: SignalMessage>(node: *mut BifTimerNode<M>, value: *mut BifTimerNode<M>) {
    if !node.is_null() {
        // SAFETY: non-null tree nodes stay allocated while the tree's BTM lock is held.
        unsafe {
            let flags = (*node).parent & 3;
            (*node).parent = value as usize | flags;
        };
    }
}

fn set_left<M: SignalMessage>(node: *mut BifTimerNode<M>, value: *mut BifTimerNode<M>) {
    if !node.is_null() {
        // SAFETY: non-null tree nodes stay allocated while the tree's BTM lock is held.
        unsafe { (*node).left = value };
    }
}

fn set_right<M: SignalMessage>(node: *mut BifTimerNode<M>, value: *mut BifTimerNode<M>) {
    if !node.is_null() {
        // SAFETY: non-null tree nodes stay allocated while the tree's BTM lock is held.
        unsafe { (*node).right = value };
    }
}

fn set_red<M: SignalMessage>(node: *mut BifTimerNode<M>, value: bool) {
    if !node.is_null() {
        // SAFETY: non-null tree nodes stay allocated while the tree's BTM lock is held.
        unsafe {
            if value {
                (*node).parent |= 1;
            } else {
                (*node).parent &= !1;
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate<M: SignalMessage>(
        node: *mut BifTimerNode<M>,
        low: Option<[u32; 3]>,
        high: Option<[u32; 3]>,
    ) -> (usize, usize) {
        if node.is_null() {
            return (1, 0);
        }
        let key = node_key(node);
        assert!(low.is_none_or(|bound| refn_is_lt(bound, key)));
        assert!(high.is_none_or(|bound| refn_is_lt(key, bound)));
        let l = left(node);
        let r = right(node);
        if is_red(node) {
            assert!(!is_red(l) && !is_red(r));
        }
        if !l.is_null() {
            assert_eq!(parent(l), node);
        }
        if !r.is_null() {
            assert_eq!(parent(r), node);
        }
        let (lb, ln) = validate(l, low, Some(key));
        let (rb, rn) = validate(r, Some(key), high);
        assert_eq!(lb, rb, "black height at key {key:?}");
        (lb + usize::from(!is_red(node)), ln + rn + 1)
    }

    fn validate_tree(tree: &BifTimerTree<u32>) {
        assert!(!is_red(tree.root));
        assert_eq!(parent(tree.root), std::ptr::null_mut());
        let count = validate(tree.root, None, None).1;
        assert_eq!(tree.len(), count);
        assert_eq!(tree.entries().len(), count);
    }

    fn post_order(node: *mut BifTimerNode<u32>, out: &mut Vec<u64>) {
        if node.is_null() {
            return;
        }
        post_order(left(node), out);
        post_order(right(node), out);
        let node_key = node_key(node);
        out.push(ref_key(node_key, false));
    }

    #[test]
    fn intrusive_process_tree_insert_delete_fixups_preserve_invariants() {
        let mut tree = BifTimerTree::<u32>::default();
        let mut nodes = (1..=2_000)
            .map(|key| BifTimerNode::new(key, key as usize % 8))
            .collect::<Vec<_>>();
        let mut order: Vec<usize> = (0..nodes.len()).collect();
        let mut seed = 0x1234_5678_u64;
        for i in (1..order.len()).rev() {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            order.swap(i, seed as usize % (i + 1));
        }
        for &index in &order {
            tree.insert(nodes[index].as_mut());
            validate_tree(&tree);
        }
        for &index in order.iter().rev() {
            tree.remove(nodes[index].as_mut());
            validate_tree(&tree);
        }
        assert_eq!(tree.len(), 0);
    }

    #[test]
    fn process_tree_destroy_walk_resumes_at_the_saved_post_order_cursor() {
        let mut tree = BifTimerTree::<u32>::default();
        let mut nodes = (1..=127)
            .map(|key| BifTimerNode::new(key, key as usize % 8))
            .collect::<Vec<_>>();
        for (index, node) in nodes.iter_mut().enumerate() {
            tree.insert(node.as_mut());
            assert_eq!(index + 1, tree.len());
        }

        let mut expected = Vec::new();
        post_order(tree.root, &mut expected);
        let mut actual = Vec::new();
        let mut state = BifTimerYieldCursor::default();
        let mut complete = tree.foreach_destroy_yielding(&mut state, 0, |mut node, _| {
            let (id, _, _) = node.as_mut().exit_cancel();
            actual.push(id);
            80
        }) > 0;
        while !complete {
            complete = tree.foreach_destroy_yielding(&mut state, 80, |mut node, _| {
                let (id, _, _) = node.as_mut().exit_cancel();
                actual.push(id);
                80
            }) > 0;
        }
        assert_eq!(actual, expected);
        assert!(tree.root.is_null());
        assert!(state.x.is_null());
        assert!(!state.up);
    }

    #[test]
    fn wheel_and_process_tree_references_keep_the_embedded_node_alive() {
        let mut entry = Entry::<u32>::new();
        entry.as_mut().initialize(
            17,
            100,
            false,
            TimerPayload::Message(crate::Pid::new(3, 1), 1, false),
            None,
        );
        entry.as_ref().get_ref().retain_bif_reference();

        assert!(!entry.as_ref().get_ref().release_wheel_reference());
        assert!(entry.as_ref().bif_node_ref().release_timer_btm_reference());
        assert_eq!(entry.as_ref().get_ref().references(), 0);
    }
}
