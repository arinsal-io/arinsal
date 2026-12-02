//! Raw scratch arrays used by `process_info_bif`.
//!
//! Port of `erts/emulator/beam/erl_bif_info.c` (`pi_setup_grow`,
//! `pi_setup_init_extra`), OTP-29.1.1.

use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::Term;
use std::mem::size_of;

/// Grow the caller's selector array and an initialized extra array when OTP's default array fills.
// Port of erts/emulator/beam/erl_bif_info.c (pi_setup_grow), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pi_setup_grow(
    item_ix: &mut *mut i32,
    def_item_ix: *mut i32,
    item_extra: &mut *mut Term,
    def_item_extra: *mut Term,
    size: &mut usize,
    ix: usize,
    default_size: usize,
    item_block: &mut Option<AllocBlock>,
    extra_block: &mut Option<AllocBlock>,
) {
    *size = ix + 1 + default_size;
    let item_words = (*size * size_of::<i32>()).div_ceil(size_of::<u64>());

    if *item_ix == def_item_ix {
        let block = item_block.get_or_insert_with(|| {
            AllocBlock::new(ErtsAlcType::TMP, item_words).expect("erts_alloc ERTS_ALC_T_TMP")
        });
        // SAFETY: `item_ix` addresses `default_size` live stack entries and the TMP block has
        // `item_words` words, enough for `size` selectors. The ranges do not overlap.
        unsafe {
            std::ptr::copy_nonoverlapping(*item_ix, block.as_mut_ptr().cast(), default_size);
        }
        *item_ix = block.as_mut_ptr().cast();
    } else {
        let block = item_block
            .as_mut()
            .expect("spilled item array has a TMP block");
        block
            .realloc(item_words)
            .expect("erts_realloc ERTS_ALC_T_TMP");
        *item_ix = block.as_mut_ptr().cast();
    }

    if !item_extra.is_null() {
        if *item_extra == def_item_extra {
            let block = extra_block.get_or_insert_with(|| {
                AllocBlock::new(ErtsAlcType::TMP, *size).expect("erts_alloc ERTS_ALC_T_TMP")
            });
            // SAFETY: the inline extra array has `default_size` initialized terms; the TMP block
            // has `size` term slots and the source and destination do not overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(*item_extra, block.as_mut_ptr().cast(), default_size);
                for index in default_size..*size {
                    block
                        .as_mut_ptr()
                        .cast::<Term>()
                        .add(index)
                        .write(Term::NON_VALUE);
                }
            }
            *item_extra = block.as_mut_ptr().cast();
        } else {
            let block = extra_block
                .as_mut()
                .expect("spilled extra array has a TMP block");
            block.realloc(*size).expect("erts_realloc ERTS_ALC_T_TMP");
            *item_extra = block.as_mut_ptr().cast();
            // SAFETY: `ix..size` is the newly added or unused tail of the resized TMP array.
            unsafe {
                for index in ix..*size {
                    item_extra.add(index).write(Term::NON_VALUE);
                }
            }
        }
    }
}

/// Point at the caller's inline extra array or allocate and initialize its overflow storage.
// Port of erts/emulator/beam/erl_bif_info.c (pi_setup_init_extra), OTP-29.1.1.
pub(crate) fn pi_setup_init_extra(
    item_extra: &mut *mut Term,
    def_item_extra: *mut Term,
    size: usize,
    default_size: usize,
    extra_block: &mut Option<AllocBlock>,
) {
    if size > default_size {
        let block = extra_block.get_or_insert_with(|| {
            AllocBlock::new(ErtsAlcType::TMP, size).expect("erts_alloc ERTS_ALC_T_TMP")
        });
        *item_extra = block.as_mut_ptr().cast();
    } else {
        *item_extra = def_item_extra;
    }
    // SAFETY: `item_extra` now addresses `size` slots in either the caller's array or TMP block.
    unsafe {
        for index in 0..size {
            item_extra.add(index).write(Term::NON_VALUE);
        }
    }
}

/// Store a selector in the live caller array or its TMP expansion.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_bif), OTP-29.1.1.
pub(crate) fn pi_store_item(item_ix: *mut i32, ix: usize, value: i32) {
    // SAFETY: setup reserves the `ix` slot before this write.
    unsafe { item_ix.add(ix).write(value) };
}

/// Store an extra selector term in the initialized caller array or its TMP expansion.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_bif), OTP-29.1.1.
pub(crate) fn pi_store_extra(item_extra: *mut Term, ix: usize, value: Term) {
    // SAFETY: `pi_setup_init_extra` or `pi_setup_grow` initialized this slot before this write.
    unsafe { item_extra.add(ix).write(value) };
}

/// Read one selector whose slot was initialized by `process_info_setup`.
// Port of erts/emulator/beam/erl_bif_info.c (erts_process_info), OTP-29.1.1.
pub(crate) fn pi_item(item_ix: *const i32, ix: usize) -> usize {
    // SAFETY: the caller uses an index below the setup length, and setup initialized that slot.
    unsafe { item_ix.add(ix).read() as usize }
}

/// Read an extra selector term, returning the C null-array sentinel when there is no extra array.
// Port of erts/emulator/beam/erl_bif_info.c (erts_process_info), OTP-29.1.1.
pub(crate) fn pi_extra(item_extra: *const Term, ix: usize) -> Term {
    if item_extra.is_null() {
        return Term::NON_VALUE;
    }
    // SAFETY: each extra slot is initialized before its selector is appended to the item array.
    unsafe { item_extra.add(ix).read() }
}

/// The initialized prefix of the caller's selector arrays, including any TMP expansion.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_bif), OTP-29.1.1.
pub(super) fn with_pi_args<R>(
    item_ix: *const i32,
    item_extra: *const Term,
    len: usize,
    send: impl FnOnce(&[i32], Option<&[Term]>) -> R,
) -> R {
    // SAFETY: process_info_setup wrote len selectors and initialized the optional extra array.
    let items = unsafe { std::slice::from_raw_parts(item_ix, len) };
    let extras = (!item_extra.is_null()).then(|| {
        // SAFETY: each extra slot of the initialized array is live through send.
        unsafe { std::slice::from_raw_parts(item_extra, len) }
    });
    send(items, extras)
}
