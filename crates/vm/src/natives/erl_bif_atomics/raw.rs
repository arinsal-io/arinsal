//! Port of erts/emulator/beam/erl_bif_atomics.c (AtomicsRef), OTP-29.1.1.

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_arith::big::term_to_uword;
use arinsal_term::{MAGIC_BIN_DATA_OFFSET, MagicBin, MagicRef, Term};
use std::ffi::c_int;
use std::ptr::NonNull;
use std::sync::atomic::AtomicI64;

/// The magic payload followed by `vlen` inline atomic words.
#[repr(C)]
pub(super) struct AtomicsRef {
    is_signed: c_int,
    vlen: usize,
    v: [AtomicI64; 0],
}

arinsal_term::magic_payload!(AtomicsRef => atomics_destructor);

impl AtomicsRef {
    pub(super) fn is_signed(&self) -> bool {
        self.is_signed != 0
    }

    pub(super) fn vlen(&self) -> usize {
        self.vlen
    }
}

// Port of erts/emulator/beam/erl_bif_atomics.c (erts_internal_atomics_new_2), OTP-29.1.1.
pub(super) fn new_atomics_ref(is_signed: bool, vlen: usize) -> Option<MagicBin> {
    let trailing = vlen.checked_mul(size_of::<AtomicI64>())?;
    let orig_size = (MAGIC_BIN_DATA_OFFSET + size_of::<AtomicsRef>()).checked_add(trailing)?;
    let bin = MagicBin::with_uninit_trailing_x_and_refn(
        ErtsAlcType::ATOMICS,
        AtomicsRef {
            is_signed: c_int::from(is_signed),
            vlen,
            v: [],
        },
        trailing,
        align_of::<AtomicI64>(),
        orig_size,
        crate::unique::next_ref_words(),
    );
    let v = bin
        .trailing_ptr::<AtomicsRef>(align_of::<AtomicI64>())
        .expect("inline AtomicsRef array")
        .cast::<AtomicI64>();
    for ix in 0..vlen {
        // SAFETY: this unpublished binary has vlen aligned slots for the initialized cells.
        unsafe { v.add(ix).write(AtomicI64::new(0)) };
    }
    Some(bin)
}

// Port of erts/emulator/beam/erl_bif_atomics.c (get_ref), OTP-29.1.1.
fn get_ref<R>(
    reference: Term,
    visit: impl FnOnce(NonNull<AtomicsRef>, &MagicRef) -> R,
) -> Option<R> {
    // SAFETY: the live BIF argument roots its binary throughout visit.
    unsafe {
        let bin = reference.magic_ref2bin()?;
        Some(visit(MagicRef::data_ptr(bin)?, bin.as_ref()))
    }
}

// Port of erts/emulator/beam/erl_bif_atomics.c (get_ref_ix), OTP-29.1.1.
pub(super) fn get_ref_ix<R>(
    reference: Term,
    index: Term,
    visit: impl FnOnce(&AtomicsRef, &AtomicI64) -> R,
) -> Option<R> {
    get_ref(reference, |p, _| {
        let ix = (term_to_uword(index).ok()? as usize).wrapping_sub(1);
        // SAFETY: get_ref matched the AtomicsRef destructor and the argument roots its binary.
        let header = unsafe { p.as_ref() };
        if ix >= header.vlen {
            return None;
        }
        // SAFETY: new_atomics_ref initialized vlen cells at v, and ix is within vlen.
        let cell = unsafe { &*(&raw const (*p.as_ptr()).v).cast::<AtomicI64>().add(ix) };
        Some(visit(header, cell))
    })
    .flatten()
}

// Port of erts/emulator/beam/erl_bif_atomics.c (atomics_info_1), OTP-29.1.1.
pub(super) fn get_info<R>(
    reference: Term,
    visit: impl FnOnce(&AtomicsRef, usize) -> R,
) -> Option<R> {
    get_ref(reference, |p, bin| {
        // SAFETY: get_ref matched the AtomicsRef destructor and the argument roots its binary.
        visit(unsafe { p.as_ref() }, bin.orig_size())
    })
}
