//! Raw access to intrusive monitor and link nodes and their shared allocations.
//!
//! Port of erts/emulator/beam/erl_monitor_link.c, erl_monitor_link.h and
//! erl_proc_sig_queue.c, OTP-29.1.1.

use super::{
    ContainedNode, ELink, HalfSignal, ILink, InlineReference, Link, LinkMut, LinkRef, ListLinks,
    MonLnkTree, Monitor, MonitorData, MonitorDataExtended, MonitorDataHeap, MonitorDataPart,
    MonitorDataTagged, MonitorExtendedPointer, MonitorList, MonitorOther, MonitorSuspend,
    NodeHandle, NodePtr, RED, TreeLinks, UnlinkOp, elink_of, node_flag, node_type,
};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::Term;
use arinsal_term::message::{HeapFragmentTerm, InlineHeapAlloc, InlineHeapOwners, sigtag};
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use arinsal_thr_progress::ethread::{ErtsMtx, EthrMutexGuard};
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::pin::Pin;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicUsize, Ordering};

// SAFETY: the tree and list own the nodes of the handles transferred to them.
unsafe impl<H: NodeHandle + Send> Send for MonLnkTree<H> {}
// SAFETY: each list node carries the ownership of a Send monitor target half.
unsafe impl<I: MonitorDataPart + Send + Sync, O: MonitorDataPart + Send, S: Send> Send
    for MonitorList<I, O, S>
{
}

// SAFETY: each half and the origin state are accessed only by their owner. Shared fields are
// atomic or immutable, including the monitor info, which is Sync.
unsafe impl<I: MonitorDataPart + Send + Sync, O: MonitorDataPart + Send, S: Send> Sync
    for MonitorData<I, O, S>
{
}
// SAFETY: the info and origin state can both move with the allocation.
unsafe impl<I: MonitorDataPart + Send + Sync, O: MonitorDataPart + Send, S: Send> Send
    for MonitorData<I, O, S>
{
}
// SAFETY: ownership of a half transfers with its handle. The other half can access only its
// own fields and the shared fields of MonitorData.
unsafe impl<I: MonitorDataPart + Send + Sync, O: MonitorDataPart + Send, S: Send> Send
    for Monitor<I, O, S>
{
}
// SAFETY: each handle owns its node. The two halves of an external link share their atomic
// reference count and data initialized before publication.
unsafe impl Send for Link {}

/// Read a node's key through its key offset.
// Port of erts/emulator/beam/erl_monitor_link.c (ml_get_key), OTP-29.1.1.
#[inline]
pub(super) fn node_key<K: Copy>(node: NodePtr) -> K {
    // SAFETY: the live node carries the allocation's provenance and its offset identifies the
    // initialized key of the type selected by its tree, read-only after creation.
    unsafe {
        let key_offset = (*node.as_ptr()).key_offset as usize;
        node.as_ptr()
            .cast::<u8>()
            .add(key_offset)
            .cast::<K>()
            .read()
    }
}

#[inline]
pub(super) fn node_flags(node: NodePtr) -> u32 {
    // SAFETY: the caller holds this live half, its containing lock, or blocked thread progress.
    unsafe { (*node.as_ptr()).flags }
}

/// Preserve the full-width flags store used by erts. A narrower store stalls a subsequent
/// full-width load when insertion and demonitoring happen in the same signal batch.
// Port of erts/emulator/beam/erl_monitor_link.h (erts_ml_dl_list_insert__,
// erts_ml_dl_list_delete__), OTP-29.1.1.
#[inline]
pub(super) fn set_node_flags(node: NodePtr, flags: u32) {
    // SAFETY: the caller has exclusive access to this half's flags.
    unsafe { (&raw mut (*node.as_ptr()).flags).write_volatile(flags) }
}

/// Recover the start of the allocation containing the node.
// Port of erts/emulator/beam/erl_monitor_link.h (erts_ml_node_to_main_struct__), OTP-29.1.1.
#[inline]
pub(super) fn node_to_main(node: NodePtr) -> NonNull<u8> {
    // SAFETY: offset was initialized to the distance from the start of the allocation,
    // and the node retains the allocation's provenance.
    unsafe {
        let offset = (*node.as_ptr()).offset as usize;
        NonNull::new_unchecked(node.as_ptr().cast::<u8>().sub(offset))
    }
}

// Port of erts/emulator/beam/erl_monitor_link.c (ERTS_RBT_GET_* and ERTS_RBT_SET_*), OTP-29.1.1.
#[inline]
pub(super) fn tree_links(node: NodePtr) -> TreeLinks {
    // SAFETY: a tree traversal holds the tree links live and shared for reading.
    unsafe { (*node.as_ptr()).node.tree }
}

#[inline]
fn with_tree_links_mut(node: NodePtr, update: impl FnOnce(&mut TreeLinks)) {
    // SAFETY: the caller holds the tree exclusively and the node has initialized tree links.
    // The borrow ends before another node operation can access these links.
    update(unsafe { &mut (*node.as_ptr()).node.tree });
}

#[inline]
pub(super) fn set_parent(node: NodePtr, parent: Option<NodePtr>) {
    with_tree_links_mut(node, |links| {
        links.parent = (links.parent & RED) | parent.map_or(0, |parent| parent.as_ptr() as usize);
    });
}

#[inline]
pub(super) fn set_left(node: NodePtr, child: Option<NodePtr>) {
    with_tree_links_mut(node, |links| links.left = child);
}

#[inline]
pub(super) fn set_right(node: NodePtr, child: Option<NodePtr>) {
    with_tree_links_mut(node, |links| links.right = child);
}

#[inline]
pub(super) fn set_red(node: NodePtr) {
    with_tree_links_mut(node, |links| links.parent |= RED);
}

#[inline]
pub(super) fn set_black(node: NodePtr) {
    with_tree_links_mut(node, |links| links.parent &= !RED);
}

#[inline]
pub(super) fn set_color(node: NodePtr, color: usize) {
    with_tree_links_mut(node, |links| links.parent = (links.parent & !RED) | color);
}

// Port of erts/emulator/beam/erl_monitor_link.h (erts_ml_dl_list_insert__,
// erts_ml_dl_list_delete__), OTP-29.1.1.
#[inline]
pub(super) fn list_links(node: NodePtr) -> ListLinks {
    // SAFETY: the node is held in the caller's live list, so its links are the list links.
    unsafe { (*node.as_ptr()).node.list }
}

#[inline]
fn with_list_links_mut(node: NodePtr, update: impl FnOnce(&mut ListLinks)) {
    // SAFETY: the caller has exclusive access to the list links of the node for the update.
    update(unsafe { &mut (*node.as_ptr()).node.list });
}

#[inline]
pub(super) fn set_list_prev(node: NodePtr, prev: NodePtr) {
    with_list_links_mut(node, |links| links.prev = Some(prev));
}

#[inline]
pub(super) fn set_list_next(node: NodePtr, next: NodePtr) {
    with_list_links_mut(node, |links| links.next = Some(next));
}

