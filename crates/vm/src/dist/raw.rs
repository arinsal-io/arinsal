//! Port of erts/emulator/beam/dist.c (dist_seq_rbt_* and sequence cleanup), OTP-29.1.1.
//! See erts/emulator/beam/dist.h (DistSeqNode) for the inline heap-fragment layout.

use super::{
    ErtsConMonLnkSeqCleanup, ErtsConMonLnkSeqCleanupState, ErtsDistExternal, ErtsDistExternalData,
};
use crate::Pid;
use crate::erl_rbtree::raw::{Links, Rbt, YieldState};
use crate::monitor_link::MonLnkDistPtr;
use crate::node_tables::{DistEntry, DistEntryRef};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, erts_alloc, erts_free};
use arinsal_external::external_dist::erts_make_dist_ext_copy;
use arinsal_term::Term;
use arinsal_term::dist_ext::{DistExtFragment, ExternalHeader, erts_dist_ext_size};
use arinsal_term::message::{
    HFRAG_MEM_OFFSET, InlineHeapAlloc, InlineHeapOwners, NodeFragment, from_message_buffer,
    into_message_buffer,
};
use std::ffi::c_void;
use std::mem::{offset_of, size_of};
use std::ptr::{self, NonNull};

// Port of erts/emulator/beam/dist.c (erts_dist_pend_spawn_exit_parent_wait), OTP-29.1.1.
// erl_monitor_link.h declares ErtsMonitor.other.ptr as void *.
pub(super) fn set_spawn_waiter(
    target: crate::proc_create::ProcessMonitorRef<'_>,
    waiter: Option<crate::ProcPtr>,
) {
    // SAFETY: the caller holds the connection mutex or owns the unpublished half.
    unsafe { target.spawn_waiter_slot() }.set(crate::ProcPtr::into_ptr(waiter).cast());
}

// Port of erts/emulator/beam/dist.c (dist_pend_spawn_exit_save_child_result), OTP-29.1.1.
pub(super) fn spawn_waiter(
    target: crate::proc_create::ProcessMonitorRef<'_>,
) -> Option<crate::ProcPtr> {
    // SAFETY: the caller holds the connection mutex or owns the detached half. The process
    // waits in ERTS_CONTINUE_EXIT_DIST_PEND_SPAWN_MONITORS until the result or connection down.
    crate::ProcPtr::from_ptr(unsafe { target.spawn_waiter_slot() }.get().cast())
}

/// `ErlHeapFragment.mem[0]` precedes the intrusive links in the C struct. On completion the
/// control tuple again uses the entire word area, including these links.
#[repr(C)]
pub(super) struct DistSeqNode {
    hfrag: [u64; HFRAG_MEM_OFFSET / size_of::<u64>() + 1],
    links: Links<Self, libc::c_char>,
    seq_id: u64,
    cnt: i32,
    ctl_len: usize,
}

type NodePtr = *mut DistSeqNode;
type DistSeqRbt = Rbt<DistSeqNode, libc::c_char, { offset_of!(DistSeqNode, links) }>;

const NODE_WORDS: usize = (size_of::<DistSeqNode>() - HFRAG_MEM_OFFSET) / size_of::<u64>();

/// Decode control in the former node area of `external`, then cover unused words with a heap
/// filler.
// Port of erts/emulator/beam/dist.c (erts_net_message, control decode and filler), OTP-29.1.1.
pub(crate) fn decode_control(
    external: &mut DistExtFragment,
    ctl_len: usize,
) -> Option<arinsal_term::Term> {
    let control = external.decode_control(|target, edep| {
        let mut factory = arinsal_term::HeapReservation::new(target, ctl_len);
        arinsal_external::external_dist::erts_decode_dist_ext(&mut factory, edep, true)
    })?;
    external.close_control_area(ctl_len.max(NODE_WORDS));
    Some(control)
}

/// `dep->sequences`, mutated by the controller under the dist entry lock.
#[derive(Default)]
pub(crate) struct DistSeqTree(DistSeqRbt);

