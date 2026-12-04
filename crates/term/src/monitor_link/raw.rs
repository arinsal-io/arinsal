//! Raw writes to an exclusively owned monitor half.
//!
//! Port of erts/emulator/beam/erl_monitor_link.c and erl_proc_sig_queue.c, OTP-29.1.1.

use super::{
    InlineReference, MonitorData, MonitorDataExtended, MonitorDataHeap, MonitorDataPart,
    MonitorDataTagged, MonitorExtendedPointer, MonitorOther, MonitorSuspend, NodeHandle, NodePtr,
    node_flag, node_type,
};
use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::Term;
use arinsal_term::message::{HeapFragmentTerm, InlineHeapAlloc, InlineHeapOwners};
use std::cell::UnsafeCell;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// Connection roots move from the entry mutex's protection to the sole cleanup owner.
#[derive(Default)]
pub(super) struct MonLnkDistRoots(UnsafeCell<super::MonLnkDistRoots>);

// SAFETY: live roots are serialized by the connection mutex. Once it marks the connection
// dead, only the unique cleanup owner can access the roots.
unsafe impl Send for MonLnkDistRoots {}
// SAFETY: the same lock-to-owner transition serializes every shared access to the roots.
unsafe impl Sync for MonLnkDistRoots {}

impl MonLnkDistRoots {
    pub(super) fn with_live<R>(
        &self,
        alive: &std::sync::MutexGuard<'_, bool>,
        f: impl FnOnce(&mut super::MonLnkDistRoots) -> R,
    ) -> R {
        assert!(**alive);
        // SAFETY: the caller holds this connection's mutex and the roots are still live.
        f(unsafe { &mut *self.0.get() })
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

impl<H: NodeHandle> Drop for MonLnkTreeYieldState<H> {
    fn drop(&mut self) {
        // SAFETY: the cursor is still initialized and has this sole owner.
        unsafe {
            self.0
                .as_mut_ptr()
                .cast::<super::TreeDeleteYieldState<H>>()
                .drop_in_place()
        };
    }
}

/// Create the `MONITOR_EXT` pair whose `target.other.ptr` is the resource.
///
/// # Safety
/// The resource payload must remain live until the target acknowledges its monitor count.
// Port of erts/emulator/beam/erl_nif.c (enif_monitor_process), OTP-29.1.1.
pub unsafe fn create_resource_monitor(
    reference: super::MonitorReference,
    resource: NonNull<()>,
    target: Term,
) -> (
    super::Monitor<super::MonitorInfo, super::OriginMonitor>,
    super::Monitor<super::MonitorInfo, super::OriginMonitor>,
) {
    super::Monitor::create_with_origin(
        None,
        node_type::MONITOR_RESOURCE,
        reference,
        MonitorOther { ptr: resource },
        target,
        0,
        super::MonitorInfo::default(),
        super::OriginMonitor::Resource,
    )
}

pub(super) fn init_unlink_op(
    block: &mut arinsal_alloc::typed::AllocBlock,
    from: arinsal_term::Term,
    id: u64,
) {
    // SAFETY: the aligned SIG_DATA block has room for exactly one unlink operation.
    unsafe {
        block
            .as_mut_ptr()
            .cast::<super::UnlinkOpData>()
            .write(super::UnlinkOpData {
                header: [0; super::UNLINK_OP_WORDS - 2],
                from,
                id,
            });
    }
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

pub(super) fn take_unlink_block(header: NonNull<u8>) -> arinsal_alloc::typed::AllocBlock {
    // SAFETY: the caller removed the operation from its queue and owns the live block.
    unsafe {
        arinsal_alloc::typed::AllocBlock::from_raw(
            header,
            arinsal_alloc::typed::ErtsAlcType::SIG_DATA,
            super::UNLINK_OP_WORDS,
        )
    }
}

pub(super) fn unlink_fields(header: *const u8) -> (arinsal_term::Term, u64) {
    // SAFETY: the caller holds a live unlink operation outside any queue.
    let op = unsafe { &*header.cast::<super::UnlinkOpData>() };
    (op.from, op.id)
}

/// Allocate both link halves and fix the proc half's key to the inline heap.
// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_external_create), OTP-29.1.1.
pub(super) fn alloc_external_link(link: super::ELink) -> (NodePtr, NodePtr) {
    use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};

    let words = std::mem::size_of::<super::ELink>().div_ceil(std::mem::size_of::<u64>());
    let block = AllocBlock::new(ErtsAlcType::LINK_EXT, words).expect("erts_alloc link_ext");
    let ptr = block.into_raw().cast::<super::ELink>().as_ptr();
    // SAFETY: the allocator provided aligned storage for ELink. This initializes it in
    // place before exposing either half, so its boxed key stays valid until link destruction.
    unsafe {
        ptr.write(link);
        (*ptr).proc_half.other = MonitorOther {
            item: (*ptr).heap.term(),
        };
        (
            NonNull::new_unchecked(std::ptr::addr_of_mut!((*ptr).proc_half)),
            NonNull::new_unchecked(std::ptr::addr_of_mut!((*ptr).dist_half)),
        )
    }
}

/// Drop a link whose two halves have both been released.
// Port of erts/emulator/beam/erl_monitor_link.c (erts_link_destroy_elink__), OTP-29.1.1.
pub(super) fn free_external_link(link: NonNull<super::ELink>) {
    use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};

    let words = std::mem::size_of::<super::ELink>().div_ceil(std::mem::size_of::<u64>());
    // SAFETY: the final link release owns this allocation exclusively, and it came
    // from alloc_external_link with this allocation type and word count.
    unsafe {
        link.as_ptr().drop_in_place();
        drop(AllocBlock::from_raw(
            link.cast(),
            ErtsAlcType::LINK_EXT,
            words,
        ));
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

/// Allocate the selected monitor representation and initialize its embedded halves.
// Port of erts/emulator/beam/erl_monitor_link.c:856 (`erts_monitor_create`), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_monitor<I: MonitorDataPart, O: MonitorDataPart, S>(
    allocator_ix: usize,
    reference: super::MonitorReference,
    mut orgn: MonitorOther,
    mut trgt: Term,
    origin_flags: u32,
    target_flags: u32,
    info: super::MonitorInfo,
    state: super::OriginMonitor,
) -> (NodePtr, Option<NodePtr>) {
    type Data<I, O, S> = MonitorData<I, O, S>;
    type Extended<I, O, S> = MonitorDataExtended<I, O, S>;
    use std::mem::{offset_of, size_of};

    let kind = origin_flags & node_flag::TYPE_MASK;
    let mut name = info.port_name.map_or_else(
        || {
            info.name.as_deref().map_or(Term::NIL, |name| {
                Term::atom(
                    arinsal_term::global_atoms()
                        .intern(name)
                        .expect("atom table full"),
                )
            })
        },
        Term::atom,
    );
    let mut dist = None;
    match (info.dist_target, info.dist_origin) {
        (Some(remote), None) => {
            trgt = remote.target;
            name = remote.reply_tag.unwrap_or(name);
            dist = Some(remote.dist);
        }
        (None, Some(remote)) => {
            orgn = MonitorOther {
                item: remote.watcher,
            };
            dist = Some(remote.dist);
        }
        (None, None) => match state {
            super::OriginMonitor::Port { port_id, .. } => {
                trgt = port_id.unwrap_or(Term::atom(arinsal_term::atoms::UNDEFINED));
            }
            super::OriginMonitor::DistPort { object } => trgt = object,
            _ => {}
        },
        _ => unreachable!("one external endpoint per monitor"),
    }

    let tagged = origin_flags & node_flag::TAG != 0;
    let pending = origin_flags & node_flag::SPAWN_PENDING != 0;
    let alias = kind == node_type::MONITOR_ALIAS;
    let suspend = kind == node_type::MONITOR_SUSPEND;
    let pid_key = matches!(
        kind,
        node_type::MONITOR_SUSPEND | node_type::MONITOR_NODE | node_type::MONITOR_NODES
    );
    let reference = reference.term;
    let reserved = usize::from(pending) * EXTERNAL_PID_HEAP_SIZE;
    let (allocation_type, size, terms_words) = match kind {
        node_type::MONITOR_PROC | node_type::MONITOR_PORT | node_type::MONITOR_TIME_OFFSET
            if origin_flags & node_flag::NAME == 0 =>
        {
            if tagged {
                (
                    ErtsAlcType::MONITOR_TAG,
                    size_of::<MonitorDataTagged<I, O, S>>(),
                    [0; 3],
                )
            } else {
                (
                    ErtsAlcType::MONITOR,
                    size_of::<MonitorDataHeap<I, O, S>>(),
                    [0; 3],
                )
            }
        }
        node_type::MONITOR_ALIAS => (ErtsAlcType::ALIAS, size_of::<Data<I, O, S>>(), [0; 3]),
        node_type::MONITOR_SUSPEND => (
            ErtsAlcType::MONITOR_SUSPEND,
            size_of::<MonitorSuspend<I, O, S>>(),
            [0; 3],
        ),
        _ => {
            let origin_words = if kind == node_type::MONITOR_RESOURCE {
                0
            } else {
                // SAFETY: the constructor supplies a term for every non-resource origin.
                arinsal_term::size_object(unsafe { orgn.item })
            };
            let words = [
                arinsal_term::size_object(reference),
                arinsal_term::size_object(trgt),
                origin_words,
            ];
            let size = size_of::<Extended<I, O, S>>()
                + (usize::from(tagged) + reserved + words.iter().sum::<usize>()) * size_of::<u64>();
            (ErtsAlcType::MONITOR_EXT, size, words)
        }
    };
    let ext = allocation_type == ErtsAlcType::MONITOR_EXT;
    let payload = arinsal_alloc::typed::erts_alloc_fnf_at(allocator_ix, allocation_type, size)
        .unwrap_or_else(|_| arinsal_alloc::typed::erts_alloc_enomem(allocation_type, size));
    let pointer = payload.cast::<Data<I, O, S>>().as_ptr();
    let target_offset = offset_of!(Data<I, O, S>, u);
    let ref_offset = offset_of!(Data<I, O, S>, reference);
    let other_offset = offset_of!(super::MonLnkNode, other);

    // SAFETY: the selected allocator returned aligned storage for this representation
    // and its trailing words. The headers, terms and nodes are initialized before either
    // half becomes observable. The alias union contains reference words in place of its target.
    unsafe {
        let origin_node = std::ptr::addr_of_mut!((*pointer).origin).cast::<super::MonLnkNode>();
        let target = std::ptr::addr_of_mut!((*pointer).u).cast::<super::MonLnkNode>();
        let (reference, trgt, orgn) = if ext {
            let extended = pointer.cast::<Extended<I, O, S>>();
            let heap = std::ptr::addr_of_mut!((*extended).heap).cast::<MaybeUninit<u64>>();
            if let Some(tag) = info.tag {
                heap.cast::<HeapFragmentTerm>()
                    .write(HeapFragmentTerm::new(tag));
            }
            let terms_start = heap.add(usize::from(tagged) + reserved);
            let words = std::slice::from_raw_parts_mut(terms_start, terms_words.iter().sum());
            let mut owners = InlineHeapOwners::new();
            let mut heap = InlineHeapAlloc::new(words, &mut owners);
            let mut copy = |term, words| {
                if words == 0 {
                    term
                } else {
                    arinsal_term::copy_struct(term, &mut heap, words).expect("monitor term size")
                }
            };
            let reference = copy(reference, terms_words[0]);
            let trgt = copy(trgt, terms_words[1]);
            let orgn = if terms_words[2] == 0 {
                orgn
            } else {
                MonitorOther {
                    item: copy(orgn.item, terms_words[2]),
                }
            };
            let u = if matches!(kind, node_type::MONITOR_NODE | node_type::MONITOR_NODES) {
                super::MonitorExtendedData {
                    refc: ManuallyDrop::new(std::cell::Cell::new(0)),
                }
            } else {
                super::MonitorExtendedData {
                    name: ManuallyDrop::new(HeapFragmentTerm::new(name)),
                }
            };
            std::ptr::addr_of_mut!((*extended).u).write(u);
            let off_heap = owners.take_monitor_off_heap_head();
            let uptr = if matches!(kind, node_type::MONITOR_NODE | node_type::MONITOR_NODES) {
                debug_assert_eq!(off_heap, 0);
                MonitorExtendedPointer {
                    node_monitors: None,
                }
            } else {
                MonitorExtendedPointer { off_heap }
            };
            std::ptr::addr_of_mut!((*extended).uptr).write(UnsafeCell::new(uptr));
            std::ptr::addr_of_mut!((*extended).dist).write(dist);
            (reference, trgt, orgn)
        } else if suspend {
            let suspend = pointer.cast::<MonitorSuspend<I, O, S>>();
            std::ptr::addr_of_mut!((*suspend).next).write(UnsafeCell::new(None));
            std::ptr::addr_of_mut!((*suspend).state).write(AtomicUsize::new(0));
            (Term::NIL, trgt, orgn)
        } else {
            let heap = if alias {
                target.cast::<InlineReference>()
            } else if let Some(tag) = info.tag {
                let tagged = pointer.cast::<MonitorDataTagged<I, O, S>>();
                std::ptr::addr_of_mut!((*tagged).tag).write(HeapFragmentTerm::new(tag));
                std::ptr::addr_of_mut!((*tagged).ref_heap)
            } else {
                std::ptr::addr_of_mut!((*pointer.cast::<MonitorDataHeap<I, O, S>>()).ref_heap)
            };
            let source = reference.raw_ptr();
            let words = 1 + (*source >> 6) as usize;
            std::ptr::copy_nonoverlapping(source, heap.cast::<u64>(), words);
            (
                boxed_reference(heap),
                if alias { orgn.item } else { trgt },
                orgn,
            )
        };
        origin_node.write(super::MonLnkNode::new(
            MonitorOther { item: trgt },
            0,
            if pid_key { other_offset } else { ref_offset },
            origin_flags,
        ));
        if !alias {
            target.write(super::MonLnkNode::new(
                orgn,
                target_offset,
                if pid_key {
                    other_offset
                } else {
                    ref_offset - target_offset
                },
                target_flags,
            ));
        }
        std::ptr::addr_of_mut!((*pointer).reference).write(reference);
        std::ptr::addr_of_mut!((*pointer).reference_count).write(AtomicU32::new(if alias {
            1
        } else {
            2
        }));
        (
            NonNull::new_unchecked(origin_node),
            (!alias).then(|| NonNull::new_unchecked(target)),
        )
    }
}

pub(super) const EXTERNAL_PID_HEAP_SIZE: usize = 4;

/// The ordinary or PID reference thing copied into the monitor's inline heap.
// Port of erts/emulator/beam/erl_monitor_link.c:856 (`erts_monitor_create`) and
// erl_term.h (`ERTS_REF_THING_HEADER`, `ERTS_ORDINARY_REF_MARKER`), OTP-29.1.1.
impl InlineReference {
    /// Decode the numeric driver monitor handle into its inline ordinary reference.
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

// Port of erts/emulator/beam/erl_monitor_link.h (erts_monitor_release, erts_monitor_release_both)
// and erl_monitor_link.c (erts_monitor_destroy__), OTP-29.1.1.
pub(super) fn release_monitor<I: MonitorDataPart, O: MonitorDataPart, S>(
    node: NodePtr,
    count: u32,
) {
    let data = super::node_to_main(node).cast::<MonitorData<I, O, S>>();
    // SAFETY: owns count live references to this allocation. The last release has
    // exclusive access to both nodes and their storage.
    let old_count = unsafe { data.as_ref() }
        .reference_count
        .fetch_sub(count, Ordering::AcqRel);
    debug_assert!(old_count >= count);
    if old_count != count {
        return;
    }
    let flags = super::node_flags(data.cast());
    let allocation_type = monitor_alloc_type(flags);
    // SAFETY: only the last owner reaches this block. Storage is initialized according
    // to the type and flags written by create_monitor, retained on both halves.
    unsafe {
        match allocation_type {
            ErtsAlcType::MONITOR_TAG => {
                let tagged = data.cast::<MonitorDataTagged<I, O, S>>().as_ptr();
                std::ptr::addr_of_mut!((*tagged).tag).drop_in_place();
            }
            ErtsAlcType::MONITOR_EXT => {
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
                std::ptr::addr_of_mut!((*ext).dist).drop_in_place();
                if !matches!(
                    flags & node_flag::TYPE_MASK,
                    node_type::MONITOR_NODE | node_type::MONITOR_NODES
                ) {
                    ManuallyDrop::drop(&mut (*ext).u.name);
                }
            }
            _ => {}
        }
    }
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
        )
        .expect("reserved external PID heap");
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
