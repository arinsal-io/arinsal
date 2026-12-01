//! Raw writes to an exclusively owned monitor half.
//!
//! Port of erts/emulator/beam/erl_proc_sig_queue.c (`erts_proc_sig_send_monitor_down`), OTP-29.1.1.

use super::NodePtr;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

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
pub(crate) fn queued_monitor_origin(header: NonNull<u8>) -> arinsal_term::Term {
    // SAFETY: the caller holds the live target half of the held monitor signal.
    unsafe { header.cast::<super::MonLnkNode>().as_ref().other }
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
        (*ptr).proc_half.other = (*ptr).heap.term();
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

type MonitorOwners<I, O, S> = (
    arinsal_alloc::typed::FixAllocArc<super::MonitorData<I, O, S>>,
    arinsal_alloc::typed::FixAllocArc<super::MonitorData<I, O, S>>,
);

/// Allocate the monitor's fixed block, then initialize both halves and its reference words in
/// that block, as `erts_monitor_create` does.
// Port of erts/emulator/beam/erl_monitor_link.c:856 (`erts_monitor_create`), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(super) fn create_monitor_pair<I: super::MonitorDataPart, O: super::MonitorDataPart, S>(
    allocator_ix: usize,
    reference: u64,
    pid_ref_creator: Option<arinsal_term::Term>,
    origin_other: arinsal_term::Term,
    target_other: arinsal_term::Term,
    origin_flags: u32,
    target_flags: u32,
    origin_offset: u16,
    target_offset: u16,
    origin_key_offset: u16,
    target_key_offset: u16,
    info: I,
    origin_state: O,
) -> Result<MonitorOwners<I, O, S>, arinsal_alloc::alloc_util::AllocError> {
    use arinsal_alloc::typed::{ErtsAlcType, FixAllocArc};

    type Data<I, O, S> = super::MonitorData<I, O, S>;
    if std::mem::align_of::<Data<I, O, S>>() > std::mem::align_of::<u64>() {
        return Err(arinsal_alloc::alloc_util::AllocError::OutOfBounds);
    }
    let size = std::mem::size_of::<Data<I, O, S>>();
    let payload =
        arinsal_alloc::typed::fix_alloc_payload_at(allocator_ix, ErtsAlcType::MONITOR, size)?;
    let data = NonNull::new(payload.cast::<Data<I, O, S>>())
        .ok_or(arinsal_alloc::alloc_util::AllocError::InvalidAllocation)?;
    let pointer = data.as_ptr();
    // SAFETY: the fixed allocator returned aligned storage for exactly `Data`; each field is
    // written once before any typed owner or reference to the initialized object is created.
    unsafe {
        let origin = std::ptr::addr_of_mut!((*pointer).origin).cast::<super::MonLnkNode>();
        write_node(
            origin,
            origin_other,
            origin_offset,
            origin_key_offset,
            origin_flags,
        );
        let target = std::ptr::addr_of_mut!((*pointer).target).cast::<super::MonLnkNode>();
        write_node(
            target,
            target_other,
            target_offset,
            target_key_offset,
            target_flags,
        );
        write_inline_reference(
            std::ptr::addr_of_mut!((*pointer).reference),
            reference,
            pid_ref_creator,
        );
        std::ptr::addr_of_mut!((*pointer).reference_count)
            .write(std::sync::atomic::AtomicU32::new(2));
        std::ptr::addr_of_mut!((*pointer).info).write(std::mem::ManuallyDrop::new(info));
        std::ptr::addr_of_mut!((*pointer).origin_state).write(std::cell::UnsafeCell::new(
            std::mem::ManuallyDrop::new(origin_state),
        ));
        std::ptr::addr_of_mut!((*pointer)._signal).write(std::marker::PhantomData);
    }

    // SAFETY: both owners correspond to one of the two references initialized in `refc` above.
    let origin_owner = unsafe { FixAllocArc::from_raw(data) };
    // SAFETY: the second initialized reference to this same live MONITOR block is transferred.
    let target_owner = unsafe { FixAllocArc::from_raw(data) };
    Ok((origin_owner, target_owner))
}

/// Write the full ordinary reference thing in the monitor's trailing inline heap.
// Port of erts/emulator/beam/erl_monitor_link.c:856 (`erts_monitor_create`) and
// erl_term.h (`ERTS_REF_THING_HEADER`, `ERTS_ORDINARY_REF_MARKER`), OTP-29.1.1.
fn write_inline_reference(
    reference: *mut super::InlineReference,
    id: u64,
    pid_ref_creator: Option<arinsal_term::Term>,
) {
    let words = arinsal_sched::unique::ordinary_ref_words(id);
    // write_pid_ref_thing: `num[3] = pid & 0xffffffff`, `num[4] = pid >> 32`, under
    // ERTS_PID_REF_THING_HEADER (one more word than ERTS_REF_THING_HEADER).
    let (header, pid) = match pid_ref_creator {
        Some(pid) => (
            (3 << 6) | 0x10,
            [pid.word() as u32, (pid.word() >> 32) as u32],
        ),
        None => ((2 << 6) | 0x10, [0, 0]),
    };
    // SAFETY: `reference` names the uninitialized inline-reference field in the live MONITOR
    // block; the header, marker, number and pid words are each initialized exactly once.
    unsafe {
        std::ptr::addr_of_mut!((*reference).pid).write(pid);
        std::ptr::addr_of_mut!((*reference).header).write(header);
        std::ptr::addr_of_mut!((*reference).marker).write(u32::MAX);
        let numbers = std::ptr::addr_of_mut!((*reference).numbers.0).cast::<u8>();
        for (word_index, word) in words.into_iter().enumerate() {
            for (byte_index, byte) in word.to_ne_bytes().into_iter().enumerate() {
                numbers.add(word_index * 4 + byte_index).write(byte);
            }
        }
    }
}

fn write_node(
    node: *mut super::MonLnkNode,
    other: arinsal_term::Term,
    offset: u16,
    key_offset: u16,
    flags: u32,
) {
    // SAFETY: the caller passes a node field in the not-yet-initialized monitor allocation.
    unsafe {
        std::ptr::addr_of_mut!((*node).node).write(super::NodeLinks {
            tree: super::TreeLinks {
                parent: 0,
                right: None,
                left: None,
            },
        });
        std::ptr::addr_of_mut!((*node).other).write(other);
        std::ptr::addr_of_mut!((*node).offset).write(offset);
        std::ptr::addr_of_mut!((*node).key_offset).write(key_offset);
        std::ptr::addr_of_mut!((*node).flags).write(flags);
    }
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
    unsafe { (*node.as_ptr()).other = value }
}
