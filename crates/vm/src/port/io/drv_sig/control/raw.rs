//! The data of a port control call: `basep`, `size`, `allocation_type` and `binp` of
//! erts_port_control, kept as `sigdp->u.control` when the call is scheduled.
// Port of erts/emulator/beam/io.c:4268 (erts_port_control), :4080
// (cleanup_scheduled_control) and :4252 (erl_drv_port_control), OTP-29.1.1.

use arinsal_alloc::raw::{BinaryView, OwnedBinaryRef};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};
use arinsal_drv::erl_io_queue::{IolistToBuf, erts_iolist_size, erts_iolist_to_buf_raw};
use arinsal_term::Term;
use arinsal_term::raw::{bitstring_br_val, erts_pin_bitstring};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// The bytes the driver's `control` callback gets (`char *basep`, `ErlDrvSizeT size`) during
/// erts_port_control: the caller's pinned bitstring term, its buffer of 64 bytes, or a block of
/// their own, which the caller ends with [`ControlData::free`] or [`ControlData::schedule`]
/// as erts does. No destructor: these are the locals of erts_port_control, and a value with
/// drop glue would live in memory.
#[must_use = "erts_free(allocation_type, basep)"]
pub(crate) struct ControlData<'t> {
    basep: *mut u8,
    size: usize,
    /// `allocation_type`: the block `basep` was allocated in.
    allocation_type: Option<ErtsAlcType>,
    /// `br->val` of a pinned off-heap binary (`binp`), without a count of its own.
    binp: Option<NonNull<u64>>,
    _term: PhantomData<&'t Term>,
}

/// `sigdp->u.control.{bufp, size, binp}` of a scheduled call: a count on the off-heap `Binary`
/// that holds the bytes, or a `DRV_CTRL_DATA` block.
pub(crate) struct ScheduledControl {
    bufp: *mut u8,
    size: usize,
    /// The count on `binp` (`erts_refc_inc(&binp->intern.refc, 1)`); `None` for a block.
    binp: Option<OwnedBinaryRef>,
}

/// erts_port_control's first-pass buffer for iodata (`8 * 1024`).
const TRY_CALL_BUF_SIZE: usize = 8 * 1024;

impl<'t> ControlData<'t> {
    /// The control data of `data`: a byte-aligned bitstring in place (`ERTS_PIN_BITSTRING`),
    /// any other iodata flattened into `small` or a block of its own. `None` is
    /// `ERTS_PORT_OP_BADARG`.
    // Port of erts/emulator/beam/io.c:4294-4358 (erts_port_control), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn get(
        data: &'t Term,
        try_call: bool,
        small: &'t mut [MaybeUninit<u8>; 64],
    ) -> Option<Self> {
        let data = *data;
        if data.is_bitstring() {
            let pinned = erts_pin_bitstring(data);
            if !pinned.size.is_multiple_of(8) {
                return None;
            }
            if pinned.offset.is_multiple_of(8) {
                return Some(Self {
                    basep: (pinned.base as *mut u8).wrapping_add(pinned.offset / 8),
                    size: pinned.size / 8,
                    allocation_type: None,
                    binp: if pinned.is_off_heap() {
                        bitstring_br_val(data)
                    } else {
                        None
                    },
                    _term: PhantomData,
                });
            }
        }
        // handle_iodata
        if try_call {
            let basep = small.as_mut_ptr().cast();
            // SAFETY: small supplies 64 writable bytes for the bounded iolist traversal.
            match unsafe { erts_iolist_to_buf_raw(data, basep, small.len()) } {
                IolistToBuf::Ok(size) => {
                    return Some(Self {
                        basep,
                        size,
                        allocation_type: None,
                        binp: None,
                        _term: PhantomData,
                    });
                }
                IolistToBuf::TypeError => return None,
                IolistToBuf::Overflow => {}
            }
        }
        Self::alloc_iodata(data, try_call)
    }

    /// Iodata in a `TMP` block (an immediate call is tried, first with 8 KB) or in its final
    /// `DRV_CTRL_DATA` block.
    // Port of erts/emulator/beam/io.c:4313-4358 (erts_port_control, handle_iodata), OTP-29.1.1.
    #[inline(never)]
    fn alloc_iodata(data: Term, try_call: bool) -> Option<Self> {
        if !try_call {
            let size = erts_iolist_size(data)?;
            let (basep, r) = alloc_iolist_to_buf(ErtsAlcType::DRV_CTRL_DATA, data, size);
            debug_assert!(matches!(r, IolistToBuf::Ok(n) if n == size));
            return Some(Self::block(ErtsAlcType::DRV_CTRL_DATA, basep, size));
        }
        // "Try with an 8KB buffer first (will often be enough I guess)."
        let (basep, r) = alloc_iolist_to_buf(ErtsAlcType::TMP, data, TRY_CALL_BUF_SIZE);
        match r {
            IolistToBuf::Ok(size) => Some(Self::block(ErtsAlcType::TMP, basep, size)),
            IolistToBuf::TypeError => {
                erts_free(ErtsAlcType::TMP, NonNull::new(basep)?);
                None
            }
            IolistToBuf::Overflow => {
                erts_free(ErtsAlcType::TMP, NonNull::new(basep)?);
                let size = erts_iolist_size(data)?;
                let (basep, r) = alloc_iolist_to_buf(ErtsAlcType::TMP, data, size);
                debug_assert!(matches!(r, IolistToBuf::Ok(n) if n == size));
                Some(Self::block(ErtsAlcType::TMP, basep, size))
            }
        }
    }

    fn block(allocation_type: ErtsAlcType, basep: *mut u8, size: usize) -> Self {
        Self {
            basep,
            size,
            allocation_type: Some(allocation_type),
            binp: None,
            _term: PhantomData,
        }
    }

    /// `basep`: the driver may write into it, as erts hands it the pinned bytes themselves.
    pub(crate) fn basep(&self) -> *mut std::ffi::c_char {
        self.basep.cast()
    }

    /// `size`.
    pub(crate) fn size(&self) -> usize {
        self.size
    }

    /// `if (allocation_type != ERTS_ALC_T_INVALID) erts_free(allocation_type, basep)`.
    #[inline(always)]
    pub(crate) fn free(self) {
        if let Some(allocation_type) = self.allocation_type
            && let Some(basep) = NonNull::new(self.basep)
        {
            erts_free(allocation_type, basep);
        }
    }

    /// Data a scheduled control keeps until it runs: the off-heap binary with a count of its
    /// own, anything else in a `DRV_CTRL_DATA` block.
    // Port of erts/emulator/beam/io.c:4422-4437 (erts_port_control), OTP-29.1.1.
    pub(crate) fn schedule(self) -> ScheduledControl {
        let (mut bufp, size) = (self.basep, self.size);
        let binp = self.binp.map(|binp| {
            debug_assert!(self.allocation_type.is_none());
            // SAFETY: the pinned term keeps this Binary alive while the count is taken.
            OwnedBinaryRef::retain(unsafe { BinaryView::from_header(binp.as_ptr()) })
        });
        if binp.is_none() && self.allocation_type != Some(ErtsAlcType::DRV_CTRL_DATA) {
            bufp = alloc_copy(self.basep, size);
            self.free();
        }
        ScheduledControl { bufp, size, binp }
    }
}