impl UnlinkOp {
    /// Take a queued unlink operation's data and release the allocation.
    ///
    /// # Safety
    ///
    /// `header` is the live allocation passed to [`Self::into_signal`] for this tag, with
    /// ownership removed from the queue and transferred only once.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_destroy_unlink_op),
    // OTP-29.1.1.
    pub unsafe fn take_host<I: MonitorDataPart, O: MonitorDataPart, S>(
        tag: usize,
        header: NonNull<u8>,
    ) -> S
    where
        S: HalfSignal<I, O>,
    {
        let op = Self { op: header.cast() };
        let (from, id) = op.fields();
        drop(op);
        S::from_unlink_signal(from, id, sigtag::op(tag) == sigtag::OP_UNLINK_ACK)
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> MonitorData<I, O, S> {
    /// Take the monitor or link half out of its intrusive signal node.
    ///
    /// # Safety
    ///
    /// `header` is the node queued by [`Self::half_signal`] or [`Self::link_signal`] for this
    /// data type and tag, with ownership removed from the queue and transferred only once.
    // Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_incoming), OTP-29.1.1.
    pub unsafe fn take_host<H>(tag: usize, header: NonNull<u8>) -> H
    where
        H: HalfSignal<I, O, S>,
    {
        let op = sigtag::op(tag);
        if op == sigtag::OP_LINK {
            return H::from_link_signal(header);
        }
        H::from_half(
            Monitor::from_node(ContainedNode {
                node: header.cast(),
                _handle: PhantomData,
            }),
            op == sigtag::OP_MONITOR_DOWN,
        )
    }
}

/// Drop `count` owners of an external link, destroying it on the final release.
// Port of erts/emulator/beam/erl_monitor_link.h (erts_link_release, erts_link_release_both),
// OTP-29.1.1.
#[cold]
#[inline(never)]
pub(super) fn elink_release(node: NodePtr, count: u32) {
    let main = node_to_main(node).cast::<ELink>();
    // SAFETY: the caller owns count halves of this live ELink. Borrow only the atomic field,
    // since any other owner can concurrently update its half.
    let refc = unsafe { &(*main.as_ptr()).reference_count };
    let old = refc.fetch_sub(count, Ordering::AcqRel);
    debug_assert!(old >= count);
    if old == count {
        free_external_link(main);
    }
}

// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_size), OTP-29.1.1.
#[inline]
pub(super) fn elink_refc(elink: NonNull<ELink>) -> u32 {
    // SAFETY: the caller borrows a half of this live link. Only the atomic field is borrowed.
    unsafe { (*elink.as_ptr()).reference_count.load(Ordering::Relaxed) }
}

// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_external_create), OTP-29.1.1.
pub(super) fn elink_pid(elink: NonNull<ELink>) -> Term {
    // SAFETY: the caller borrows a half of this live link. The other item was fixed at creation.
    unsafe { (*elink.as_ptr()).proc_half.other.item }
}

// Port of erts/emulator/beam/erl_monitor_link.h (erts_link_dist_delete), OTP-29.1.1.
pub(super) fn elink_dist(elink: NonNull<ELink>) -> Option<MonLnkDistPtr> {
    // SAFETY: the caller borrows a half of this live link. The dist field is set before publication.
    unsafe { (*elink.as_ptr()).dist }
}

// Port of erts/emulator/beam/erl_monitor_link.h (erts_link_to_other), OTP-29.1.1.
pub(super) fn elink_dist_half(elink: NonNull<ELink>) -> NodePtr {
    // SAFETY: the caller borrows the live allocation. This forms a field pointer without
    // reading the other owner's node.
    unsafe { NonNull::new_unchecked(&raw mut (*elink.as_ptr()).dist_half) }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (ERTS_SIG_Q_OP_UNLINK_ACK), OTP-29.1.1.
#[inline(always)]
fn ilink_unlinking(node: NodePtr) -> *mut u64 {
    if node_flags(node) & node_flag::EXTENDED != 0 {
        return elink_unlinking(node);
    }
    let main = node_to_main(node).cast::<ILink>();
    // SAFETY: the unextended node is the first field of a live ILink.
    unsafe { &raw mut (*main.as_ptr()).unlinking }
}

#[cold]
#[inline(never)]
fn elink_unlinking(node: NodePtr) -> *mut u64 {
    let main = node_to_main(node).cast::<ELink>();
    // SAFETY: the extended node lives in an ELink. This only forms a field pointer.
    unsafe { &raw mut (*main.as_ptr()).unlinking }
}

impl<'a> LinkRef<'a> {
    /// The id of the unlink in progress, or zero.
    #[inline]
    pub fn unlinking(self) -> u64 {
        // SAFETY: the view borrows the link, so the unlinking field is live and not being written.
        unsafe { ilink_unlinking(self.node).read() }
    }

    /// `elnk->dist`: the connection or dead-dist record of an external link.
    pub fn external_dist(self) -> Option<&'a super::MonLnkDist> {
        let dist = elink_of(self.node).and_then(elink_dist)?;
        // SAFETY: the borrowed link holds a reference to this dist record for 'a.
        Some(unsafe { dist.0.as_ref() })
    }
}

impl LinkMut<'_> {
    /// Set the id of the unlink in progress.
    #[inline]
    pub fn set_unlinking(&mut self, unlinking: u64) {
        // SAFETY: the view exclusively borrows the link that owns the unlinking field.
        unsafe { ilink_unlinking(self.node).write(unlinking) }
    }
}

/// `ErtsMonLnkDist *`. Copying the pointer borrows the record. A dist entry, extended
/// monitor, extended link, or detached cleanup must hold it live, or the calling
/// scheduler must still be in the thread-progress interval in which it was read.
#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
pub struct MonLnkDistPtr(NonNull<super::MonLnkDist>);

// SAFETY: the owner transfers a counted ERTS reference or borrows under the distribution
// locks and thread progress. Shared live mutations take the pinned distribution mutex.
unsafe impl Send for MonLnkDistPtr {}
// SAFETY: as for Send. The allocation stays in place until the thread-progress callback.
unsafe impl Sync for MonLnkDistPtr {}

impl std::ops::Deref for MonLnkDistPtr {
    type Target = super::MonLnkDist;

    fn deref(&self) -> &Self::Target {
        // SAFETY: callers hold an owner or the thread-progress protection of the dist entry read.
        unsafe { self.0.as_ref() }
    }
}

impl MonLnkDistPtr {
    /// Allocate a live distribution record with its initial reference.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_mon_link_dist_create), OTP-29.1.1.
    pub fn new(nodename: u32) -> Self {
        let size = std::mem::size_of::<super::MonLnkDist>();
        let mld = arinsal_alloc::typed::erts_alloc_fnf(ErtsAlcType::ML_DIST, size)
            .unwrap_or_else(|_| arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::ML_DIST, size))
            .cast::<super::MonLnkDist>();
        // SAFETY: ML_DIST supplies word-aligned, exclusively owned storage for the record.
        unsafe {
            mld.write(super::MonLnkDist {
                nodename: Term::atom(arinsal_term::Atom(nodename)),
                connection_id: !0,
                refc: AtomicIsize::new(1),
                mtx: ErtsMtx::new(),
                alive: UnsafeCell::new(1),
                roots: MonLnkDistRoots::default(),
                cleanup_lop: UnsafeCell::new(ErtsThrPrgrLaterOp::new()),
            });
        }
        Self(mld)
    }

    /// Initialize the connection id before publishing `dep->mld`.
    // Port of erts/emulator/beam/erl_node_tables.c (erts_set_dist_entry_pending), OTP-29.1.1.
    pub fn set_connection_id(self, connection_id: u32) {
        // SAFETY: the dist entry holds its write lock and has yet to publish the record.
        unsafe { std::ptr::addr_of_mut!((*self.0.as_ptr()).connection_id).write(connection_id) };
    }

    /// Allocate a dead record whose first reference goes to the extended monitor or link.
    // Port of erts/emulator/beam/erl_monitor_link.c (erts_monitor_set_dead_dist,
    // erts_link_set_dead_dist), OTP-29.1.1.
    pub(super) fn dead(nodename: u32) -> Self {
        let mld = Self::new(nodename);
        // SAFETY: the allocation has not been published and its caller owns the initial ref.
        unsafe { mld.alive.get().write(0) };
        mld
    }

