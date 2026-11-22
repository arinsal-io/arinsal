//! The scheduler's timer service on top of its timer wheel.
//!
//! Port of erts/emulator/beam/erl_hl_timer.c (the timer service: `ErtsHLTimerService` with its
//! wheel timers, the time tree of timers too far ahead for the wheel and the service timer that
//! fires the earliest of them), OTP-29.1.1. The wheel itself is [`crate::twheel`] (time.c).

mod raw;

use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::Arc;

use crate::twheel::{TIMER_WHEEL_MSEC, TWheelTimer, TimeoutContext, TimerWheel};

use crate::Pid;
pub(crate) use raw::ScheduleLaterCleanup;
use raw::TimerPtr;

pub(crate) use raw::BifTimerYieldCursor;
pub use raw::BifTimerYieldState;
use raw::BtmTree;
pub use raw::PortTimerReceiver;
pub(crate) use raw::with_scheduler_timer_service;
pub(crate) use raw::{BifTimerOwner, BifTimerTree};

const NIL: u32 = u32::MAX;

struct TreeNode {
    key: u64,
    parent: u32,
    left: u32,
    right: u32,
    red: bool,
    /// First and last timer (`*mut Entry`) at this key; null when none.
    head: *mut (),
    tail: *mut (),
}

/// Safe arena-backed form of OTP's intrusive red-black tree.
struct TimerTree {
    nodes: Vec<Option<TreeNode>>,
    free: Vec<u32>,
    root: u32,
}