// SAFETY: all nodes belong to the exclusively borrowed tree; the entry lock protects it
// until its root is handed off to the scheduler's connection cleanup.
unsafe impl Send for DistSeqTree {}

impl std::fmt::Debug for DistSeqTree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DistSeqTree").field(&self.0.root).finish()
    }
}

/// The fragment branches of `dist.c:erts_net_message`.
pub(super) enum DistFragment {
    /// The packet reaches `data_error`.
    DataError,
    /// The sequence stays in the tree until its last fragment arrives.
    Pending,
    /// The removed sequence's heap fragment is ready for control decoding.
    Complete {
        ctl_len: usize,
        external: DistExtFragment,
    },
}

impl DistSeqNode {
    /// Reserve the whole heap fragment before publishing the sequence in the tree.
    // Port of erts/emulator/beam/dist.c:2103–2119 (erts_net_message), OTP-29.1.1.
    pub(super) fn allocate(ctl_len: usize, edep: &ErtsDistExternal<'_>) -> Option<NodePtr> {
        let used = ctl_len.max(NODE_WORDS);
        let words = used.checked_add(erts_dist_ext_size(edep)?)?;
        let mut hfrag = NodeFragment::new_message_buffer(words);
        hfrag.set_head_used(used);
        let node: NodePtr = into_message_buffer(hfrag).as_ptr().cast();
        // SAFETY: the freshly allocated HEAP_FRAG covers the node prefix and the external
        // descriptor. Write only the fields beyond the allocator's initialized header.
        unsafe {
            ptr::addr_of_mut!((*node).ctl_len).write(ctl_len);
            ptr::addr_of_mut!((*node).seq_id).write(edep.data().seq_id);
            ptr::addr_of_mut!((*node).cnt).write(edep.data().frag_id as i32);
        }
        Some(node)
    }

    /// Install the copied descriptor and consume the first fragment of a pending sequence.
    // Port of erts/emulator/beam/dist.c:2127–2134 (erts_net_message), OTP-29.1.1.
    pub(super) fn copy_first_fragment(node: NodePtr, edep: &ErtsDistExternal<'_>) -> bool {
        // SAFETY: the published node reserves the descriptor and its `data[]` after the
        // control. The input handler is the sole fragment writer. As in erts, the entry
        // lock has been released and teardown can independently detach and clean the tree.
        unsafe {
            ExternalHeader::place(ext_thin(node), erts_make_dist_ext_copy(edep));
            if edep.data().frag_id > 1 {
                (*node).cnt = (*node).cnt.wrapping_sub(1);
                return true;
            }
        }
        false
    }

    /// Release a detached sequence's heap fragment.
    pub(super) fn free_message_buffer(node: NodePtr) {
        // SAFETY: the caller transferred ownership from a detached HEAP_FRAG whose descriptor
        // either has been released or was never initialized.
        drop(unsafe { from_message_buffer(NonNull::new_unchecked(node.cast())) });
    }
}

impl DistSeqTree {
    /// `insert_sequence` of each `DistSeqNode`: its heap fragment's `off_heap.first` and the
    /// `DistEntry *` of its `ErtsDistExternal` (`edep->dep`). The caller blocks thread progress.
    // Port of erts/emulator/beam/dist.c (erts_debug_dist_seq_tree_foreach), OTP-29.1.1.
    pub(crate) fn erts_debug_dist_seq_tree_foreach(
        &self,
        mut f: impl FnMut(usize, Option<&crate::node_tables::DistEntry>),
    ) {
        // SAFETY: the caller blocks thread progress, so the entry's tree is intact and no
        // controller changes it; the callback only reads the nodes.
        unsafe {
            self.0.foreach(|node| {
                let edep = &*ext(node).as_ptr();
                // The node starts with its `ErlHeapFragment`; the walk only reads it.
                let hfrag = std::mem::ManuallyDrop::new(from_message_buffer(
                    NonNull::new_unchecked(node.cast()),
                ));
                f(
                    hfrag.off_heap_first(),
                    edep.dep().map(crate::node_tables::raw::dist_entry_of_head),
                );
            });
        }
    }