    /// `erts_mon_link_dist_inc_refc`: acquire the reference of an extended monitor or link.
    // Port of erts/emulator/beam/erl_monitor_link.h (erts_mon_link_dist_inc_refc), OTP-29.1.1.
    pub(super) fn inc_refc(self) {
        let previous = self.refc.fetch_add(1, Ordering::Relaxed);
        debug_assert!(previous > 0);
    }

    /// Release a monitor, link or disconnected entry's reference on the normal scheduler.
    // Port of erts/emulator/beam/erl_monitor_link.h (erts_mon_link_dist_dec_refc), OTP-29.1.1.
    pub(super) fn dec_refc(self) {
        let previous = self.refc.fetch_sub(1, Ordering::Relaxed);
        debug_assert!(previous > 0);
        if previous == 1 {
            schedule_mon_link_dist_destruction(self);
        }
    }
}

/// Signature of the emulator's scheduler-owned later cleanup operation.
pub type ErtsScheduleThrPrgrLaterCleanupOpFn =
    fn(fn(*mut ()), *mut (), *mut ErtsThrPrgrLaterOp, usize);

// SAFETY: the definition in erl_process supplies the same Rust ABI and signature. Only
// the normal scheduler dropping the final reference calls it with an unqueued embedded lop.
unsafe extern "Rust" {
    safe fn erts_schedule_thr_prgr_later_cleanup_op(
        later_func: fn(*mut ()),
        later_data: *mut (),
        lop: *mut ErtsThrPrgrLaterOp,
        size: usize,
    );
}

const _: ErtsScheduleThrPrgrLaterCleanupOpFn = erts_schedule_thr_prgr_later_cleanup_op;

// Port of erts/emulator/beam/erl_monitor_link.c (erts_schedule_mon_link_dist_destruction__),
// OTP-29.1.1.
fn schedule_mon_link_dist_destruction(mld: MonLnkDistPtr) {
    erts_schedule_thr_prgr_later_cleanup_op(
        mon_link_dist_destroy,
        mld.0.as_ptr().cast(),
        mld.cleanup_lop.get(),
        std::mem::size_of::<super::MonLnkDist>(),
    );
}

// Port of erts/emulator/beam/erl_monitor_link.c (mon_link_dist_destroy), OTP-29.1.1.
fn mon_link_dist_destroy(data: *mut ()) {
    // SAFETY: thread progress has passed every borrowed read of the zero-refc record and
    // removed its later op from the list. This callback exclusively owns the allocation.
    unsafe {
        let mld = NonNull::new_unchecked(data.cast::<super::MonLnkDist>());
        let dist = mld.as_ptr();
        debug_assert_eq!((*dist).refc.load(Ordering::Relaxed), 0);
        debug_assert_eq!(*(*dist).alive.get(), 0);
        let roots = &*(*dist).roots.0.get();
        debug_assert!(roots.links.is_none());
        debug_assert!(roots.monitors.is_none());
        debug_assert!(roots.orig_name_monitors.is_none());
        debug_assert!(roots.dist_pend_spawn_exit.is_none());
        dist.drop_in_place();
        arinsal_alloc::typed::erts_free(ErtsAlcType::ML_DIST, mld.cast());
    }
}

// SAFETY: all mutation of a published live record is serialized by mtx or atomic. Only
// disconnect cleanup mutates the roots once alive has been cleared under mtx.
unsafe impl Sync for super::MonLnkDist {}

/// The pinned distribution mutex and the record whose live roots it protects.
pub(super) struct MonLnkDistGuard<'a> {
    dist: &'a super::MonLnkDist,
    _guard: EthrMutexGuard<'a>,
}

impl<'a> MonLnkDistGuard<'a> {
    pub(super) fn lock(dist: &'a super::MonLnkDist) -> Self {
        // SAFETY: the distribution record is allocated in place until the progress callback.
        let mtx = unsafe { Pin::new_unchecked(&dist.mtx) };
        Self {
            dist,
            _guard: mtx.lock(),
        }
    }

    pub(super) fn is_alive(&self) -> bool {
        // SAFETY: this guard holds dist->mtx.
        unsafe { *self.dist.alive.get() != 0 }
    }

    pub(super) fn mark_dead(&mut self) {
        assert!(self.is_alive());
        // SAFETY: this guard holds dist->mtx.
        unsafe { self.dist.alive.get().write(0) };
    }
}

/// Connection roots move from the entry mutex's protection to the sole cleanup owner.
#[derive(Default)]
#[repr(transparent)]
pub(super) struct MonLnkDistRoots(UnsafeCell<super::MonLnkDistRoots>);

// SAFETY: live roots are serialized by the connection mutex. Once it marks the connection
// dead, only the unique cleanup owner can access the roots.
unsafe impl Send for MonLnkDistRoots {}
// SAFETY: the same lock-to-owner transition serializes every shared access to the roots.
unsafe impl Sync for MonLnkDistRoots {}

impl MonLnkDistRoots {
    pub(super) fn with_live<R>(
        &self,
        alive: &MonLnkDistGuard<'_>,
        f: impl FnOnce(&mut super::MonLnkDistRoots) -> R,
    ) -> R {
        assert!(alive.is_alive());
        // SAFETY: the caller holds this connection's mutex and the roots are still live.
        f(unsafe { &mut *self.0.get() })
    }

    /// The roots read without `mtx`, as dist.c print_monitor_info / print_link_info read
    /// `dep->mld->monitors`, `orig_name_monitors` and `links`.
    // Port of erts/emulator/beam/dist.c (print_monitor_info, print_link_info), OTP-29.1.1.
    pub(super) fn unlocked(&self) -> &super::MonLnkDistRoots {
        // SAFETY: every writer of the roots is a managed thread holding `mtx` or the cleanup
        // owner (a managed thread too); the callers, the crash dump and `system_info(dist)`,
        // have blocked every other managed thread.
        unsafe { &*self.0.get() }
    }
}

pub(super) fn with_dead_roots<R>(
    cleanup: &mut super::MonLnkDistCleanup,
    f: impl FnOnce(&mut super::MonLnkDistRoots) -> R,
) -> R {
    // SAFETY: mark_dead issued exactly one cleanup owner after excluding live accesses.
    f(unsafe { &mut *cleanup.0.roots.0.get() })
}

/// The next node of a circular monitor or link list after a cleanup slice.
#[derive(Default)]
pub struct MonLnkListYieldState(pub(super) Option<NodePtr>);

// SAFETY: after a yield only the cleanup owner can use the cursor or the dead list.
unsafe impl Send for MonLnkListYieldState {}

impl MonLnkListYieldState {
    /// `*vyspp == NULL`: no walk is suspended.
    pub fn is_null(&self) -> bool {
        self.0.is_none()
    }
}

/// The `ERTS_ALC_T_ML_YIELD_STATE` continuation of an intrusive tree delete walk.
pub struct MonLnkTreeYieldState<H: NodeHandle>(AllocBlock, std::marker::PhantomData<H>);

// SAFETY: the typed block owns the detached tree walk and moves with it.
unsafe impl<H: NodeHandle + Send> Send for MonLnkTreeYieldState<H> {}

impl<H: NodeHandle> MonLnkTreeYieldState<H> {
    pub(super) fn new(state: super::TreeDeleteYieldState<H>) -> Self {
        let mut block = AllocBlock::new(
            ErtsAlcType::ML_YIELD_STATE,
            std::mem::size_of::<super::TreeDeleteYieldState<H>>()
                .div_ceil(std::mem::size_of::<u64>()),
        )
        .expect("erts_alloc ERTS_ALC_T_ML_YIELD_STATE");
        // SAFETY: the new word-aligned block is exclusively owned and sized for the cursor.
        unsafe {
            block
                .as_mut_ptr()
                .cast::<super::TreeDeleteYieldState<H>>()
                .write(state)
        };
        Self(block, std::marker::PhantomData)
    }

