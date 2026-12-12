//! Port of erts/emulator/beam/erl_bif_ddll.c, OTP-29.1.1.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free, erts_realloc};
use std::ffi::CStr;
use std::ops::Deref;
use std::ptr::{self, NonNull};

use crate::ProcPtr;
use crate::drv::io::HandlePtr;
use arinsal_drv::erl_io_queue::{IolistToBuf, erts_iolist_size, erts_iolist_to_buf_raw};
use arinsal_term::Term;

/// A name owned by a `DE_Handle` under the driver list lock.
pub(crate) type DdllString = DdllName<{ ErtsAlcType::DDLL_HANDLE.number() }>;

/// An argument string owned by the DDLL BIF.
pub(super) type TmpName = DdllName<{ ErtsAlcType::DDLL_TMP_BUF.number() }>;

/// An owned NUL-terminated string with the allocation type of its DDLL caller.
#[repr(transparent)]
pub(crate) struct DdllName<const TYPE: u32>(NonNull<u8>);

impl<const TYPE: u32> DdllName<TYPE> {
    const ALC_TYPE: ErtsAlcType = ErtsAlcType::from_number(TYPE).unwrap();

    /// Copy the bytes of a C name and append its terminator.
    // Port of erl_bif_ddll.c (pick_list_or_atom, do_load_driver_entry,
    // set_driver_reloading), OTP-29.1.1.
    pub(crate) fn alloc(bytes: &[u8]) -> Self {
        let allocation = erts_alloc(Self::ALC_TYPE, bytes.len() + 1);
        let dst = allocation.as_ptr();
        // SAFETY: The fresh block holds all the bytes and one terminator, and cannot overlap
        // the source.
        unsafe {
            ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            dst.add(bytes.len()).write(0);
        }
        Self(allocation)
    }
}

impl TmpName {
    // Port of erl_bif_ddll.c (pick_list_or_atom), OTP-29.1.1.
    pub(super) fn from_iolist(term: Term) -> Option<Self> {
        let len = erts_iolist_size(term)?;
        let name = Self(erts_alloc(Self::ALC_TYPE, len + 1));
        let dst = name.0.as_ptr();
        // SAFETY: dst is fresh and disjoint from the term's binary payloads. The caller
        // keeps the term live at the same address during both walks.
        let result = unsafe { erts_iolist_to_buf_raw(term, dst, len) };
        if let IolistToBuf::Ok(written) = result {
            debug_assert_eq!(written, len);
            // SAFETY: the C terminator occupies the byte after the iolist payload.
            unsafe { dst.add(len).write(0) };
            Some(name)
        } else {
            None
        }
    }
}

impl<const TYPE: u32> Deref for DdllName<TYPE> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: This owner keeps the initialized, NUL-terminated string alive for the borrow.
        unsafe { CStr::from_ptr(self.0.as_ptr().cast()) }.to_bytes()
    }
}

impl<const TYPE: u32> Drop for DdllName<TYPE> {
    // Port of erl_bif_ddll.c (do_load_driver_entry, reload_driver_entry,
    // ddll_no_more_references, erl_ddll_try_unload_2, erts_ddll_proc_dead), OTP-29.1.1.
    fn drop(&mut self) {
        erts_free(Self::ALC_TYPE, self.0);
    }
}

/// One row of the array built by `build_proc_info`.
#[repr(C)]
struct ProcEntryInfo {
    pid: Term,
    proc: ProcPtr,
    status: usize,
    count: usize,
}

/// The temporary array of process counts, grown by ten entries at a time.
pub(super) struct ProcEntryInfoBuf {
    ptr: NonNull<ProcEntryInfo>,
    len: usize,
    allocated: usize,
}

impl ProcEntryInfoBuf {
    pub(super) fn new() -> Self {
        Self {
            ptr: NonNull::dangling(),
            len: 0,
            allocated: 0,
        }
    }

    // Port of erl_bif_ddll.c (build_proc_info), OTP-29.1.1.
    pub(super) fn add(&mut self, pid: Term, proc: ProcPtr, status: super::Awaiting) {
        let status = status as usize;
        // SAFETY: Only the first len entries have been initialized. They belong to this
        // buffer and cannot be moved while the slice is borrowed.
        let entries = unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) };
        if let Some(entry) = entries
            .iter_mut()
            .find(|entry| entry.pid == pid && entry.status == status)
        {
            entry.count += 1;
            return;
        }
        if self.len == self.allocated {
            let allocation_type = ErtsAlcType::DDLL_TMP_BUF;
            self.allocated += 10;
            let bytes = self.allocated * size_of::<ProcEntryInfo>();
            self.ptr = if self.len == 0 {
                erts_alloc(allocation_type, bytes).cast()
            } else {
                erts_realloc(allocation_type, self.ptr.cast(), bytes).cast()
            };
        }
        // SAFETY: The first free slot is within the freshly grown or existing allocation.
        unsafe {
            self.ptr.as_ptr().add(self.len).write(ProcEntryInfo {
                pid,
                proc,
                status,
                count: 1,
            })
        };
        self.len += 1;
    }

    pub(super) fn counts(&self) -> impl ExactSizeIterator<Item = (Term, usize)> + '_ {
        // SAFETY: Only the initialized prefix is exposed and this borrow holds the block live.
        let entries = unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) };
        entries.iter().map(|entry| (entry.pid, entry.count))
    }
}

impl Drop for ProcEntryInfoBuf {
    fn drop(&mut self) {
        if self.allocated != 0 {
            erts_free(ErtsAlcType::DDLL_TMP_BUF, self.ptr.cast());
        }
    }
}

// Port of erl_bif_ddll.c (erts_ddll_dereference_driver), OTP-29.1.1.
pub(super) fn schedule_no_more_references(dh: HandlePtr) {
    crate::erl_process::erts_scheduler().erts_schedule_misc_op(ddll_no_more_references, dh.addr());
}

// Port of erl_bif_ddll.c (ddll_no_more_references), OTP-29.1.1.
fn ddll_no_more_references(vdh: usize) {
    // The handle is freed only by this operation, under the write lock, once `refc` is
    // zero; a reference taken after scheduling adds one for this operation to release.
    super::ddll_no_more_references(HandlePtr::from_addr(vdh));
}

/// `erts_free(ERTS_ALC_T_DDLL_HANDLE, dh)`: the handle has no driver, references or
/// process entries left.
// Port of erl_bif_ddll.c (ddll_no_more_references, load_driver_entry), OTP-29.1.1.
pub(super) fn free_handle(handle: HandlePtr) {
    let allocation = NonNull::new(handle.as_ptr()).expect("live DDLL handle");
    // SAFETY: The caller holds the write lock. No port, job or process references the handle,
    // its driver was unloaded or never listed, and no misc op is left to run for it.
    unsafe { allocation.drop_in_place() };
    erts_free(ErtsAlcType::DDLL_HANDLE, allocation.cast());
}