    /// Whether `dep->sequences` has a root to clean up.
    pub(super) fn is_empty(&self) -> bool {
        self.0.root.is_null()
    }

    /// `dist_seq_rbt_lookup_insert`: transfer the node to the tree on success.
    // Port of erts/emulator/beam/dist.c:2123 (erts_net_message), OTP-29.1.1.
    pub(super) fn insert(&mut self, node: NodePtr) -> bool {
        // SAFETY: the handler owns this fresh node and holds the entry read lock protecting
        // the tree from teardown. Insertion compares only the initialized sequence IDs.
        unsafe {
            let seq_id = (*node).seq_id;
            self.0
                .insert(node, true, |x| seq_id.cmp(&(*x).seq_id))
                .is_null()
        }
    }

    /// Find the sequence of `ede_data` (`ede.data`), store it when it is a continuation
    /// (`frag_cont`, `erts_dist_ext_frag`), check the order, and delete the tree node on
    /// completion.
    // Port of erts/emulator/beam/dist.c (erts_net_message, ERTS_PREP_DIST_EXT_FRAG_CONT),
    // OTP-29.1.1.
    pub(super) fn finish_fragment(
        &mut self,
        ede_data: &ErtsDistExternalData<'_>,
        frag_cont: bool,
    ) -> DistFragment {
        let (seq_id, frag_id) = (ede_data.seq_id, ede_data.frag_id);
        // SAFETY: the entry lock keeps the tree live, and sequence IDs are set before insertion.
        let node = unsafe { self.0.lookup(|x| seq_id.cmp(&(*x).seq_id)) };
        if node.is_null() {
            return DistFragment::DataError;
        }
        // SAFETY: lookup found a live node, and the entry lock grants exclusive access.
        unsafe {
            if frag_cont && !(*ext(node).as_ptr()).erts_dist_ext_frag(ede_data) {
                return DistFragment::DataError;
            }
            if (*node).cnt as u64 != frag_id {
                return DistFragment::DataError;
            }
            (*node).cnt = (*node).cnt.wrapping_sub(1);
            if frag_id > 1 {
                return DistFragment::Pending;
            }
            self.0.delete(node);
            let ctl_len = (*node).ctl_len;
            DistFragment::Complete {
                ctl_len,
                external: DistExtFragment::from_raw_parts(
                    from_message_buffer(NonNull::new_unchecked(node.cast())),
                    ext(node),
                ),
            }
        }
    }
}

impl Drop for DistSeqTree {
    fn drop(&mut self) {
        // SAFETY: this owner still has exclusive access to an intact tree.
        unsafe {
            self.0.foreach_destroy_yielding(
                &mut YieldState::default(),
                isize::MAX,
                dist_seq_cleanup,
            )
        };
    }
}

/// `erts_get_dist_ext(&seq->hfrag)` of a placed descriptor.
fn ext(node: NodePtr) -> NonNull<ExternalHeader> {
    // SAFETY: the caller accesses a live descriptor placed by `copy_first_fragment`.
    unsafe { ExternalHeader::at(ext_thin(node)) }
}

// Port of erts/emulator/beam/external.h (erts_get_dist_ext), OTP-29.1.1.
fn ext_thin(node: NodePtr) -> NonNull<u64> {
    // SAFETY: the sequence node's ctl_len is initialized at allocation, and its HEAP_FRAG
    // reserves the aligned descriptor immediately after the larger of the node and control.
    let used = unsafe { (*node).ctl_len }.max(NODE_WORDS);
    let pointer = node
        .wrapping_byte_add(HFRAG_MEM_OFFSET + used * size_of::<u64>())
        .cast();
    NonNull::new(pointer).expect("message buffer")
}

// Port of erts/emulator/beam/dist.c (dist_seq_cleanup), OTP-29.1.1.
fn dist_seq_cleanup(node: NodePtr) -> isize {
    // SAFETY: as in erts, cleanup assumes the descriptor has been installed in the tail
    // of each heap fragment owned by the detached tree.
    unsafe { ext(node).as_ptr().drop_in_place() };
    DistSeqNode::free_message_buffer(node);
    1
}