    pub(super) fn state_mut(&mut self) -> &mut super::TreeDeleteYieldState<H> {
        // SAFETY: the typed cursor was initialized on allocation and is borrowed exclusively.
        unsafe { &mut *self.0.as_mut_ptr().cast::<super::TreeDeleteYieldState<H>>() }
    }
}

/// Create the `MONITOR_EXT` pair whose `target.other.ptr` is the resource.
///
/// # Safety
/// The resource payload must remain live until the target acknowledges its monitor count.
// Port of erts/emulator/beam/erl_nif.c (enif_monitor_process), OTP-29.1.1.
pub unsafe fn create_resource_monitor(
    reference: Term,
    resource: NonNull<()>,
    target: Term,
) -> (
    super::Monitor<super::MonitorInfo, super::OriginMonitor>,
    super::Monitor<super::MonitorInfo, super::OriginMonitor>,
) {
    super::Monitor::create_with_origin(
        node_type::MONITOR_RESOURCE,
        reference,
        MonitorOther { ptr: resource },
        target,
        Term::NIL,
        None,
    )
}

/// `erts_alloc(ERTS_ALC_T_SIG_DATA, sizeof(ErtsSigUnlinkOp))` with `from` and `id` set.
// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_make_unlink_op), OTP-29.1.1.
pub(super) fn make_unlink_op(from: Term, id: u64) -> NonNull<super::UnlinkOpData> {
    let bytes = std::mem::size_of::<super::UnlinkOpData>();
    let op = arinsal_alloc::typed::erts_alloc_fnf(ErtsAlcType::SIG_DATA, bytes)
        .unwrap_or_else(|_| arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::SIG_DATA, bytes))
        .cast::<super::UnlinkOpData>();
    // SAFETY: the aligned SIG_DATA block has room for exactly one unlink operation.
    unsafe {
        op.write(super::UnlinkOpData {
            header: [0; super::UNLINK_OP_WORDS - 2],
            from,
            id,
        });
    }
    op
}

/// `ErtsMonitor.other.item` in a queued target half.
// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonLnkNode), OTP-29.1.1.
pub fn queued_monitor_origin(header: NonNull<u8>) -> arinsal_term::Term {
    let node = header.cast::<super::MonLnkNode>();
    if super::node_flags(node) & node_flag::TYPE_MASK == node_type::MONITOR_RESOURCE {
        Term::atom(arinsal_term::atoms::SYSTEM)
    } else {
        other_item(node)
    }
}

pub(super) fn other_item(node: NodePtr) -> Term {
    // SAFETY: the caller holds this half and its other member stores an Eterm.
    unsafe { (*node.as_ptr()).other.item }
}

pub(super) fn resource_ptr(node: NodePtr) -> NonNull<()> {
    // SAFETY: this is a live resource target, initialized with the resource pointer.
    unsafe { (*node.as_ptr()).other.ptr }
}

pub(super) fn unlink_fields(op: NonNull<super::UnlinkOpData>) -> (arinsal_term::Term, u64) {
    // SAFETY: the caller holds a live unlink operation outside any queue.
    let op = unsafe { op.as_ref() };
    (op.from, op.id)
}

pub(super) fn set_unlink_from(mut op: NonNull<super::UnlinkOpData>, from: Term) {
    // SAFETY: the caller owns the live unlink operation exclusively.
    unsafe { op.as_mut().from = from };
}

/// Allocate both link halves and fix the proc half's key to the inline heap.
// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_external_create), OTP-29.1.1.
pub(super) fn alloc_external_link(link: ELink, other: Term) -> (NodePtr, NodePtr) {
    let size = std::mem::size_of::<super::ELink>();
    let ptr = arinsal_alloc::typed::erts_alloc_fnf(ErtsAlcType::LINK_EXT, size)
        .unwrap_or_else(|_| arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::LINK_EXT, size))
        .cast::<super::ELink>()
        .as_ptr();
    // SAFETY: the aligned ELink allocation is exclusive until the halves are returned. The
    // copied term and the link's off-heap chain point into its final heap address.
    unsafe {
        ptr.write(link);
        let mut owners = InlineHeapOwners::new();
        let mut heap = InlineHeapAlloc::new(&mut (*ptr).heap, &mut owners);
        let item = arinsal_term::store_nc(other, &mut heap);
        (*ptr).proc_half.other = MonitorOther { item };
        (*ptr).off_heap = owners.take_monitor_off_heap_head();
        (
            NonNull::new_unchecked(std::ptr::addr_of_mut!((*ptr).proc_half)),
            NonNull::new_unchecked(std::ptr::addr_of_mut!((*ptr).dist_half)),
        )
    }
}

/// Drop a link whose two halves have both been released.
// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_destroy_elink__), OTP-29.1.1.
fn free_external_link(link: NonNull<super::ELink>) {
    // SAFETY: the final link release owns this allocation exclusively.
    unsafe {
        drop(InlineHeapOwners::from_monitor_off_heap_head(
            (*link.as_ptr()).off_heap,
        ));
        let dist = (*link.as_ptr()).dist;
        if let Some(dist) = dist {
            dist.dec_refc();
        }
    }
    arinsal_alloc::typed::erts_free(ErtsAlcType::LINK_EXT, link.cast());
}

// Port of erts/emulator/beam/erl_monitor_link.h (erts_link_dist_insert) and
// erl_monitor_link.c (erts_link_set_dead_dist), OTP-29.1.1.
pub(super) fn set_link_dist(link: NonNull<super::ELink>, dist: MonLnkDistPtr) {
    // SAFETY: the caller holds the link's unpublished halves and initializes dist once.
    unsafe {
        debug_assert!((*link.as_ptr()).dist.is_none());
        (*link.as_ptr()).dist = Some(dist);
    }
}

/// Decode the boxed term in a live external link key.
pub(super) fn external_link_key(key: u64) -> arinsal_term::Term {
    debug_assert_eq!(key & 3, 2);
    // SAFETY: a boxed link key is the external pid in a live `ELink::heap` in the tree, or a
    // live boxed pid borrowed for a lookup.
    unsafe { arinsal_term::Term::from_raw_bits(key) }
}

// Port of erts/emulator/beam/erl_monitor_link.c (ml_cmp_keys), OTP-29.1.1.
#[inline]
pub(super) fn compare_ref_keys(left: Term, right: Term) -> std::cmp::Ordering {
    // SAFETY: monitor-tree keys which are not immediate are live ordinary, PID, or
    // external references, owned by the node or the lookup caller.
    unsafe { arinsal_term::raw::compare_monitor_ref_keys(left, right) }
}