impl ScheduledControl {
    /// `erl_drv_port_control(port_num, cmd, buff, size)`: `buff` is a `DRV_CTRL_DATA` block the
    /// scheduled control frees.
    // Port of erts/emulator/beam/io.c:4252 (erl_drv_port_control), OTP-29.1.1.
    pub(crate) fn from_driver(bytes: &[u8]) -> Self {
        Self {
            bufp: alloc_copy(bytes.as_ptr(), bytes.len()),
            size: bytes.len(),
            binp: None,
        }
    }

    /// `sigdp->u.control.bufp`.
    pub(crate) fn bufp(&self) -> *mut std::ffi::c_char {
        self.bufp.cast()
    }

    /// `sigdp->u.control.size`.
    pub(crate) fn size(&self) -> usize {
        self.size
    }
}

impl Drop for ScheduledControl {
    /// `cleanup_scheduled_control(binp, bufp)`; the count on `binp` is released with it.
    // Port of erts/emulator/beam/io.c:4080 (cleanup_scheduled_control), OTP-29.1.1.
    fn drop(&mut self) {
        if self.binp.is_none()
            && let Some(bufp) = NonNull::new(self.bufp)
        {
            erts_free(ErtsAlcType::DRV_CTRL_DATA, bufp);
        }
    }
}

/// `basep = erts_alloc(allocation_type, size)` and `erts_iolist_to_buf(data, basep, size)`.
fn alloc_iolist_to_buf(
    allocation_type: ErtsAlcType,
    data: Term,
    size: usize,
) -> (*mut u8, IolistToBuf) {
    let basep = erts_alloc(allocation_type, size).as_ptr();
    // SAFETY: basep holds size writable bytes of a new block, disjoint from the live term.
    (basep, unsafe { erts_iolist_to_buf_raw(data, basep, size) })
}

/// A `DRV_CTRL_DATA` block holding a copy of the `size` bytes at `src`.
fn alloc_copy(src: *const u8, size: usize) -> *mut u8 {
    let basep = erts_alloc(ErtsAlcType::DRV_CTRL_DATA, size).as_ptr();
    // SAFETY: src holds size readable bytes (the caller's data); the new block is disjoint.
    unsafe { std::ptr::copy_nonoverlapping(src, basep, size) };
    basep
}