/// `DistSeqNodeYieldState`: private root and restart position after a cleanup slice.
#[derive(Default)]
struct DistSeqNodeYieldState {
    root: DistSeqRbt,
    rbt_ystate: YieldState<DistSeqNode>,
}

/// The allocated continuation of `erts_dist_seq_tree_foreach_delete_yielding`
/// (`ERTS_ALC_T_SEQ_YIELD_STATE`). The walk that finishes the tree frees it; it releases no
/// nodes of its own.
pub(super) struct SeqYieldState(AllocBlock);

// SAFETY: the cursor owns the detached tree and travels between callbacks on one scheduler.
unsafe impl Send for SeqYieldState {}

impl SeqYieldState {
    fn new(state: DistSeqNodeYieldState) -> Self {
        let mut block = AllocBlock::new(
            ErtsAlcType::SEQ_YIELD_STATE,
            size_of::<DistSeqNodeYieldState>().div_ceil(size_of::<u64>()),
        );
        // SAFETY: this block is exclusively owned, word-aligned, and large enough for the state.
        unsafe {
            block
                .as_mut_ptr()
                .cast::<DistSeqNodeYieldState>()
                .write(state)
        };
        Self(block)
    }

    fn state_mut(&mut self) -> &mut DistSeqNodeYieldState {
        // SAFETY: the typed state was initialized at allocation and this borrow is exclusive.
        unsafe { &mut *self.0.as_mut_ptr().cast::<DistSeqNodeYieldState>() }
    }
}

/// Transfer the root on the first slice, retaining a typed restart cursor only after yielding.
// Port of erts/emulator/beam/dist.c (erts_dist_seq_tree_foreach_delete_yielding), OTP-29.1.1.
pub(super) fn erts_dist_seq_tree_foreach_delete_yielding(
    tree: &mut DistSeqTree,
    yield_state: &mut Option<SeqYieldState>,
    reds: isize,
) -> isize {
    let mut first = DistSeqNodeYieldState::default();
    let state = match yield_state {
        Some(state) => state.state_mut(),
        None => {
            first.root = std::mem::take(&mut tree.0);
            &mut first
        }
    };
    // SAFETY: the live tree was detached, and only this continuation reads or frees its nodes.
    let remaining = unsafe {
        state
            .root
            .foreach_destroy_yielding(&mut state.rbt_ystate, reds, dist_seq_cleanup)
    };
    if remaining > 0 {
        // erts_free(ERTS_ALC_T_SEQ_YIELD_STATE, ysp): the tree is empty.
        *yield_state = None;
    } else if yield_state.is_none() {
        *yield_state = Some(SeqYieldState::new(first));
    }
    remaining
}

/// Allocate the cleanup request and its reason together before handing it to the scheduler.
// Port of erts/emulator/beam/dist.c:480-548 (schedule_con_monitor_link_seq_cleanup), OTP-29.1.1.
pub(super) fn schedule_con_monitor_link_seq_cleanup(
    dist: Option<MonLnkDistPtr>,
    seq: DistSeqTree,
    dep: Option<&DistEntry>,
    visibility: Term,
    reason: Term,
) {
    if dist.is_none() && dep.is_none() && seq.is_empty() {
        return;
    }
    let reason_words = if reason.is_non_value() || reason.is_immed() {
        0
    } else {
        arinsal_term::size_object(reason)
    };
    let bytes = size_of::<ErtsConMonLnkSeqCleanup>() + reason_words * size_of::<u64>();
    let ptr = erts_alloc(ErtsAlcType::CML_CLEANUP, bytes).cast::<ErtsConMonLnkSeqCleanup>();
    let (state, connection_id) = match &dist {
        Some(dist) => (
            ErtsConMonLnkSeqCleanupState::Links(Default::default()),
            dist.connection_id,
        ),
        None => (ErtsConMonLnkSeqCleanupState::NodeMonitors, 0),
    };
    let dist = dist.map(MonLnkDistPtr::mark_dead);
    let nodename = dep.map_or(Term::NON_VALUE, |dep| Term::atom(dep.sysname));
    let dep = dep.map(DistEntryRef::from_live);
    // SAFETY: the fresh allocation has room for the header and the trailing reason words.
    unsafe {
        ptr.as_ptr().write(ErtsConMonLnkSeqCleanup {
            state,
            connection_id,
            dist,
            seq,
            dep,
            nodename,
            visibility,
            reason,
            oh: InlineHeapOwners::new(),
            heap: [],
        });
        if reason_words != 0 {
            let words = std::slice::from_raw_parts_mut(
                (&raw mut (*ptr.as_ptr()).heap).cast(),
                reason_words,
            );
            let mut heap = InlineHeapAlloc::new(words, &mut (*ptr.as_ptr()).oh);
            (*ptr.as_ptr()).reason = arinsal_term::copy_struct(reason, &mut heap, reason_words);
        }
    }

    let sid = crate::erts_get_scheduler_id();
    debug_assert_ne!(sid, 0);
    // SAFETY: con_monitor_link_seq_cleanup takes sole ownership of the initialized request.
    unsafe {
        crate::erts_schedule_misc_aux_work(sid, con_monitor_link_seq_cleanup, ptr.as_ptr().cast())
    };
}