/// `erts_monitor_create(type, ref, orgn, trgt, name, tag)`: allocate the representation the
/// type selects and initialize both embedded halves. `tag` is `Term::NON_VALUE` for
/// `THE_NON_VALUE`; callers add `add_oflags` onto the returned origin half, matching
/// `bif.c:789` (`mdp->origin.flags |= add_oflags`).
// Port of erts/emulator/beam/erl_monitor_link.c:856 (erts_monitor_create), OTP-29.1.1.
pub(super) fn create_monitor<I: MonitorDataPart, O: MonitorDataPart, S>(
    kind: u32,
    reference: Term,
    orgn: MonitorOther,
    trgt: Term,
    name: Term,
    tag: Term,
) -> (NodePtr, Option<NodePtr>) {
    use std::mem::{offset_of, size_of};
    type Data<I, O, S> = MonitorData<I, O, S>;

    let alloc = |allocation_type, size| {
        arinsal_alloc::typed::erts_alloc_fnf(allocation_type, size)
            .unwrap_or_else(|_| arinsal_alloc::typed::erts_alloc_enomem(allocation_type, size))
    };
    let target_offset = offset_of!(Data<I, O, S>, u);
    let ref_key = offset_of!(Data<I, O, S>, reference);
    let other_key = offset_of!(super::MonLnkNode, other);

    // SAFETY: each arm allocates the representation it initializes, sized by its struct (and
    // the trailing heap words of an extended monitor). Headers, terms and halves are written
    // before either half is returned; the reference things copied are live internal refs.
    unsafe {
        // mdp->ref, erts_atomic32_init_nob(&mdp->refc, refc) and the origin half.
        let init = |mdp: *mut Data<I, O, S>, reference: Term, refc: u32, origin| {
            std::ptr::addr_of_mut!((*mdp).reference).write(reference);
            std::ptr::addr_of_mut!((*mdp).reference_count).write(AtomicU32::new(refc));
            let node = std::ptr::addr_of_mut!((*mdp).origin).cast::<super::MonLnkNode>();
            node.write(origin);
            NonNull::new_unchecked(node)
        };
        let target = |mdp: *mut Data<I, O, S>, node| {
            let target = std::ptr::addr_of_mut!((*mdp).u).cast::<super::MonLnkNode>();
            target.write(node);
            Some(NonNull::new_unchecked(target))
        };
        // Copy the 3-word ordinary ref (or 4-word PID ref) as u64 words so stores match
        // `erts_make_ref` (avoiding glibc memcpy call and overlapping 16-byte STLF stalls).
        let copy_ref = |heap: *mut InlineReference| {
            let source = reference.raw_ptr();
            let dst = heap.cast::<u64>();
            let hdr = *source;
            let words = 1 + (hdr >> 6) as usize;
            debug_assert!(words == 3 || words == 4);
            dst.write(hdr);
            dst.add(1).write(*source.add(1));
            dst.add(2).write(*source.add(2));
            if words > 3 {
                dst.add(3).write(*source.add(3));
            }
            boxed_reference(heap)
        };
        match kind {
            node_type::MONITOR_PROC | node_type::MONITOR_PORT | node_type::MONITOR_TIME_OFFSET
                if name == Term::NIL =>
            {
                let (mdp, hp, tag_flag) = if tag == Term::NON_VALUE {
                    let mdhp = alloc(ErtsAlcType::MONITOR, size_of::<MonitorDataHeap<I, O, S>>())
                        .cast::<MonitorDataHeap<I, O, S>>()
                        .as_ptr();
                    (mdhp.cast(), std::ptr::addr_of_mut!((*mdhp).ref_heap), 0u32)
                } else {
                    let mdthp = alloc(
                        ErtsAlcType::MONITOR_TAG,
                        size_of::<MonitorDataTagged<I, O, S>>(),
                    )
                    .cast::<MonitorDataTagged<I, O, S>>()
                    .as_ptr();
                    std::ptr::addr_of_mut!((*mdthp).tag).write(HeapFragmentTerm::new(tag));
                    (
                        mdthp.cast(),
                        std::ptr::addr_of_mut!((*mdthp).ref_heap),
                        node_flag::TAG,
                    )
                };
                let oflags = kind | tag_flag;
                let tflags = kind | node_flag::TARGET | tag_flag;
                let origin =
                    super::MonLnkNode::new(MonitorOther { item: trgt }, 0, ref_key, oflags);
                let origin = init(mdp, copy_ref(hp), 2, origin);
                let node =
                    super::MonLnkNode::new(orgn, target_offset, ref_key - target_offset, tflags);
                (origin, target(mdp, node))
            }
            node_type::MONITOR_SUSPEND => {
                let msp = alloc(
                    ErtsAlcType::MONITOR_SUSPEND,
                    size_of::<MonitorSuspend<I, O, S>>(),
                )
                .cast::<MonitorSuspend<I, O, S>>()
                .as_ptr();
                std::ptr::addr_of_mut!((*msp).next).write(UnsafeCell::new(None));
                std::ptr::addr_of_mut!((*msp).state).write(AtomicUsize::new(0));
                let mdp = msp.cast::<Data<I, O, S>>();
                let flags = kind | node_flag::EXTENDED;
                let origin =
                    super::MonLnkNode::new(MonitorOther { item: trgt }, 0, other_key, flags);
                let origin = init(mdp, Term::NIL, 2, origin);
                let node = super::MonLnkNode::new(
                    orgn,
                    target_offset,
                    other_key,
                    flags | node_flag::TARGET,
                );
                (origin, target(mdp, node))
            }
            node_type::MONITOR_ALIAS => {
                let mdp = alloc(ErtsAlcType::ALIAS, size_of::<Data<I, O, S>>())
                    .cast::<Data<I, O, S>>()
                    .as_ptr();
                // The target union arm holds the reference thing in place of a target half.
                let reference = copy_ref(std::ptr::addr_of_mut!((*mdp).u).cast());
                let origin = super::MonLnkNode::new(orgn, 0, ref_key, kind);
                (init(mdp, reference, 1, origin), None)
            }
            _ => create_monitor_extended::<I, O, S>(kind, reference, orgn, trgt, name, tag),
        }
    }
}