impl TimerTree {
    // Port of erts/emulator/beam/erl_hl_timer.c:343-347, OTP-29.1.1.
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            free: Vec::new(),
            root: NIL,
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:349-378, OTP-29.1.1.
    fn node(&self, index: u32) -> &TreeNode {
        self.nodes[index as usize]
            .as_ref()
            .expect("live timer tree node")
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:349-378, OTP-29.1.1.
    fn node_mut(&mut self, index: u32) -> &mut TreeNode {
        self.nodes[index as usize]
            .as_mut()
            .expect("live timer tree node")
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:365-376, OTP-29.1.1.
    fn parent(&self, index: u32) -> u32 {
        if index == NIL {
            NIL
        } else {
            self.node(index).parent
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:373-376, OTP-29.1.1.
    fn left(&self, index: u32) -> u32 {
        if index == NIL {
            NIL
        } else {
            self.node(index).left
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:373-376, OTP-29.1.1.
    fn right(&self, index: u32) -> u32 {
        if index == NIL {
            NIL
        } else {
            self.node(index).right
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:349-356, OTP-29.1.1.
    fn red(&self, index: u32) -> bool {
        index != NIL && self.node(index).red
    }

    // Port of erts/emulator/beam/erl_rbtree.h: insert and left/right rotations, OTP-29.1.1.
    fn insert_node(&mut self, key: u64) -> u32 {
        let mut parent = NIL;
        let mut cursor = self.root;
        while cursor != NIL {
            parent = cursor;
            match key.cmp(&self.node(cursor).key) {
                std::cmp::Ordering::Less => cursor = self.node(cursor).left,
                std::cmp::Ordering::Greater => cursor = self.node(cursor).right,
                std::cmp::Ordering::Equal => return cursor,
            }
        }
        let index = self.free.pop().unwrap_or_else(|| {
            let index = u32::try_from(self.nodes.len()).expect("timer tree index overflow");
            self.nodes.push(None);
            index
        });
        self.nodes[index as usize] = Some(TreeNode {
            key,
            parent,
            left: NIL,
            right: NIL,
            red: true,
            head: std::ptr::null_mut(),
            tail: std::ptr::null_mut(),
        });
        if parent == NIL {
            self.root = index;
        } else if key < self.node(parent).key {
            self.node_mut(parent).left = index;
        } else {
            self.node_mut(parent).right = index;
        }
        self.insert_fixup(index);
        index
    }

    // Port of erts/emulator/beam/erl_rbtree.h:565-599, OTP-29.1.1.
    fn rotate_left(&mut self, x: u32) {
        let y = self.right(x);
        let beta = self.left(y);
        self.node_mut(x).right = beta;
        if beta != NIL {
            self.node_mut(beta).parent = x;
        }
        let parent = self.parent(x);
        self.node_mut(y).parent = parent;
        if parent == NIL {
            self.root = y;
        } else if x == self.left(parent) {
            self.node_mut(parent).left = y;
        } else {
            self.node_mut(parent).right = y;
        }
        self.node_mut(y).left = x;
        self.node_mut(x).parent = y;
    }

    // Port of erts/emulator/beam/erl_rbtree.h:602-637, OTP-29.1.1.
    fn rotate_right(&mut self, x: u32) {
        let y = self.left(x);
        let beta = self.right(y);
        self.node_mut(x).left = beta;
        if beta != NIL {
            self.node_mut(beta).parent = x;
        }
        let parent = self.parent(x);
        self.node_mut(y).parent = parent;
        if parent == NIL {
            self.root = y;
        } else if x == self.right(parent) {
            self.node_mut(parent).right = y;
        } else {
            self.node_mut(parent).left = y;
        }
        self.node_mut(y).right = x;
        self.node_mut(x).parent = y;
    }

    // Port of erts/emulator/beam/erl_rbtree.h: insert balancing, OTP-29.1.1.
    fn insert_fixup(&mut self, mut z: u32) {
        while self.red(self.parent(z)) {
            let parent = self.parent(z);
            let grand = self.parent(parent);
            if parent == self.left(grand) {
                let uncle = self.right(grand);
                if self.red(uncle) {
                    self.node_mut(parent).red = false;
                    self.node_mut(uncle).red = false;
                    self.node_mut(grand).red = true;
                    z = grand;
                } else {
                    if z == self.right(parent) {
                        z = parent;
                        self.rotate_left(z);
                    }
                    let parent = self.parent(z);
                    let grand = self.parent(parent);
                    self.node_mut(parent).red = false;
                    self.node_mut(grand).red = true;
                    self.rotate_right(grand);
                }
            } else {
                let uncle = self.left(grand);
                if self.red(uncle) {
                    self.node_mut(parent).red = false;
                    self.node_mut(uncle).red = false;
                    self.node_mut(grand).red = true;
                    z = grand;
                } else {
                    if z == self.left(parent) {
                        z = parent;
                        self.rotate_right(z);
                    }
                    let parent = self.parent(z);
                    let grand = self.parent(parent);
                    self.node_mut(parent).red = false;
                    self.node_mut(grand).red = true;
                    self.rotate_left(grand);
                }
            }
        }
        if self.root != NIL {
            self.node_mut(self.root).red = false;
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h:718-726, OTP-29.1.1.
    fn minimum(&self, mut node: u32) -> u32 {
        while self.left(node) != NIL {
            node = self.left(node);
        }
        node
    }

    // Port of erts/emulator/beam/erl_rbtree.h:649-682, OTP-29.1.1.
    fn transplant(&mut self, old: u32, new: u32) {
        let parent = self.parent(old);
        if parent == NIL {
            self.root = new;
        } else if old == self.left(parent) {
            self.node_mut(parent).left = new;
        } else {
            self.node_mut(parent).right = new;
        }
        if new != NIL {
            self.node_mut(new).parent = parent;
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h:705-925, OTP-29.1.1.
    fn delete(&mut self, z: u32) {
        let mut y = z;
        let mut y_red = self.red(y);
        let x;
        let x_parent;
        if self.left(z) == NIL {
            x = self.right(z);
            x_parent = self.parent(z);
            self.transplant(z, x);
        } else if self.right(z) == NIL {
            x = self.left(z);
            x_parent = self.parent(z);
            self.transplant(z, x);
        } else {
            y = self.minimum(self.right(z));
            y_red = self.red(y);
            x = self.right(y);
            if self.parent(y) == z {
                x_parent = y;
                if x != NIL {
                    self.node_mut(x).parent = y;
                }
            } else {
                x_parent = self.parent(y);
                self.transplant(y, x);
                let z_right = self.right(z);
                self.node_mut(y).right = z_right;
                self.node_mut(z_right).parent = y;
            }
            self.transplant(z, y);
            let z_left = self.left(z);
            self.node_mut(y).left = z_left;
            self.node_mut(z_left).parent = y;
            self.node_mut(y).red = self.red(z);
        }
        if !y_red {
            self.delete_fixup(x, x_parent);
        }
        self.nodes[z as usize] = None;
        self.free.push(z);
    }

    // Port of erts/emulator/beam/erl_rbtree.h:774-919, OTP-29.1.1.
    fn delete_fixup(&mut self, mut x: u32, mut parent: u32) {
        while x != self.root && !self.red(x) {
            if parent == NIL {
                break;
            }
            if x == self.left(parent) {
                let mut sibling = self.right(parent);
                if self.red(sibling) {
                    self.node_mut(sibling).red = false;
                    self.node_mut(parent).red = true;
                    self.rotate_left(parent);
                    sibling = self.right(parent);
                }
                if !self.red(self.left(sibling)) && !self.red(self.right(sibling)) {
                    if sibling != NIL {
                        self.node_mut(sibling).red = true;
                    }
                    x = parent;
                    parent = self.parent(x);
                } else {
                    if !self.red(self.right(sibling)) {
                        let left = self.left(sibling);
                        if left != NIL {
                            self.node_mut(left).red = false;
                        }
                        if sibling != NIL {
                            self.node_mut(sibling).red = true;
                            self.rotate_right(sibling);
                        }
                        sibling = self.right(parent);
                    }
                    if sibling != NIL {
                        self.node_mut(sibling).red = self.red(parent);
                    }
                    self.node_mut(parent).red = false;
                    let right = self.right(sibling);
                    if right != NIL {
                        self.node_mut(right).red = false;
                    }
                    self.rotate_left(parent);
                    x = self.root;
                    parent = NIL;
                }
            } else {
                let mut sibling = self.left(parent);
                if self.red(sibling) {
                    self.node_mut(sibling).red = false;
                    self.node_mut(parent).red = true;
                    self.rotate_right(parent);
                    sibling = self.left(parent);
                }
                if !self.red(self.right(sibling)) && !self.red(self.left(sibling)) {
                    if sibling != NIL {
                        self.node_mut(sibling).red = true;
                    }
                    x = parent;
                    parent = self.parent(x);
                } else {
                    if !self.red(self.left(sibling)) {
                        let right = self.right(sibling);
                        if right != NIL {
                            self.node_mut(right).red = false;
                        }
                        if sibling != NIL {
                            self.node_mut(sibling).red = true;
                            self.rotate_left(sibling);
                        }
                        sibling = self.left(parent);
                    }
                    if sibling != NIL {
                        self.node_mut(sibling).red = self.red(parent);
                    }
                    self.node_mut(parent).red = false;
                    let left = self.left(sibling);
                    if left != NIL {
                        self.node_mut(left).red = false;
                    }
                    self.rotate_right(parent);
                    x = self.root;
                    parent = NIL;
                }
            }
        }
        if x != NIL {
            self.node_mut(x).red = false;
        }
    }

    // Port of erts/emulator/beam/erl_rbtree.h: smallest and lookup, OTP-29.1.1.
    fn first_at_or_before(&self, limit: u64) -> Option<u32> {
        if self.root == NIL {
            return None;
        }
        let first = self.minimum(self.root);
        (self.node(first).key <= limit).then_some(first)
    }

    /// Every node with its timers, in arena order.
    fn for_each(&self, mut op: impl FnMut(&TreeNode)) {
        self.nodes.iter().flatten().for_each(&mut op);
    }

    fn find(&self, key: u64) -> Option<u32> {
        let mut cursor = self.root;
        while cursor != NIL {
            let node = self.node(cursor);
            match key.cmp(&node.key) {
                std::cmp::Ordering::Less => cursor = node.left,
                std::cmp::Ordering::Greater => cursor = node.right,
                std::cmp::Ordering::Equal => return Some(cursor),
            }
        }
        None
    }
}

/// `roflgs & ERTS_TMR_ROFLG_SID_MASK` of the timer a handle word names: the one-based id of
/// the scheduler whose service owns it. The handle's reference keeps the timer live.
pub(crate) fn timer_sid<M: crate::SignalMessage>(timer: u64) -> usize {
    TimerPtr::<M>::from_word(timer).sid()
}

/// The timer a time-tree or id-index link names.
fn tree_timer<M: crate::SignalMessage>(link: *mut ()) -> Option<TimerPtr<M>> {
    (!link.is_null()).then(|| TimerPtr::from_arg(link))
}

fn tree_link<M: crate::SignalMessage>(timer: Option<TimerPtr<M>>) -> *mut () {
    timer.map_or(std::ptr::null_mut(), TimerPtr::as_arg)
}

/// Marks a timer id taken from an Erlang reference key, apart from the sequential ids.
pub(crate) const REF_KEY_TIMER_BIT: u64 = 1 << 63;

/// A timer started with an Erlang reference (`send_after`, `start_timer`): it is in
/// `btm_tree` by that reference's `refn`.
fn is_bif_timer_id(id: u64) -> bool {
    id & REF_KEY_TIMER_BIT != 0
}

/// Reference returned by a timer operation.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TimerRef {
    pub(crate) worker: usize,
    pub(crate) id: u64,
}

impl TimerRef {
    /// The reference as one word (worker in the top 16 bits, timer id below), for owners that
    /// keep it outside this crate.
    pub fn to_bits(self) -> u64 {
        ((self.worker as u64) << 48) | (self.id & ((1 << 48) - 1))
    }

    /// Inverse of [`TimerRef::to_bits`].
    pub fn from_bits(bits: u64) -> Self {
        Self {
            worker: (bits >> 48) as usize,
            id: bits & ((1 << 48) - 1),
        }
    }

    /// One-based scheduler that owns this timer's wheel.
    pub fn worker_id(self) -> usize {
        self.worker + 1
    }

    /// Stable numeric identity for the VM's reference representation.
    pub fn id(self) -> u64 {
        self.id
    }

    /// The reference key a BIF timer was started with, `None` for other timers.
    pub fn ref_key(self) -> Option<u64> {
        self.timer_id().ref_key()
    }

    /// The timer's identity without its owning wheel.
    pub fn timer_id(self) -> TimerId {
        TimerId(self.id)
    }

    /// The timer a reference key names: its wheel is the scheduler whose thread id the key
    /// carries, so no table maps references to timers.
    // Port of erts/emulator/beam/erl_hl_timer.c:2237 (access_bif_timer): the scheduler is
    // found through erts_get_ref_numbers_thr_id, OTP-29.1.1. `workers` is the scheduler count;
    // keys made on other threads (dirty schedulers) are spread by their counter.
    pub fn from_ref_key(key: u64, workers: usize) -> TimerRef {
        let thr_id = (key >> 48) as usize;
        let worker = if (1..=workers).contains(&thr_id) {
            thr_id - 1
        } else {
            (key & ((1 << 48) - 1)) as usize % workers
        };
        TimerRef {
            worker,
            id: key | REF_KEY_TIMER_BIT,
        }
    }
}

/// A fired timer as its timeout event names it: the timer id without the owning wheel, which
/// only a cancel or a read of a running timer needs. One word, so a queued timeout event is no
/// wider than a monitor DOWN signal.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct TimerId(pub(crate) u64);

impl TimerId {
    /// Stable numeric identity for the VM's reference representation.
    pub fn id(self) -> u64 {
        self.0
    }

    /// The reference key a BIF timer was started with, `None` for other timers.
    pub fn ref_key(self) -> Option<u64> {
        (self.0 & REF_KEY_TIMER_BIT != 0).then_some(self.0 & !REF_KEY_TIMER_BIT)
    }
}

fn payload_message<M>(payload: &TimerPayload<M>) -> Option<&M> {
    match payload {
        TimerPayload::Message(_, message, _) | TimerPayload::ResolvedMessage(_, message, _) => {
            Some(message)
        }
        _ => None,
    }
}

/// Work emitted when a timer expires.
pub(crate) enum TimerPayload<M> {
    Message(Pid, M, bool),
    ResolvedMessage(Arc<dyn Fn() -> Option<Pid> + Send + Sync>, M, bool),
    Wake(Pid),
    /// Runtime callback owned by a process (erts `erts_start_timer_callback`).
    Callback(Pid, crate::TimerCallback<M>),
    /// A port timeout's `ErtsTmrHead` carries its receiver pointer separately.
    Port,
    /// The aux work timer (`start_aux_work_timer`): its callback is `aux_work_timeout`.
    AuxWorkTimeout,
}

/// A timer cancelled by a thread that does not own its wheel, queued for the owner
/// (`ErtsHLTCncldTmrQ` entry, erl_hl_timer.c queue_canceled_timer): the `ErtsTimer *` word,
/// carrying the canceller's reference to it.
pub(crate) struct CanceledTimer {
    pub(crate) timer: u64,
}

/// The `arg` of the service timer (`srv->service_timer`); every other `arg` is a timer.
const SERVICE_TIMER_ARG: *mut () = std::ptr::null_mut();

/// Timer service state that callbacks access while the wheel walks a slot.
pub(crate) struct WheelData<M: crate::SignalMessage> {
    /// `srv->service_timer`: set at the earliest time-tree timeout.
    service_timer: Pin<Box<TWheelTimer>>,
    /// `srv->time_tree`: timers too far ahead for the wheel.
    high_level: TimerTree,
    /// `srv->btm_tree`: the BIF timers started with a reference, by `refn`.
    btm_tree: BtmTree<M>,
    /// BIF timers started without an Erlang reference, by id.
    id_index: TimerTree,
    entry_count: usize,
    /// Frees a timer after thread progress (`erts_schedule_thr_prgr_later_cleanup_op`).
    schedule_cleanup: ScheduleLaterCleanup,
    /// The timers this service owns are `ErtsTimer<M>` allocations reached by address.
    _timers: std::marker::PhantomData<TimerPtr<M>>,
    /// The time of the latest bump; timeouts are measured from it to pick wheel or tree.
    now: u64,
    /// The scheduler that owns this service; it is the value of the receivers' tree entries.
    worker: usize,
}

struct StartedTimeout<M: crate::SignalMessage> {
    id: u64,
    index: TimerPtr<M>,
    /// `None` when a canceller won the `btm.state` CAS: the message is its own.
    payload: Option<TimerPayload<M>>,
    port_receiver: Option<PortTimerReceiver>,
}

pub(crate) struct TimerEvent<M> {
    /// The timer that fired, as the `ErtsTimer *` word its handle holds (`tmr` of
    /// `tw_proc_timeout`).
    pub(crate) timer: u64,
    pub(crate) payload: TimerPayload<M>,
    pub(crate) port_receiver: Option<PortTimerReceiver>,
}

impl<M: crate::SignalMessage> WheelData<M> {
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer), OTP-29.1.1.
    pub(crate) fn insert_on(
        &mut self,
        tw: &mut TimerWheel,
        id: u64,
        deadline: u64,
        payload: TimerPayload<M>,
    ) {
        self.insert_with_port_receiver(tw, id, deadline, payload, None);
    }

    /// A port timer (`create_tw_timer` / `create_hl_timer` with `ERTS_TMR_PORT`): the returned
    /// `ErtsTimer *` word goes into `prt->common.timer`, which holds the second reference.
    pub(crate) fn insert_port_on(
        &mut self,
        tw: &mut TimerWheel,
        deadline: u64,
        receiver: PortTimerReceiver,
    ) -> u64 {
        self.insert_with_port_receiver(tw, 0, deadline, TimerPayload::Port, Some(receiver))
            .to_word()
    }

    /// A receive timer (`create_tw_timer` / `create_hl_timer` with `ERTS_TMR_PROC`): the
    /// returned `ErtsTimer *` word goes into `c_p->common.timer`, which holds the second of
    /// the timer's two references.
    pub(crate) fn insert_proc_on(&mut self, tw: &mut TimerWheel, deadline: u64, pid: Pid) -> u64 {
        self.insert_with_port_receiver(tw, 0, deadline, TimerPayload::Wake(pid), None)
            .to_word()
    }

    fn insert_with_port_receiver(
        &mut self,
        tw: &mut TimerWheel,
        id: u64,
        deadline: u64,
        payload: TimerPayload<M>,
        port_receiver: Option<PortTimerReceiver>,
    ) -> TimerPtr<M> {
        let hlt = deadline.saturating_sub(self.now) >= TIMER_WHEEL_MSEC as u64;
        let index = TimerPtr::create(id, deadline, hlt, self.worker + 1, payload, port_receiver);
        // Receive and port timers are reached through `common.timer`; callback timers are
        // never reached after their creation.
        if !index.get().is_bif_timer() {
        } else if is_bif_timer_id(id) {
            // init_btm_specifics: `btm_rbt_insert(&esdp->timer_service->btm_tree, tmr)`.
            debug_assert!(
                self.btm_tree.lookup_timer(id).is_none(),
                "duplicate timer ref"
            );
            self.btm_tree.insert_timer(index);
        } else {
            let id_node = self.id_index.insert_node(id);
            assert!(
                self.id_index.node(id_node).head.is_null(),
                "duplicate timer id"
            );
            self.id_index.node_mut(id_node).head = index.as_arg();
            self.id_index.node_mut(id_node).tail = index.as_arg();
        }
        self.entry_count += 1;
        if hlt {
            self.insert_hl_timer(tw, index);
        } else {
            let pos = deadline.min(i64::MAX as u64) as i64;
            tw.set_timer(index.get().tw(), timer_timeout, index.as_arg(), pos);
        }
        index
    }

    fn insert_hl_timer(&mut self, tw: &mut TimerWheel, index: TimerPtr<M>) {
        let deadline = index.get().deadline();
        let node = self.high_level.insert_node(deadline);
        let tail = tree_timer::<M>(self.high_level.node(node).tail);
        {
            let entry = index.get();
            entry.set_tree_node(node);
            entry.set_tree_prev(tail);
            entry.set_tree_next(None);
        }
        match tail {
            None => self.high_level.node_mut(node).head = index.as_arg(),
            Some(tail) => tail.get().set_tree_next(Some(index)),
        }
        self.high_level.node_mut(node).tail = index.as_arg();
        self.set_service_timer(tw);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (set_service_timer), OTP-29.1.1.
    fn set_service_timer(&mut self, tw: &mut TimerWheel) {
        let first = self
            .high_level
            .first_at_or_before(u64::MAX)
            .map(|node| self.high_level.node(node).key);
        let current = self
            .service_timer
            .is_active()
            .then(|| self.service_timer.read_timeout());
        let wanted = first.map(|key| key.min(i64::MAX as u64) as i64);
        if current == wanted {
            return;
        }
        tw.cancel_timer(self.service_timer.as_ref());
        if let Some(pos) = wanted {
            tw.set_timer(
                self.service_timer.as_ref(),
                timer_timeout,
                SERVICE_TIMER_ARG,
                pos,
            );
        }
    }

    fn unlink_bif_target(&mut self, index: TimerPtr<M>) {
        let owner = index.get().bif_node_ref().owner();
        let Some(owner) = owner else {
            return;
        };
        if owner.is_exiting() {
            return;
        }
        let mut entry = index.get_mut();
        let mut node = entry.as_mut().bif_node();
        let removed = owner.with_btm(|btm| {
            if owner.is_exiting() || !node.as_ref().get_ref().in_process_tree() {
                false
            } else {
                btm.tree.remove(node.as_mut());
                node.as_mut().mark_not_in_process_tree();
                true
            }
        });
        if removed {
            node.as_ref().get_ref().release_timer_btm_reference();
        }
    }

    fn remove_hl_timer(&mut self, index: TimerPtr<M>) {
        let (node, prev, next) = {
            let entry = index.get();
            (entry.tree_node(), entry.tree_prev(), entry.tree_next())
        };
        match prev {
            None => self.high_level.node_mut(node).head = tree_link(next),
            Some(prev) => prev.get().set_tree_next(next),
        }
        match next {
            None => self.high_level.node_mut(node).tail = tree_link(prev),
            Some(next) => next.get().set_tree_prev(prev),
        }
        if self.high_level.node(node).head.is_null() {
            self.high_level.delete(node);
        }
        let entry = index.get();
        entry.set_tree_node(NIL);
        entry.set_tree_prev(None);
        entry.set_tree_next(None);
    }

    /// Frees the entry; the payload is `None` when the canceller that won the `btm.state` CAS
    /// took the message (cancel_bif_timer frees `tmr->btm.bp` on the canceller's thread).
    fn free(&mut self, index: TimerPtr<M>) -> (u64, u64, Option<TimerPayload<M>>) {
        // access_btm, cleanup_sched_local_canceled_timer: the owner takes a canceled timer
        // out of `btm_tree` before it leaves the wheel.
        self.btm_tree.delete_timer(index);
        let mut entry = index.get_mut();
        let payload = entry.as_mut().take_payload();
        let (id, deadline) = (entry.as_ref().id(), entry.as_ref().deadline());
        self.entry_count -= 1;
        self.release_entry(index);
        (id, deadline, payload)
    }

    fn release_entry(&mut self, index: TimerPtr<M>) {
        if index.get().release_wheel_reference() {
            self.retire(index);
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (tw_timer_dec_refc, hl_timer_dec_refc: the
    // last reference schedules the destroy later-op), OTP-29.1.1.
    fn retire(&mut self, index: TimerPtr<M>) {
        let mut entry = index.get_mut();
        let id = entry.as_ref().id();
        debug_assert!(!entry.as_ref().wheel_active());
        debug_assert_eq!(entry.as_ref().references(), 0);
        if entry.as_ref().is_bif_timer() && !is_bif_timer_id(id) {
            let tree = self.id_index.find(id).expect("timer id index");
            self.id_index.delete(tree);
        }
        // schedule_tw_timer_destroy: the receiver reference is dropped at once.
        entry.as_mut().clear_owner();
        entry.as_mut().clear_port_receiver();
        index.schedule_destroy(self.schedule_cleanup);
    }

    /// The receiver's timeout won its `common.timer` word (`proc_timeout_common` /
    /// `port_timeout_common` returned 1): the handle's reference goes. The wheel's reference is
    /// still held by the running timeout.
    // Port of erts/emulator/beam/erl_hl_timer.c (tw_proc_timeout, hlt_proc_timeout,
    // tw_port_timeout, hlt_port_timeout), OTP-29.1.1.
    pub(crate) fn release_ptimer_handle(&mut self, timer: u64) {
        let index = TimerPtr::<M>::from_word(timer);
        if index.get().release_handle_reference() {
            self.retire(index);
        }
    }

    fn timeout_start(&mut self, index: TimerPtr<M>) -> StartedTimeout<M> {
        let timed_out = index.get().bif_node_ref().time_out();
        let mut entry = index.get_mut();
        let id = entry.as_ref().id();
        // bif_timer_timeout: the message is read only after the timeout won the state CAS.
        let payload = timed_out.then(|| {
            entry
                .as_mut()
                .take_payload()
                .expect("live timer slab entry")
        });
        self.entry_count -= 1;
        StartedTimeout {
            id,
            index,
            payload,
            port_receiver: entry.as_mut().take_port_receiver(),
        }
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_timeout: the timer leaves
    // `btm_tree` whether or not its timeout won the state CAS), OTP-29.1.1.
    fn timeout_finish(&mut self, index: TimerPtr<M>) {
        self.unlink_bif_target(index);
        self.btm_tree.delete_timer(index);
        self.release_entry(index);
    }
}

struct ServiceTimeoutContext<'a, M: crate::SignalMessage, F> {
    data: &'a mut WheelData<M>,
    fire: &'a mut F,
}

impl<M, F> TimeoutContext for ServiceTimeoutContext<'_, M, F>
where
    M: crate::SignalMessage,
    F: FnMut(u64, TimerEvent<M>, &mut TimerWheel, &mut WheelData<M>),
{
    fn timeout(&mut self, _wheel: &mut TimerWheel, arg: *mut ()) {
        if arg == SERVICE_TIMER_ARG {
            while let Some(node) = self.data.high_level.first_at_or_before(self.data.now) {
                let index = TimerPtr::<M>::from_arg(self.data.high_level.node(node).head);
                self.data.remove_hl_timer(index);
                let timeout = self.data.timeout_start(index);
                let index = timeout.index;
                if let Some(payload) = timeout.payload {
                    (self.fire)(
                        timeout.id,
                        TimerEvent {
                            timer: index.to_word(),
                            payload,
                            port_receiver: timeout.port_receiver,
                        },
                        _wheel,
                        self.data,
                    );
                }
                self.data.timeout_finish(index);
            }
        } else {
            let index = TimerPtr::<M>::from_arg(arg);
            index.get().set_triggered(true);
            let timeout = self.data.timeout_start(index);
            let index = timeout.index;
            if let Some(payload) = timeout.payload {
                (self.fire)(
                    timeout.id,
                    TimerEvent {
                        timer: index.to_word(),
                        payload,
                        port_receiver: timeout.port_receiver,
                    },
                    _wheel,
                    self.data,
                );
            }
            self.data.timeout_finish(index);
        }
    }
}

// Port of erts/emulator/beam/erl_hl_timer.c (tw_proc_timeout, tw_bif_timer_timeout,
// tw_callback_timeout, hlt_service_timeout), OTP-29.1.1. These run inside time.c's wheel walk.
fn timer_timeout(wheel: &mut TimerWheel, esdp: &mut dyn TimeoutContext, arg: *mut ()) {
    esdp.timeout(wheel, arg);
}

/// The timer service of one scheduler (`ErtsHLTimerService`) with its timer wheel
/// (`esdp->timer_wheel`). The scheduler serializes requests from other threads into it.
pub(crate) struct Wheel<M: crate::SignalMessage> {
    /// Declared first: dropping the wheel unlinks the timers before the entries go.
    tw: TimerWheel,
    data: WheelData<M>,
}

impl<M: crate::SignalMessage> Deref for Wheel<M> {
    type Target = WheelData<M>;

    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl<M: crate::SignalMessage> DerefMut for Wheel<M> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.data
    }
}

impl<M: crate::SignalMessage> Wheel<M> {
    // Port of erts/emulator/beam/erl_hl_timer.c (erts_create_timer_service) and time.c
    // (erts_create_timer_wheel), OTP-29.1.1. Created on the scheduler's own thread, as
    // erts_sched_init_time_sup does.
    pub(crate) fn new(now: u64, schedule_cleanup: ScheduleLaterCleanup) -> Self {
        Self {
            tw: TimerWheel::new(now as i64),
            data: WheelData {
                service_timer: Box::pin(TWheelTimer::new()),
                high_level: TimerTree::new(),
                btm_tree: BtmTree::default(),
                id_index: TimerTree::new(),
                entry_count: 0,
                schedule_cleanup,
                _timers: std::marker::PhantomData,
                now,
                worker: 0,
            },
        }
    }

    pub(crate) fn for_worker(mut self, worker: usize) -> Self {
        self.worker = worker;
        self
    }

    /// The timer of `id` while still set: a BIF timer is in `btm_tree` (`btm_rbt_lookup`)
    /// until it times out or its cancel is cleaned up; a triggered timer of another kind is
    /// already timing out.
    fn index_for_id(&self, id: u64) -> Option<TimerPtr<M>> {
        if is_bif_timer_id(id) {
            return self.btm_tree.lookup_timer(id);
        }
        let node = self.id_index.find(id)?;
        let index = TimerPtr::from_arg(self.id_index.node(node).head);
        (!index.get().triggered()).then_some(index)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer), OTP-29.1.1:
    // a timeout below ERTS_TIMER_WHEEL_MSEC goes into the wheel, a later one into the time tree.
    pub(crate) fn insert(&mut self, id: u64, deadline: u64, payload: TimerPayload<M>) {
        self.data.insert_on(&mut self.tw, id, deadline, payload);
    }

    /// A receive timer; returns the `ErtsTimer *` word for `c_p->common.timer`.
    // Port of erts/emulator/beam/erl_hl_timer.c (set_proc_timer_common -> create_tw_timer /
    // create_hl_timer), OTP-29.1.1.
    pub(crate) fn insert_proc(&mut self, deadline: u64, pid: Pid) -> u64 {
        self.data.insert_proc_on(&mut self.tw, deadline, pid)
    }

    /// Insert a port timer whose `Port *` receiver is stored in `ErtsTmrHead`.
    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer, create_hl_timer), OTP-29.1.1.
    pub(crate) fn insert_port(&mut self, deadline: u64, receiver: PortTimerReceiver) -> u64 {
        self.data.insert_port_on(&mut self.tw, deadline, receiver)
    }

    /// Inserts the timer's process-tree node under the receiver's BTM lock.
    // Port of erts/emulator/beam/erl_hl_timer.c:1804-1841 (`setup_bif_timer`), OTP-29.1.1.
    pub(crate) fn link_bif_target(&mut self, id: u64, owner: BifTimerOwner<M>) -> bool {
        let Some(index) = self.index_for_id(id) else {
            return false;
        };
        let worker = self.data.worker;
        let mut entry = index.get_mut();
        entry.as_mut().reset_bif_node(worker);
        let mut node = entry.as_mut().bif_node();
        node.as_mut().set_owner(owner.clone());
        let paused = owner.with_btm(|btm| {
            if btm.paused.is_some() {
                true
            } else {
                node.as_ref().get_ref().retain_timer_btm_reference();
                btm.tree.insert(node.as_mut());
                false
            }
        });
        if paused {
            node.as_mut().clear_owner();
            return true;
        }
        false
    }

    /// Unlinks the timer of `index` from the wheel or the time tree and frees its entry.
    fn take(&mut self, index: TimerPtr<M>) -> (u64, u64, Option<TimerPayload<M>>) {
        self.unlink_bif_target(index);
        self.take_wheel(index)
    }

    fn take_wheel(&mut self, index: TimerPtr<M>) -> (u64, u64, Option<TimerPayload<M>>) {
        let Wheel { tw, data } = self;
        if index.get().hlt() {
            data.remove_hl_timer(index);
            data.set_service_timer(tw);
        } else {
            tw.cancel_timer(index.get().tw());
        }
        data.free(index)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:2210-2248, OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn cancel(&mut self, id: u64) -> Option<(u64, TimerPayload<M>)> {
        self.cancel_at(id, self.now)
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (cancel_bif_timer, cancel_proc_timer),
    // OTP-29.1.1: a timer still set is removed and its time left returned.
    pub(crate) fn cancel_at(&mut self, id: u64, now: u64) -> Option<(u64, TimerPayload<M>)> {
        let index = self.index_for_id(id)?;
        if !index.get().bif_node_ref().cancel() {
            return None;
        }
        let (_, deadline, payload) = self.take(index);
        let payload = payload.expect("the canceller that won the state CAS owns the message");
        Some((deadline.saturating_sub(now), payload))
    }

    /// Clean up a timer canceled on its owner's behalf (the receiver's cancel of its receive
    /// timer, a won BIF-timer cancel), queued or local: out of `btm_tree`, off the wheel or
    /// the time tree with the wheel's reference, then the canceller's reference dropped. A
    /// timer whose timeout ran meanwhile has already left the wheel and dropped that one.
    // Port of erts/emulator/beam/erl_hl_timer.c (cleanup_sched_local_canceled_timer, called by
    // continue_cancel_ptimer, exit_cancel_bif_timer, access_btm and handle_canceled_queue),
    // OTP-29.1.1.
    pub(crate) fn cleanup_canceled(&mut self, timer: u64) {
        let index = TimerPtr::<M>::from_word(timer);
        debug_assert_eq!(index.sid(), self.worker + 1);
        self.btm_tree.delete_timer(index);
        if index.get().wheel_active() {
            self.take_wheel(index);
        }
        if index.get().release_handle_reference() {
            self.retire(index);
        }
    }

    /// Messages of the active BIF timers (`send_after`, `start_timer`) of this service, for the
    /// debug node-reference accounting.
    // Port of erts/emulator/beam/erl_hl_timer.c (debug_btm_foreach: only an active timer's
    // message is reported), OTP-29.1.1.
    pub(crate) fn bif_timer_messages(&self) -> Vec<&M> {
        let mut messages = Vec::new();
        self.btm_tree.for_each_timer(|index| {
            let entry = index.get();
            if entry.bif_node_ref().is_active()
                && let Some(message) = entry.get_ref().payload().and_then(payload_message)
            {
                messages.push(message);
            }
        });
        messages
    }

    #[cfg(test)]
    pub(crate) fn remaining(&self, id: u64) -> Option<u64> {
        self.remaining_at(id, self.now)
    }

    pub(crate) fn remaining_at(&self, id: u64, now: u64) -> Option<u64> {
        // Port of erts/emulator/beam/erl_hl_timer.c:2013-2042, OTP-29.1.1.
        self.index_for_id(id).and_then(|index| {
            let entry = index.get();
            entry
                .bif_node_ref()
                .is_active()
                .then(|| entry.get_ref().deadline().saturating_sub(now))
        })
    }

    pub(crate) fn has_timers(&self) -> bool {
        self.entry_count != 0
    }

    /// The cached next timeout time (`erts_next_timeout_time(esdp->next_tmo_ref)`): the
    /// scheduler bumps the timers once its time reaches it.
    #[inline]
    pub(crate) fn next_timeout_time(&self) -> u64 {
        self.tw.next_timeout_time().max(0) as u64
    }

    /// Port of erts/emulator/beam/time.c (erts_check_next_timeout_time), OTP-29.1.1.
    pub(crate) fn check_next_timeout_time(&mut self, now: impl FnOnce() -> u64) -> u64 {
        self.tw
            .check_next_timeout_time(|| now().min(i64::MAX as u64) as i64)
            .max(0) as u64
    }

    /// Port of erts/emulator/beam/time.c:784 (erts_bump_timers), OTP-29.1.1: every service
    /// timeout runs from `timeout_timer` during the at-once, soon-wheel, or later-wheel walk.
    /// The callback order and yield points are therefore the wheel's own order and boundaries.
    pub(crate) fn bump_timers<F>(&mut self, now: u64, fire: &mut F)
    where
        F: FnMut(u64, TimerEvent<M>, &mut TimerWheel, &mut WheelData<M>),
    {
        let Self { tw, data } = self;
        data.now = data.now.max(now);
        let mut context = ServiceTimeoutContext { data, fire };
        tw.bump_timers(now.min(i64::MAX as u64) as i64, &mut context);
        data.set_service_timer(tw);
    }
}

/// Runtime teardown: the timers still in the service are unlinked and freed. erts never tears a
/// timer service down; with the scheduler gone no thread can reach them.
impl<M: crate::SignalMessage> Drop for Wheel<M> {
    fn drop(&mut self) {
        // The timers the service still holds are the ones in the wheel and in the time tree.
        let mut timers = Vec::new();
        self.tw.debug_foreach(timer_timeout, |_, arg| {
            if arg != SERVICE_TIMER_ARG {
                timers.push(TimerPtr::<M>::from_arg(arg));
            }
        });
        self.high_level.for_each(|node| {
            let mut timer = tree_timer::<M>(node.head);
            while let Some(index) = timer {
                timers.push(index);
                timer = index.get().tree_next();
            }
        });
        for index in timers {
            self.unlink_bif_target(index);
            if !index.get().hlt() && index.get().tw().is_active() {
                self.tw.cancel_timer(index.get().tw());
            }
            index.destroy_at_teardown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn validate_tree(tree: &TimerTree) {
        fn walk(tree: &TimerTree, node: u32, low: Option<u64>, high: Option<u64>) -> usize {
            if node == NIL {
                return 1;
            }
            let current = tree.node(node);
            assert!(low.is_none_or(|value| value < current.key));
            assert!(high.is_none_or(|value| current.key < value));
            if current.left != NIL {
                similar_asserts::assert_eq!(tree.node(current.left).parent, node);
            }
            if current.right != NIL {
                similar_asserts::assert_eq!(tree.node(current.right).parent, node);
            }
            if current.red {
                assert!(!tree.red(current.left) && !tree.red(current.right));
            }
            let left = walk(tree, current.left, low, Some(current.key));
            let right = walk(tree, current.right, Some(current.key), high);
            similar_asserts::assert_eq!(left, right, "black height differs at key {}", current.key);
            left + usize::from(!current.red)
        }
        if tree.root != NIL {
            assert!(!tree.node(tree.root).red);
            similar_asserts::assert_eq!(tree.node(tree.root).parent, NIL);
        }
        walk(tree, tree.root, None, None);
    }

    #[test]
    fn rb_tree_insert_delete_fixups_preserve_invariants() {
        let mut tree = TimerTree::new();
        let mut keys: Vec<u64> = (1..=2_000).collect();
        let mut seed = 0x1234_5678_u64;
        for i in (1..keys.len()).rev() {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            keys.swap(i, seed as usize % (i + 1));
        }
        for key in &keys {
            tree.insert_node(*key);
            validate_tree(&tree);
        }
        for key in keys {
            let node = tree.first_at_or_before(key).unwrap();
            let found = if tree.node(node).key == key {
                node
            } else {
                let mut cursor = tree.root;
                while cursor != NIL && tree.node(cursor).key != key {
                    cursor = if key < tree.node(cursor).key {
                        tree.left(cursor)
                    } else {
                        tree.right(cursor)
                    };
                }
                cursor
            };
            assert_ne!(found, NIL);
            tree.delete(found);
            validate_tree(&tree);
        }
        similar_asserts::assert_eq!(tree.root, NIL);
    }

    /// A scheduled later-op: `lop->func` and `lop->data`.
    type LaterOp = (fn(*mut ()), *mut ());

    thread_local! {
        /// The later-ops this test thread scheduled, waiting for "thread progress".
        static LATER_OPS: std::cell::RefCell<Vec<LaterOp>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn test_schedule_cleanup(
        func: fn(*mut ()),
        data: *mut (),
        _lop: *mut crate::thr_progress::ErtsThrPrgrLaterOp,
        _size: usize,
    ) -> bool {
        LATER_OPS.with_borrow_mut(|ops| ops.push((func, data)));
        true
    }

    /// Thread progress reached: run the scheduled later-ops.
    fn thread_progress() -> usize {
        let ops = LATER_OPS.take();
        let count = ops.len();
        for (func, data) in ops {
            func(data);
        }
        count
    }

    fn test_wheel(now: u64) -> Wheel<u32> {
        Wheel::new(now, test_schedule_cleanup)
    }

    fn drain(wheel: &mut Wheel<u32>, now: u64) -> Vec<u64> {
        let mut ids = Vec::new();
        wheel.bump_timers(now, &mut |id, _, _, _| ids.push(id));
        ids
    }

    fn bump(wheel: &mut Wheel<u32>, now: u64) -> Vec<u64> {
        let mut ids = Vec::new();
        loop {
            ids.extend(drain(wheel, now));
            if wheel.next_timeout_time() > now || !wheel.has_timers() {
                return ids;
            }
        }
    }

    #[test]
    fn deadlines_and_cancel() {
        let pid = Pid::new(0, 0);
        let mut wheel = test_wheel(0);
        wheel.insert(1, 1, TimerPayload::Message(pid, 1, true));
        wheel.insert(2, 257, TimerPayload::Message(pid, 2, true));
        wheel.insert(3, 65_537, TimerPayload::Message(pid, 3, true));
        similar_asserts::assert_eq!(wheel.cancel(3).map(|x| x.0), Some(65_537));
        similar_asserts::assert_eq!(bump(&mut wheel, 1), [1]);
        similar_asserts::assert_eq!(wheel.remaining(2), Some(256));
        similar_asserts::assert_eq!(bump(&mut wheel, 256), Vec::<u64>::new());
        similar_asserts::assert_eq!(bump(&mut wheel, 257), [2]);
    }

    #[test]
    fn process_exit_retires_each_timer_targeting_that_process() {
        let target = Pid::new(3, 1);
        let other = Pid::new(4, 1);
        let mut wheel = test_wheel(0);
        wheel.insert(1, 10, TimerPayload::Message(target, 1, false));
        wheel.insert(2, 20, TimerPayload::Message(target, 2, true));
        wheel.insert(3, 30, TimerPayload::Message(other, 3, false));

        // exit_cancel_bif_timer: the won cancel passes the process tree's reference to the
        // owner's cleanup.
        for id in [1, 2] {
            let index = wheel.index_for_id(id).unwrap();
            index.get().bif_node_ref().retain_timer_btm_reference();
            assert!(index.get().bif_node_ref().cancel());
            wheel.cleanup_canceled(index.to_word());
        }
        similar_asserts::assert_eq!(thread_progress(), 2);
        similar_asserts::assert_eq!(wheel.remaining(1), None);
        similar_asserts::assert_eq!(wheel.remaining(2), None);
        similar_asserts::assert_eq!(wheel.remaining(3), Some(30));
    }

    #[test]
    fn read_timer_ignores_a_canceled_timer_awaiting_owner_cleanup() {
        let target = Pid::new(3, 1);
        let mut wheel = test_wheel(0);
        wheel.insert(1, 10, TimerPayload::Message(target, 1, false));
        let index = wheel.index_for_id(1).unwrap();
        index.get().bif_node_ref().retain_timer_btm_reference();
        assert!(index.get().bif_node_ref().cancel());

        similar_asserts::assert_eq!(wheel.remaining_at(1, 0), None);
        wheel.cleanup_canceled(index.to_word());
        similar_asserts::assert_eq!(thread_progress(), 1);
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (set_proc_timer_common, tw_proc_timeout,
    // continue_cancel_ptimer -> cleanup_sched_local_canceled_timer), OTP-29.1.1: a receive
    // timer holds one reference for the wheel and one for `c_p->common.timer`; the timeout that
    // wins the word drops both, a cancel drops both through the owner's cleanup.
    #[test]
    fn receive_timer_handle_holds_a_reference_until_timeout_or_cancel() {
        let pid = Pid::new(3, 1);
        let mut wheel = test_wheel(0).for_worker(4);

        let timed_out = wheel.insert_proc(10, pid);
        let canceled = wheel.insert_proc(20, pid);
        let lost = wheel.insert_proc(30, pid);
        for tmr in [timed_out, canceled, lost] {
            similar_asserts::assert_eq!(timer_sid::<u32>(tmr), 5);
            similar_asserts::assert_eq!(TimerPtr::<u32>::from_word(tmr).get().references(), 2);
        }

        // The timeout wins the word: the handle's reference goes with the wheel's.
        let mut fired = Vec::new();
        wheel.bump_timers(10, &mut |_, event, _, data| {
            fired.push(event.timer);
            data.release_ptimer_handle(event.timer);
        });
        similar_asserts::assert_eq!(fired, [timed_out]);
        similar_asserts::assert_eq!(thread_progress(), 1);

        // The receiver cancels first: the owner's cleanup unlinks it and drops both.
        wheel.cleanup_canceled(canceled);
        similar_asserts::assert_eq!(thread_progress(), 1);
        similar_asserts::assert_eq!(drain(&mut wheel, 25), Vec::<u64>::new());

        // The receiver's cancel is queued while the timeout runs and loses the word: the
        // timeout drops only the wheel's reference, the queued cleanup the handle's.
        let mut fired = Vec::new();
        wheel.bump_timers(30, &mut |_, event, _, _| fired.push(event.timer));
        similar_asserts::assert_eq!(fired, [lost]);
        similar_asserts::assert_eq!(thread_progress(), 0);
        wheel.cleanup_canceled(lost);
        similar_asserts::assert_eq!(thread_progress(), 1);
        assert!(!wheel.has_timers());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (create_tw_timer with ERTS_TMR_PORT, refc 2;
    // tw_port_timeout; erts_cancel_port_timer -> continue_cancel_ptimer), OTP-29.1.1: a port
    // timer is reached through `prt->common.timer`, whose word holds the second reference.
    #[test]
    fn port_timer_handle_holds_a_reference_until_timeout_or_cancel() {
        struct TestPort(crate::PortRunQueue);
        impl crate::RunPort for TestPort {
            fn run_queue(&self) -> &crate::PortRunQueue {
                &self.0
            }
            fn execute(&self, _scheduler_id: usize) -> crate::PortExecution {
                unreachable!()
            }
        }
        fn receiver() -> PortTimerReceiver {
            let port = std::sync::Arc::new(TestPort(crate::PortRunQueue::new(0)));
            let pointer = std::sync::Arc::as_ptr(&port).cast_mut().cast::<()>();
            // SAFETY: the test port symbol only records the pointer; `port` owns it.
            unsafe { PortTimerReceiver::new(pointer, 1, port) }
        }
        let mut wheel = test_wheel(0).for_worker(1);
        let timed_out = wheel.insert_port(10, receiver());
        let canceled = wheel.insert_port(20, receiver());
        for tmr in [timed_out, canceled] {
            similar_asserts::assert_eq!(timer_sid::<u32>(tmr), 2);
            similar_asserts::assert_eq!(TimerPtr::<u32>::from_word(tmr).get().references(), 2);
        }

        // port_timeout_common wins the word: the handle's reference goes with the wheel's.
        let mut fired = Vec::new();
        wheel.bump_timers(10, &mut |_, event, _, data| {
            fired.push(event.timer);
            let receiver = event.port_receiver.expect("a port timer has its receiver");
            if receiver.timeout(event.timer) {
                data.release_ptimer_handle(event.timer);
            }
        });
        similar_asserts::assert_eq!(fired, [timed_out]);
        similar_asserts::assert_eq!(thread_progress(), 1);

        // The port cancels first: the owner's cleanup unlinks it and drops both.
        wheel.cleanup_canceled(canceled);
        similar_asserts::assert_eq!(thread_progress(), 1);
        assert!(!wheel.has_timers());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (timer_pre_dec_refc, hl_timer_dec_refc), OTP-29.1.1:
    // the process-tree reference keeps a timer the wheel no longer holds.
    #[test]
    fn process_tree_reference_keeps_the_timer_after_wheel_removal() {
        // A BIF timer: in `btm_tree` by its reference until the cancel takes it out.
        let id = 1 | REF_KEY_TIMER_BIT;
        let target = Pid::new(3, 1);
        let mut wheel = test_wheel(0);
        wheel.insert(id, 10, TimerPayload::Message(target, 1, false));
        let index = wheel.index_for_id(id).unwrap();
        index.get().bif_node_ref().retain_timer_btm_reference();

        similar_asserts::assert_eq!(wheel.cancel(id).map(|timer| timer.0), Some(10));
        similar_asserts::assert_eq!(wheel.index_for_id(id), None);
        similar_asserts::assert_eq!(thread_progress(), 0);
        // exit_cancel_bif_timer: the process tree drops the last reference and schedules the
        // destroy itself.
        assert!(index.get().bif_node_ref().release_timer_btm_reference());
        index
            .get_mut()
            .bif_node()
            .destroy_released_timer(test_schedule_cleanup);
        similar_asserts::assert_eq!(thread_progress(), 1);
    }

    #[test]
    fn bif_timers_are_found_by_reference_until_they_time_out() {
        let target = Pid::new(3, 1);
        let mut wheel = test_wheel(0);
        let ids = [5u64, 1, 9, 3, 7].map(|key| key | REF_KEY_TIMER_BIT);
        for (n, id) in ids.iter().enumerate() {
            wheel.insert(
                *id,
                10 + n as u64,
                TimerPayload::Message(target, n as u32, false),
            );
        }
        for id in ids {
            similar_asserts::assert_eq!(wheel.index_for_id(id).map(|t| t.get().id()), Some(id));
        }
        similar_asserts::assert_eq!(wheel.bif_timer_messages().len(), 5);
        // Ids without the reference mark are process/port timers, not in `btm_tree`.
        similar_asserts::assert_eq!(wheel.index_for_id(5), None);
        similar_asserts::assert_eq!(drain(&mut wheel, 11), [ids[0], ids[1]]);
        similar_asserts::assert_eq!(wheel.index_for_id(ids[0]), None);
        similar_asserts::assert_eq!(wheel.remaining(ids[2]), Some(1));
        similar_asserts::assert_eq!(wheel.bif_timer_messages().len(), 3);
        similar_asserts::assert_eq!(thread_progress(), 2);
    }

    #[test]
    fn timeout_callback_retires_the_bif_timer_before_cancel() {
        let target = Pid::new(3, 1);
        let mut wheel = test_wheel(0);
        wheel.insert(1, 1, TimerPayload::Message(target, 1, false));
        let mut fired = Vec::new();
        wheel.bump_timers(1, &mut |id, _, _, _| fired.push(id));
        similar_asserts::assert_eq!(fired, [1]);
        assert!(wheel.cancel(1).is_none());
        assert!(!wheel.has_timers());
    }

    #[test]
    fn time_tree_timers_fire_through_the_service_timer_in_order() {
        let pid = Pid::new(0, 0);
        let mut wheel = test_wheel(0);
        let deadline = TIMER_WHEEL_MSEC as u64 + 100;
        for id in 1..=3 {
            wheel.insert(id, deadline, TimerPayload::Message(pid, id as u32, true));
        }
        wheel.insert(4, deadline + 5, TimerPayload::Message(pid, 4, true));
        wheel.insert(5, 50, TimerPayload::Message(pid, 5, true));
        similar_asserts::assert_eq!(
            (1..=5)
                .filter(|&id| wheel.index_for_id(id).unwrap().get().hlt())
                .count(),
            4
        );
        similar_asserts::assert_eq!(wheel.cancel(2).map(|timer| timer.0), Some(deadline));
        similar_asserts::assert_eq!(bump(&mut wheel, 50), [5]);
        assert!(wheel.check_next_timeout_time(|| 50) <= deadline);
        similar_asserts::assert_eq!(bump(&mut wheel, deadline - 1), Vec::<u64>::new());
        similar_asserts::assert_eq!(bump(&mut wheel, deadline), [1, 3]);
        similar_asserts::assert_eq!(wheel.remaining(4), Some(5));
        similar_asserts::assert_eq!(bump(&mut wheel, deadline + 5), [4]);
        assert!(!wheel.has_timers());
        assert!(!wheel.service_timer.is_active());
    }

    #[test]
    fn a_large_bump_yields_and_continues_in_order() {
        let pid = Pid::new(0, 0);
        let mut wheel = test_wheel(0);
        let deadline = 16_384 + 123;
        for id in 1..=20_050 {
            wheel.insert(id, deadline, TimerPayload::Message(pid, 1, true));
        }
        let mut ids = drain(&mut wheel, deadline);
        assert!(ids.len() < 20_050);
        assert!(wheel.next_timeout_time() <= deadline);
        ids.extend(bump(&mut wheel, deadline));
        similar_asserts::assert_eq!(ids, (1..=20_050).collect::<Vec<_>>());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (access_btm), OTP-29.1.1: a timer whose
    // timeout started cannot be canceled or read, even before its timeout has run.
    #[test]
    fn a_triggered_timer_is_no_longer_cancelable() {
        let pid = Pid::new(0, 0);
        let mut wheel = test_wheel(0);
        wheel.insert(1, 5, TimerPayload::Message(pid, 1, true));
        wheel.insert(2, 5, TimerPayload::Message(pid, 2, true));
        let mut fired = Vec::new();
        wheel.bump_timers(5, &mut |id, _, _, _| fired.push(id));
        similar_asserts::assert_eq!(fired, [1, 2]);
        assert!(wheel.cancel(2).is_none());
        similar_asserts::assert_eq!(wheel.remaining(2), None);
        assert!(!wheel.has_timers());
    }

    // Port of erts/emulator/beam/erl_hl_timer.c (schedule_tw_timer_destroy,
    // scheduled_tw_timer_destroy), OTP-29.1.1: each timer is its own allocation, freed by a
    // later-op only after thread progress, never reused while a reader may still hold it.
    #[test]
    fn timers_are_freed_by_a_later_op_after_timeout_and_cancel() {
        let pid = Pid::new(0, 0);
        let mut wheel = test_wheel(0);
        for round in 0..10u64 {
            for id in 0..100 {
                let id = round * 1000 + id;
                wheel.insert(id, round * 10 + 5, TimerPayload::Message(pid, 0, true));
            }
            for id in 0..50 {
                wheel.cancel(round * 1000 + id);
            }
            similar_asserts::assert_eq!(bump(&mut wheel, round * 10 + 5).len(), 50);
            similar_asserts::assert_eq!(thread_progress(), 100);
        }
        assert!(!wheel.has_timers());
    }
}