// Port of erts/emulator/beam/dist.c:369-477 (con_monitor_link_seq_cleanup), OTP-29.1.1.
unsafe fn con_monitor_link_seq_cleanup(arg: *mut c_void) {
    // SAFETY: the scheduler invocation holds the one live CML_CLEANUP allocation.
    let mut ptr = unsafe { NonNull::new_unchecked(arg.cast::<ErtsConMonLnkSeqCleanup>()) };
    // SAFETY: only this callback can access the cleanup state until it yields or frees it.
    if super::cleanup_connection(unsafe { ptr.as_mut() }) {
        // SAFETY: drop the off-heap lists and other owned fields while the payload is live.
        unsafe { ptr::drop_in_place(ptr.as_ptr()) };
        erts_free(ErtsAlcType::CML_CLEANUP, ptr.cast());
    } else {
        let sid = crate::erts_get_scheduler_id();
        debug_assert_ne!(sid, 0);
        // SAFETY: the callback takes back the same allocation on the next invocation.
        unsafe { crate::erts_schedule_misc_aux_work(sid, con_monitor_link_seq_cleanup, arg) };
    }
}

/// `kill_dist_ctrl_proc`: a `kill` exit signal from the init process (`erts_init_process_id`)
/// to the process controller `pid`; its exit then runs `erts_do_net_exits` for the connection.
// Port of erts/emulator/beam/dist.c:897-903 (kill_dist_ctrl_proc), OTP-29.1.1.
fn kill_dist_ctrl_proc(arg: *mut c_void) {
    let pid = arinsal_term::raw::term_from_bits(arg.addr() as u64);
    let init = arinsal_term::ptab::erts_init_process_id();
    crate::erl_process::proc_tab_lookup_raw(Pid::from_internal(init), |init_proc| {
        crate::process::erts_proc_sig_send_exit(
            Some(init_proc.ptr()),
            init,
            pid,
            Term::atom(arinsal_term::atoms::KILL),
            Term::NIL,
            false,
            false,
        );
    })
    .expect("init process");
}

/// `schedule_kill_dist_ctrl_proc`: [`kill_dist_ctrl_proc`] as misc aux work of the calling
/// normal scheduler (scheduler 1 from any other thread).
// Port of erts/emulator/beam/dist.c:905-917 (schedule_kill_dist_ctrl_proc), OTP-29.1.1.
pub(super) fn schedule_kill_dist_ctrl_proc(pid: Pid) {
    let sched_ix = match crate::erts_get_scheduler_id() {
        0 => 1,
        id => id,
    };
    let arg = ptr::without_provenance_mut(pid.word() as usize);
    // SAFETY: the callback decodes the PID word without dereferencing it.
    unsafe { crate::erts_schedule_misc_aux_work(sched_ix, kill_dist_ctrl_proc, arg) };
}