/// Extended monitor allocation arm of `erts_monitor_create`, kept out of line so the common
/// `MONITOR_PROC` path does not spill registers or reserve extended stack locals.
// Port of erts/emulator/beam/erl_monitor_link.c:918-1055 (erts_monitor_create, MONITOR_EXT),
// OTP-29.1.1.
#[cold]
#[inline(never)]
unsafe fn create_monitor_extended<I: MonitorDataPart, O: MonitorDataPart, S>(
    kind: u32,
    reference: Term,
    orgn: MonitorOther,
    trgt: Term,
    name: Term,
    tag: Term,
) -> (NodePtr, Option<NodePtr>) {
    use std::mem::{offset_of, size_of};
    type Data<I, O, S> = MonitorData<I, O, S>;

    let target_offset = offset_of!(Data<I, O, S>, u);
    let ref_key = offset_of!(Data<I, O, S>, reference);
    let other_key = offset_of!(super::MonLnkNode, other);
    let has_tag = tag != Term::NON_VALUE;
    let tag_flag = if has_tag { node_flag::TAG } else { 0 };
    let node_kind = matches!(kind, node_type::MONITOR_NODE | node_type::MONITOR_NODES);

    // SAFETY: caller upholds the `create_monitor` safety contract; `mdep` is sized for the
    // extended struct plus trailing heap words and initialized before returning either half.
    unsafe {
        let rsz = arinsal_term::size_object(reference);
        let (tsz, reserved, pending_flag, name_flag) =
            if trgt != Term::atom(arinsal_term::atoms::PENDING) {
                let name_flag = if name == Term::NIL {
                    0
                } else {
                    node_flag::NAME
                };
                (arinsal_term::size_object(trgt), 0, 0, name_flag)
            } else {
                // Pending spawn_request(): room for the future external pid; `name`
                // holds the reply tag.
                (0, EXTERNAL_PID_HEAP_SIZE, node_flag::SPAWN_PENDING, 0)
            };
        let osz = if kind == node_type::MONITOR_RESOURCE {
            0
        } else {
            arinsal_term::size_object(orgn.item)
        };
        let thfsz = usize::from(has_tag);
        let size = size_of::<MonitorDataExtended<I, O, S>>()
            + (rsz + osz + tsz + reserved + thfsz) * size_of::<u64>();
        let mdep = arinsal_alloc::typed::erts_alloc_fnf(ErtsAlcType::MONITOR_EXT, size)
            .unwrap_or_else(|_| {
                arinsal_alloc::typed::erts_alloc_enomem(ErtsAlcType::MONITOR_EXT, size)
            })
            .cast::<MonitorDataExtended<I, O, S>>()
            .as_ptr();
        let heap = std::ptr::addr_of_mut!((*mdep).heap).cast::<MaybeUninit<u64>>();
        if has_tag {
            heap.cast::<HeapFragmentTerm>()
                .write(HeapFragmentTerm::new(tag));
        }
        let words = std::slice::from_raw_parts_mut(heap.add(thfsz + reserved), rsz + tsz + osz);
        let mut owners = InlineHeapOwners::new();
        let mut hp = InlineHeapAlloc::new(words, &mut owners);
        let mut copy = |term, words| {
            if words == 0 {
                term
            } else {
                arinsal_term::copy_struct(term, &mut hp, words)
            }
        };
        let reference = copy(reference, rsz);
        let trgt = copy(trgt, tsz);
        let orgn = if osz == 0 {
            orgn
        } else {
            MonitorOther {
                item: copy(orgn.item, osz),
            }
        };
        let (okey, tkey) = if node_kind {
            (other_key, other_key)
        } else {
            (ref_key, ref_key - target_offset)
        };
        let extended = node_flag::EXTENDED | name_flag;
        let mdp = mdep.cast::<Data<I, O, S>>();
        let oflags = kind | tag_flag | extended | pending_flag;
        let tflags = kind | node_flag::TARGET | tag_flag | extended;
        std::ptr::addr_of_mut!((*mdp).reference).write(reference);
        std::ptr::addr_of_mut!((*mdp).reference_count).write(AtomicU32::new(2));
        let origin_ptr = std::ptr::addr_of_mut!((*mdp).origin).cast::<super::MonLnkNode>();
        origin_ptr.write(super::MonLnkNode::new(
            MonitorOther { item: trgt },
            0,
            okey,
            oflags,
        ));
        let target_ptr = std::ptr::addr_of_mut!((*mdp).u).cast::<super::MonLnkNode>();
        target_ptr.write(super::MonLnkNode::new(orgn, target_offset, tkey, tflags));
        let off_heap = owners.take_monitor_off_heap_head();
        let (u, uptr) = if node_kind {
            debug_assert_eq!(off_heap, 0);
            (
                super::MonitorExtendedData {
                    refc: ManuallyDrop::new(std::cell::Cell::new(0)),
                },
                MonitorExtendedPointer {
                    node_monitors: None,
                },
            )
        } else {
            (
                super::MonitorExtendedData {
                    name: ManuallyDrop::new(HeapFragmentTerm::new(name)),
                },
                MonitorExtendedPointer { off_heap },
            )
        };
        std::ptr::addr_of_mut!((*mdep).u).write(u);
        std::ptr::addr_of_mut!((*mdep).uptr).write(UnsafeCell::new(uptr));
        std::ptr::addr_of_mut!((*mdep).dist).write(None);
        (
            NonNull::new_unchecked(origin_ptr),
            Some(NonNull::new_unchecked(target_ptr)),
        )
    }
}

/// `mdep->dist = dist` on a new extended monitor, as dist.c and bif.c do right after
/// `erts_monitor_create`.
pub(super) fn set_monitor_dist<I: MonitorDataPart, O: MonitorDataPart, S>(
    node: NodePtr,
    dist: MonLnkDistPtr,
) {
    let ext = super::node_to_main(node).cast::<MonitorDataExtended<I, O, S>>();
    // SAFETY: the creator still owns both halves exclusively; the field was initialized to None.
    unsafe {
        debug_assert!((*ext.as_ptr()).dist.is_none());
        (*ext.as_ptr()).dist = Some(dist);
    }
}

pub(super) const EXTERNAL_PID_HEAP_SIZE: usize = 4;

/// The ordinary or PID reference thing copied into the monitor's inline heap.
// Port of erts/emulator/beam/erl_monitor_link.c:856 (`erts_monitor_create`) and
// erl_term.h (`ERTS_REF_THING_HEADER`, `ERTS_ORDINARY_REF_MARKER`), OTP-29.1.1.
impl InlineReference {
    /// Decode the numeric resource monitor handle into its inline ordinary reference.
    pub fn ordinary(id: u64) -> Self {
        Self {
            header: (2 << 6) | 0x10,
            marker: u32::MAX,
            numbers: arinsal_erts_process::unique::ordinary_ref_words(id),
            pid: [0; 2],
        }
    }

    /// The reference term borrowing this inline storage.
    pub fn term(&self) -> Term {
        boxed_reference(self)
    }
}

fn boxed_reference(reference: *const InlineReference) -> Term {
    // SAFETY: the caller provides an initialized, word-aligned reference thing living
    // as long as the returned term is used.
    unsafe { Term::from_raw_bits(reference as u64 | 2) }
}

pub(super) fn monitor_data<'a, I: MonitorDataPart, O: MonitorDataPart, S>(
    node: NodePtr,
) -> &'a MonitorData<I, O, S> {
    let data = super::node_to_main(node).cast::<MonitorData<I, O, S>>();
    // SAFETY: the live half keeps the whole initialized data allocation alive.
    unsafe { data.as_ref() }
}

pub(super) fn target_node<I: MonitorDataPart, O: MonitorDataPart, S>(
    data: &MonitorData<I, O, S>,
) -> NodePtr {
    NonNull::from(&data.u).cast()
}

// Port of erts/emulator/beam/erl_rbtree.h (ERTS_RBT_INIT_EMPTY_TNODE), OTP-29.1.1.
#[inline]
pub(super) fn init_tree_links(node: NodePtr) {
    // SAFETY: insertion exclusively owns the node and initializes its overlay before reading it.
    unsafe {
        std::ptr::addr_of_mut!((*node.as_ptr()).node.tree).write(super::TreeLinks {
            parent: 0,
            right: None,
            left: None,
        });
    }
}

// Port of erts/emulator/beam/erl_monitor_link.h (erts_ml_dl_list_insert__), OTP-29.1.1.
#[inline]
pub(super) fn init_list_links(node: NodePtr, next: NodePtr, prev: NodePtr) {
    // SAFETY: insertion exclusively owns the node and initializes its overlay before reading it.
    unsafe {
        std::ptr::addr_of_mut!((*node.as_ptr()).node.list).write(super::ListLinks {
            next: Some(next),
            prev: Some(prev),
        });
    }
}

pub(super) fn monitor_alloc_type(flags: u32) -> ErtsAlcType {
    match flags & node_flag::TYPE_MASK {
        node_type::MONITOR_ALIAS => ErtsAlcType::ALIAS,
        node_type::MONITOR_SUSPEND => ErtsAlcType::MONITOR_SUSPEND,
        _ if flags & node_flag::EXTENDED != 0 => ErtsAlcType::MONITOR_EXT,
        _ if flags & node_flag::TAG != 0 => ErtsAlcType::MONITOR_TAG,
        _ => ErtsAlcType::MONITOR,
    }
}

// Port of erts/emulator/beam/erl_monitor_link.h:1503-1531 (ERTS_GLB_INLINE
// erts_monitor_release, erts_monitor_release_both), OTP-29.1.1: inline refc decrement
// calling out-of-line `erts_monitor_destroy__` only when the last reference drops.
#[inline]
pub(super) fn release_monitor<I: MonitorDataPart, O: MonitorDataPart, S>(
    node: NodePtr,
    count: u32,
) {
    let data = super::node_to_main(node).cast::<MonitorData<I, O, S>>();
    // SAFETY: the caller owns `count` live references to this allocation. Only the last owner
    // passes the count check and gains exclusive ownership for `destroy_monitor`.
    unsafe {
        let old_count = data
            .as_ref()
            .reference_count
            .fetch_sub(count, Ordering::AcqRel);
        debug_assert!(old_count >= count);
        if old_count == count {
            destroy_monitor::<I, O, S>(data);
        }
    }
}

