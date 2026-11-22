//! Raw writes to an exclusively owned monitor half.
//!
//! Port of erts/emulator/beam/erl_proc_sig_queue.c (`erts_proc_sig_send_monitor_down`), OTP-29.1.1.

use super::NodePtr;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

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
