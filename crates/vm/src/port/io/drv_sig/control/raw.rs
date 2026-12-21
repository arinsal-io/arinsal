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

/// The bytes the driver's `control` callback gets (`char *basep`, `ErlDrvSizeT size`) and what
/// keeps them: an own `TMP` or `DRV_CTRL_DATA` block, a count on the off-heap `Binary`
/// (`binp` of a scheduled call), or, for `'t`, the caller's pinned bitstring term.
pub(crate) struct ControlData<'t> {
    basep: *mut u8,
    size: usize,
    /// `allocation_type`: the block `basep` was allocated in, freed with the data.
    allocation_type: Option<ErtsAlcType>,
    /// `br->val` of a pinned off-heap binary (`binp`), without a count of its own.
    binp: Option<NonNull<u64>>,
    /// The count a scheduled call holds on `binp` (`erts_refc_inc(&binp->intern.refc, 1)`).
    binp_refc: Option<OwnedBinaryRef>,
    _term: PhantomData<&'t Term>,
}

/// erts_port_control's first-pass buffer for iodata (`8 * 1024`).
const TRY_CALL_BUF_SIZE: usize = 8 * 1024;

impl<'t> ControlData<'t> {
    /// The control data of `data`: a byte-aligned bitstring in place (`ERTS_PIN_BITSTRING`),
    /// any other iodata flattened into a `TMP` block (an immediate call is tried, first with
    /// 8 KB) or into its final `DRV_CTRL_DATA` block. `None` is `ERTS_PORT_OP_BADARG`.
    // Port of erts/emulator/beam/io.c:4294-4358 (erts_port_control), OTP-29.1.1.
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
                    binp_refc: None,
                    _term: PhantomData,
                });
            }
        }
        // handle_iodata
        if !try_call {
            let size = erts_iolist_size(data)?;
            let (basep, r) = alloc_iolist_to_buf(ErtsAlcType::DRV_CTRL_DATA, data, size);
            debug_assert!(matches!(r, IolistToBuf::Ok(n) if n == size));
            return Some(Self::block(ErtsAlcType::DRV_CTRL_DATA, basep, size));
        }
        let basep = small.as_mut_ptr().cast();
        // SAFETY: small supplies 64 writable bytes for the bounded iolist traversal.
        match unsafe { erts_iolist_to_buf_raw(data, basep, small.len()) } {
            IolistToBuf::Ok(size) => {
                return Some(Self {
                    basep,
                    size,
                    allocation_type: None,
                    binp: None,
                    binp_refc: None,
                    _term: PhantomData,
                });
            }
            IolistToBuf::TypeError => return None,
            IolistToBuf::Overflow => {}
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
            binp_refc: None,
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

    /// The bytes, for the receive trace.
    pub(crate) fn bytes(&self) -> &[u8] {
        if self.size == 0 {
            return &[];
        }
        // SAFETY: basep holds size initialized bytes that live as long as self.
        unsafe { std::slice::from_raw_parts(self.basep, self.size) }
    }

    /// Data a scheduled control keeps until it runs: the off-heap binary with a count of its
    /// own, anything else in a `DRV_CTRL_DATA` block.
    // Port of erts/emulator/beam/io.c:4422-4437 (erts_port_control), OTP-29.1.1.
    pub(crate) fn into_scheduled(mut self) -> ControlData<'static> {
        if let Some(binp) = self.binp {
            debug_assert!(self.allocation_type.is_none());
            // SAFETY: the pinned term keeps this Binary alive while the count is taken.
            let view = unsafe { BinaryView::from_header(binp.as_ptr()) };
            self.binp_refc = Some(OwnedBinaryRef::retain(view));
        } else if self.allocation_type != Some(ErtsAlcType::DRV_CTRL_DATA) {
            let old_basep = self.basep;
            let basep = alloc_copy(old_basep, self.size);
            if let Some(allocation_type) = self.allocation_type
                && let Some(old) = NonNull::new(old_basep)
            {
                erts_free(allocation_type, old);
            }
            self.basep = basep;
            self.allocation_type = Some(ErtsAlcType::DRV_CTRL_DATA);
        }
        // The block and the count move to the scheduled value; `self` then frees nothing.
        ControlData {
            basep: self.basep,
            size: self.size,
            allocation_type: self.allocation_type.take(),
            binp: self.binp,
            binp_refc: self.binp_refc.take(),
            _term: PhantomData,
        }
    }
}

impl ControlData<'static> {
    /// `erl_drv_port_control(port_num, cmd, buff, size)`: `buff` is a `DRV_CTRL_DATA` block the
    /// scheduled control frees.
    // Port of erts/emulator/beam/io.c:4252 (erl_drv_port_control), OTP-29.1.1.
    pub(crate) fn from_driver(bytes: &[u8]) -> Self {
        let basep = alloc_copy(bytes.as_ptr(), bytes.len());
        Self::block(ErtsAlcType::DRV_CTRL_DATA, basep, bytes.len())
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

impl Drop for ControlData<'_> {
    /// `erts_free(allocation_type, basep)` / `cleanup_scheduled_control(binp, bufp)`; the
    /// count on `binp` is released with `binp_refc`.
    fn drop(&mut self) {
        if let Some(allocation_type) = self.allocation_type
            && let Some(basep) = NonNull::new(self.basep)
        {
            erts_free(allocation_type, basep);
        }
    }
}