/// Out-of-line monitor destruction once `refc` reaches zero (`erts_monitor_destroy__`).
// Port of erts/emulator/beam/erl_monitor_link.c:1113 (erts_monitor_destroy__), OTP-29.1.1.
#[inline(never)]
unsafe fn destroy_monitor<I: MonitorDataPart, O: MonitorDataPart, S>(
    data: NonNull<MonitorData<I, O, S>>,
) {
    let flags = super::node_flags(data.cast());
    let allocation_type = match flags & node_flag::TYPE_MASK {
        node_type::MONITOR_ALIAS => ErtsAlcType::ALIAS,
        node_type::MONITOR_SUSPEND => ErtsAlcType::MONITOR_SUSPEND,
        _ if flags & (node_flag::EXTENDED | node_flag::TAG) != 0 => {
            // SAFETY: caller transferred exclusive ownership of this tagged/extended block.
            unsafe { destroy_monitor_slow::<I, O, S>(data, flags) };
            return;
        }
        _ => ErtsAlcType::MONITOR,
    };
    arinsal_alloc::typed::erts_free(allocation_type, data.cast());
}

#[cold]
#[inline(never)]
unsafe fn destroy_monitor_slow<I: MonitorDataPart, O: MonitorDataPart, S>(
    data: NonNull<MonitorData<I, O, S>>,
    flags: u32,
) {
    // SAFETY: exclusive ownership of this tagged or extended monitor block; fields match the
    // representation initialized by `create_monitor`.
    let allocation_type = unsafe {
        if flags & node_flag::EXTENDED == 0 {
            let tagged = data.cast::<MonitorDataTagged<I, O, S>>().as_ptr();
            std::ptr::addr_of_mut!((*tagged).tag).drop_in_place();
            ErtsAlcType::MONITOR_TAG
        } else {
            let ext = data.cast::<MonitorDataExtended<I, O, S>>().as_ptr();
            if flags & node_flag::TAG != 0 {
                std::ptr::addr_of_mut!((*ext).heap)
                    .cast::<HeapFragmentTerm>()
                    .drop_in_place();
            }
            match flags & node_flag::TYPE_MASK {
                node_type::MONITOR_NODE => {
                    let list = super::MonitorList::<I, O, S> {
                        first: (*(*ext).uptr.get()).node_monitors,
                        _handles: std::marker::PhantomData,
                    };
                    drop(list);
                }
                node_type::MONITOR_NODES => {}
                _ => drop(InlineHeapOwners::from_monitor_off_heap_head(
                    (*(*ext).uptr.get()).off_heap,
                )),
            }
            if let Some(dist) = (*ext).dist {
                dist.dec_refc();
            }
            if !matches!(
                flags & node_flag::TYPE_MASK,
                node_type::MONITOR_NODE | node_type::MONITOR_NODES
            ) {
                ManuallyDrop::drop(&mut (*ext).u.name);
            }
            ErtsAlcType::MONITOR_EXT
        }
    };
    arinsal_alloc::typed::erts_free(allocation_type, data.cast());
}

pub(super) fn monitor_ext<'a, I: MonitorDataPart, O: MonitorDataPart, S>(
    node: NodePtr,
) -> &'a MonitorDataExtended<I, O, S> {
    let data = super::node_to_main(node).cast::<MonitorDataExtended<I, O, S>>();
    // SAFETY: the live half's kind and flags select the extended representation.
    unsafe { data.as_ref() }
}

pub(super) fn monitor_ext_name<'a, I: MonitorDataPart, O: MonitorDataPart, S>(
    node: NodePtr,
) -> &'a HeapFragmentTerm {
    let data = super::node_to_main(node).cast::<MonitorDataExtended<I, O, S>>();
    // SAFETY: callers read the name field for extended monitors whose type stores a name.
    unsafe { &(*data.as_ptr()).u.name }
}

pub(super) fn nodes_monitor_count<'a, I: MonitorDataPart, O: MonitorDataPart, S>(
    monitor: super::MonitorRef<'a, I, O, S>,
) -> &'a std::cell::Cell<usize> {
    assert_eq!(monitor.kind(), node_type::MONITOR_NODES);
    assert!(!monitor.is_target());
    // SAFETY: MONITOR_NODES initializes the refc union arm. Its origin is only accessed with
    // MAIN held, and the target half never accesses this counter.
    unsafe { &monitor_ext::<I, O, S>(monitor.node).u.refc }
}

/// Read a target subscription's origin count for `erts_processes_monitoring_nodes`.
///
/// # Safety
/// The caller must block thread progress and hold the global node subscription list mutex.
pub unsafe fn blocked_nodes_monitor_count<I: MonitorDataPart, O: MonitorDataPart, S>(
    monitor: super::MonitorRef<'_, I, O, S>,
) -> usize {
    assert!(monitor.kind() == node_type::MONITOR_NODES && monitor.is_target());
    // SAFETY: the target keeps the extended allocation live and writers are blocked.
    unsafe { monitor_ext::<I, O, S>(monitor.node).u.refc.get() }
}

pub(super) fn node_monitor_count<'a, I: MonitorDataPart, O: MonitorDataPart, S>(
    monitor: super::MonitorRef<'a, I, O, S>,
) -> &'a std::cell::Cell<usize> {
    assert_eq!(monitor.kind(), node_type::MONITOR_NODE);
    assert!(!monitor.is_target());
    // SAFETY: the live node origin initializes the refc arm and MAIN owns all access to it.
    unsafe { &monitor_ext::<I, O, S>(monitor.node).u.refc }
}

pub(super) fn node_monitor_subtable<I: MonitorDataPart, O: MonitorDataPart, S>(
    origin: NodePtr,
) -> Option<NodePtr> {
    let ext = monitor_ext::<I, O, S>(origin);
    // SAFETY: this is an extended node origin, and its process holds MAIN.
    unsafe { (*ext.uptr.get()).node_monitors }
}

pub(super) fn set_node_monitor_subtable<I: MonitorDataPart, O: MonitorDataPart, S>(
    origin: NodePtr,
    subtable: Option<NodePtr>,
) {
    let ext = monitor_ext::<I, O, S>(origin);
    // SAFETY: this is an extended node origin, and its process holds MAIN.
    unsafe { (*ext.uptr.get()).node_monitors = subtable };
}

pub(super) fn monitor_tag<'a, I: MonitorDataPart, O: MonitorDataPart, S>(
    node: NodePtr,
    flags: u32,
) -> &'a HeapFragmentTerm {
    let ptr = super::node_to_main(node);
    // SAFETY: a live tagged monitor has an initialized tag word in its selected allocation.
    unsafe {
        if flags & node_flag::EXTENDED != 0 {
            let ext = ptr.cast::<MonitorDataExtended<I, O, S>>().as_ptr();
            &*std::ptr::addr_of!((*ext).heap).cast::<HeapFragmentTerm>()
        } else {
            let tagged = ptr.cast::<MonitorDataTagged<I, O, S>>().as_ptr();
            &*std::ptr::addr_of!((*tagged).tag)
        }
    }
}

