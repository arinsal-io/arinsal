//! Raw writes to an exclusively owned monitor half.
//!
//! Port of erts/emulator/beam/erl_proc_sig_queue.c (`erts_proc_sig_send_monitor_down`), OTP-29.1.1.

use super::NodePtr;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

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
    origin_other: u64,
    target_other: u64,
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
        write_inline_reference(std::ptr::addr_of_mut!((*pointer).reference), reference);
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
fn write_inline_reference(reference: *mut super::InlineReference, id: u64) {
    let words = arinsal_sched::unique::ordinary_ref_words(id);
    // SAFETY: `reference` names the uninitialized inline-reference field in the live MONITOR
    // block; the header, marker, and three number words are each initialized exactly once.
    unsafe {
        std::ptr::addr_of_mut!((*reference).header).write((2 << 6) | 0x10);
        std::ptr::addr_of_mut!((*reference).marker).write(u32::MAX);
        let numbers = std::ptr::addr_of_mut!((*reference).numbers.0).cast::<u8>();
        for (word_index, word) in words.into_iter().enumerate() {
            for (byte_index, byte) in word.to_ne_bytes().into_iter().enumerate() {
                numbers.add(word_index * 4 + byte_index).write(byte);
            }
        }
    }
}

fn write_node(node: *mut super::MonLnkNode, other: u64, offset: u16, key_offset: u16, flags: u32) {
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

/// Store the immediate DOWN reason in `ErtsMonitor.other.item` before its node is queued.
pub(super) fn set_other(node: NodePtr, value: u64) {
    // SAFETY: the caller owns this monitor half, which is not in a process tree or signal queue.
    unsafe { (*node.as_ptr()).other = value }
}
