//! Port of erts/emulator/beam/erl_trace.c (ErtsSysMonMsgqLow and the PSD list), OTP-29.1.1.

use super::{ERTS_PSD_SYSMON_MSGQ_LEN_LOW, ErtsPSD, erts_psd_get_ptr, erts_psd_set_ptr};
use crate::receive::FS_MON_MSGQ_LEN_LOW;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::mem::size_of;
use std::ptr::{self, NonNull};
use std::sync::atomic::AtomicPtr;

#[repr(C)]
struct ErtsSysMonMsgqLow {
    next: *mut Self,
    prev: *mut Self,
    session_weak_id: i64,
}

fn first(psd: &AtomicPtr<ErtsPSD>) -> *mut ErtsSysMonMsgqLow {
    erts_psd_get_ptr(psd, ERTS_PSD_SYSMON_MSGQ_LEN_LOW).cast()
}

/// A located queue threshold record under the process's MAIN lock.
pub(crate) struct LowSession<'a> {
    psd: &'a mut AtomicPtr<ErtsPSD>,
    node: NonNull<ErtsSysMonMsgqLow>,
}

// Port of erl_trace.c (get_msgq_low_session), OTP-29.1.1.
pub(crate) fn find(
    psd: &mut AtomicPtr<ErtsPSD>,
    flags: u32,
    weak_id: i64,
) -> Option<LowSession<'_>> {
    let mut current = first(psd);
    debug_assert_eq!(!current.is_null(), flags & FS_MON_MSGQ_LEN_LOW != 0);
    while let Some(node) = NonNull::new(current) {
        // SAFETY: MAIN covers every node reachable through the PSD slot.
        let value = unsafe { node.as_ref() };
        if value.session_weak_id == weak_id {
            return Some(LowSession { psd, node });
        }
        current = value.next;
    }
    None
}

// Port of erl_trace.c (add_msgq_low_session), OTP-29.1.1.
pub(crate) fn add(psd: &mut AtomicPtr<ErtsPSD>, flags: &mut u32, weak_id: i64) {
    let size = size_of::<ErtsSysMonMsgqLow>();
    let node = erts_alloc_fnf(ErtsAlcType::HEAP_FRAG, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::HEAP_FRAG, size))
        .cast::<ErtsSysMonMsgqLow>();
    let next = first(psd);
    // SAFETY: the allocator returned a uniquely owned node and MAIN protects the former head.
    unsafe {
        node.as_ptr().write(ErtsSysMonMsgqLow {
            next,
            prev: ptr::null_mut(),
            session_weak_id: weak_id,
        });
        if !next.is_null() {
            (*next).prev = node.as_ptr();
        }
    }
    erts_psd_set_ptr(psd, ERTS_PSD_SYSMON_MSGQ_LEN_LOW, node.as_ptr().cast());
    *flags |= FS_MON_MSGQ_LEN_LOW;
}

impl LowSession<'_> {
    // Port of erl_trace.c (remove_msgq_low_session), OTP-29.1.1.
    pub(crate) fn remove(self, flags: &mut u32) {
        let ptr = self.node.as_ptr();
        // SAFETY: the node is linked, and MAIN and the exclusive PSD borrow protect all links.
        unsafe {
            let prev = (*ptr).prev;
            let next = (*ptr).next;
            if prev.is_null() {
                erts_psd_set_ptr(self.psd, ERTS_PSD_SYSMON_MSGQ_LEN_LOW, next.cast());
                if next.is_null() {
                    *flags &= !FS_MON_MSGQ_LEN_LOW;
                }
            } else {
                (*prev).next = next;
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
        }
        erts_free(ErtsAlcType::HEAP_FRAG, self.node.cast());
    }
}

// Port of erl_trace.c (erts_consolidate_all_msgq_low_sessions), OTP-29.1.1.
pub(crate) fn consolidate(
    psd: &mut AtomicPtr<ErtsPSD>,
    flags: &mut u32,
    mut enabled: impl FnMut(i64) -> bool,
) {
    let mut current = first(psd);
    while let Some(node) = NonNull::new(current) {
        // SAFETY: MAIN covers the linked node until this iteration removes it.
        let value = unsafe { node.as_ref() };
        current = value.next;
        if !enabled(value.session_weak_id) {
            LowSession { psd, node }.remove(flags);
        }
    }
}

// Port of erl_trace.c (erts_clear_all_msgq_low_sessions), OTP-29.1.1.
pub(crate) fn clear(psd: &mut AtomicPtr<ErtsPSD>) {
    let mut current = erts_psd_set_ptr(psd, ERTS_PSD_SYSMON_MSGQ_LEN_LOW, ptr::null_mut())
        .cast::<ErtsSysMonMsgqLow>();
    while let Some(node) = NonNull::new(current) {
        // SAFETY: the detached list is exclusively owned by this process.
        current = unsafe { node.as_ref() }.next;
        erts_free(ErtsAlcType::HEAP_FRAG, node.cast());
    }
}