pub fn suspend_state<'a>(monitor: NonNull<super::ProcessSuspendMonitor>) -> &'a AtomicUsize {
    // SAFETY: the caller holds a live suspend half or the pending suspend reference.
    unsafe { &monitor.as_ref().state }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (handle_suspend), OTP-29.1.1.
pub fn push_pending_suspend(
    head: &mut Option<NonNull<super::ProcessSuspendMonitor>>,
    monitor: NonNull<super::ProcessSuspendMonitor>,
) {
    // SAFETY: MAIN protects the intrusive next pointer. The target half is live
    // and its extra reference is transferred into the pending list.
    unsafe {
        *monitor.as_ref().next.get() = head.replace(monitor);
        monitor
            .as_ref()
            .md
            .reference_count
            .fetch_add(1, Ordering::Relaxed);
    }
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_handle_pending_suspend), OTP-29.1.1.
pub fn pop_pending_suspend(
    head: &mut Option<NonNull<super::ProcessSuspendMonitor>>,
) -> Option<super::Monitor<super::MonitorInfo, super::OriginMonitor>> {
    let monitor = head.take()?;
    // SAFETY: MAIN owns the pending list and the returned handle adopts its reference.
    let data = unsafe {
        let monitor = monitor.as_ref();
        *head = (*monitor.next.get()).take();
        &monitor.md
    };
    Some(super::Monitor::from_node(super::ContainedNode {
        node: target_node(data),
        _handle: std::marker::PhantomData,
    }))
}

pub(super) fn origin_node<I: MonitorDataPart, O: MonitorDataPart, S>(
    data: &MonitorData<I, O, S>,
) -> NodePtr {
    NonNull::from(&data.origin).cast()
}

// Port of erts/emulator/beam/dist.c (dist_pend_spawn_exit_save_child_result), OTP-29.1.1.
pub(super) fn monitor_origin_other<I: MonitorDataPart, O: MonitorDataPart, S>(
    node: NodePtr,
) -> Term {
    let node = origin_node(monitor_data::<I, O, S>(node));
    // SAFETY: the live origin node owns the aligned term word. A delayed spawn reply
    // publishes this word after filling the reserved heap.
    unsafe {
        let word = std::ptr::addr_of_mut!((*node.as_ptr()).other).cast::<u64>();
        Term::from_raw_bits(std::sync::atomic::AtomicU64::from_ptr(word).load(Ordering::Acquire))
    }
}

// Port of erts/emulator/beam/erl_monitor_link.h (erts_monitor_set_target), OTP-29.1.1.
pub(super) fn set_spawn_result<I: MonitorDataPart, O: MonitorDataPart, S>(
    node: NodePtr,
    result: Term,
) {
    let origin = origin_node(monitor_data::<I, O, S>(node));
    let flags = super::node_flags(origin);
    let ext = super::node_to_main(node)
        .cast::<MonitorDataExtended<I, O, S>>()
        .as_ptr();
    let words = arinsal_term::size_object(result);
    debug_assert!(words <= EXTERNAL_PID_HEAP_SIZE);
    // SAFETY: MAIN or the distribution mutex serializes the writer. The constructor
    // reserved the external PID words before the copied identity terms.
    unsafe {
        let off_heap = std::ptr::addr_of_mut!((*(*ext).uptr.get()).off_heap);
        let mut owners = InlineHeapOwners::from_monitor_off_heap_head(*off_heap);
        let words_start = std::ptr::addr_of_mut!((*ext).heap)
            .cast::<MaybeUninit<u64>>()
            .add(usize::from(flags & node_flag::TAG != 0));
        let words_storage = std::slice::from_raw_parts_mut(words_start, EXTERNAL_PID_HEAP_SIZE);
        let result = arinsal_term::copy_struct(
            result,
            &mut InlineHeapAlloc::new(words_storage, &mut owners),
            words,
        );
        *off_heap = owners.take_monitor_off_heap_head();
        let word = std::ptr::addr_of_mut!((*origin.as_ptr()).other).cast::<u64>();
        std::sync::atomic::AtomicU64::from_ptr(word).store(result.word(), Ordering::Release);
    }
}

impl<I: MonitorDataPart, O: MonitorDataPart, S> super::MonitorRef<'_, I, O, S> {
    /// Swap the pending spawn target's `other.ptr`.
    ///
    /// # Safety
    /// The caller holds the distribution lock or owns the detached monitor. Both the old
    /// and new pointers are null or owned references to the waiting process.
    // Port of erts/emulator/beam/dist.c (erts_dist_pend_spawn_exit_parent_wait), OTP-29.1.1.
    pub unsafe fn swap_waiter(self, waiter: *mut ()) -> *mut () {
        let target = target_node(monitor_data::<I, O, S>(self.node));
        // SAFETY: the distribution owner transfers the reference stored in the aligned other.ptr.
        unsafe {
            let word = std::ptr::addr_of_mut!((*target.as_ptr()).other).cast::<u64>();
            std::sync::atomic::AtomicU64::from_ptr(word).swap(waiter as u64, Ordering::AcqRel)
                as *mut ()
        }
    }
}

pub(super) fn reset_spawn_waiter<I: MonitorDataPart, O: MonitorDataPart, S>(node: NodePtr) {
    let target = target_node(monitor_data::<I, O, S>(node));
    // SAFETY: the target has left the connection list, and has not been published in
    // the pending-exit tree. Its other union now holds a Process pointer.
    unsafe {
        std::ptr::addr_of_mut!((*target.as_ptr()).other)
            .cast::<u64>()
            .write(0)
    };
}

/// The `null_x` stack node used by `mon_lnk_rbt_delete` has only tree links initialized.
pub(super) struct EmptyTreeNode {
    storage: MaybeUninit<super::MonLnkNode>,
}

impl EmptyTreeNode {
    pub(super) fn new() -> Self {
        let mut storage = MaybeUninit::<super::MonLnkNode>::uninit();
        let pointer = storage.as_mut_ptr();
        // SAFETY: `delete_node` uses this temporary only through tree-link accessors, matching
        // `ERTS_RBT_INIT_EMPTY_TNODE`; the remaining monitor fields are never read or written.
        unsafe {
            std::ptr::addr_of_mut!((*pointer).node).write(super::NodeLinks {
                tree: super::TreeLinks {
                    parent: 0,
                    right: None,
                    left: None,
                },
            });
        }
        Self { storage }
    }

    pub(super) fn node_ptr(&mut self) -> NodePtr {
        // SAFETY: `storage` is live for the duration of the deletion and its aligned pointer is
        // non-null; the tree algorithm reads only the initialized `node.tree` field.
        unsafe { NonNull::new_unchecked(self.storage.as_mut_ptr()) }
    }
}

/// Store `ErtsMonitor.other.item` while the caller has exclusive access to the half.
pub(super) fn set_other(node: NodePtr, value: arinsal_term::Term) {
    // SAFETY: the caller owns this unqueued half or borrows it exclusively under its tree lock.
    unsafe { (*node.as_ptr()).other = MonitorOther { item: value } }
}

/// `erts_link_to_other(lnk, NULL)` of a half of the live `ELink` at `elink`.
// Port of erts/emulator/beam/erl_monitor_link.h (erts_link_to_other), OTP-29.1.1.
pub(super) fn elink_other_half(elink: NonNull<super::ELink>, half: NodePtr) -> NodePtr {
    // SAFETY: the caller borrows `half`, a node of the live `ELink` at `elink`; the
    // addresses of its two halves are formed without reading them.
    let (proc_half, dist_half) = unsafe {
        (
            NonNull::new_unchecked(std::ptr::addr_of_mut!((*elink.as_ptr()).proc_half)),
            elink_dist_half(elink),
        )
    };
    if half == dist_half {
        proc_half
    } else {
        dist_half
    }
}
