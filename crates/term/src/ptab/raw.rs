//! Permanent typed table-block allocation for `erl_ptab.c`, OTP-29.1.1.
// Port of erts/emulator/beam/erl_ptab.c:393-463 (erts_ptab_init_table), OTP-29.1.1.

use super::PtabCacheLine;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_permanent_cache_aligned};

/// Allocate the cache-line-aligned permanent `tab` and `free_id_data` block through
/// `erts_alloc_permanent_cache_aligned`, zero all slots, and populate `free_id_data` when
/// `!legacy`.
// Port of erts/emulator/beam/erl_ptab.c:393-463 (erts_ptab_init_table), OTP-29.1.1.
pub(super) fn alloc_table_words(
    allocation_type: ErtsAlcType,
    total_lines: usize,
    slot_lines: usize,
    tab_cache_lines: usize,
    legacy: bool,
) -> &'static [PtabCacheLine] {
    let alloc_sz = total_lines * std::mem::size_of::<PtabCacheLine>();
    let base = erts_alloc_permanent_cache_aligned(allocation_type, alloc_sz);
    debug_assert_eq!(
        base.as_ptr() as usize % std::mem::align_of::<PtabCacheLine>(),
        0
    );
    // SAFETY: `erts_alloc_permanent_cache_aligned` returns a permanent, 64-byte-aligned block of
    // at least `alloc_sz` bytes (`total_lines` `PtabCacheLine`s). Zeroing initializes every
    // `AtomicPtr<()>` to a null pointer, after which the exclusive `&'static mut` slice is
    // initialized in place and frozen into a permanent `&'static` slice.
    unsafe {
        std::ptr::write_bytes(base.as_ptr(), 0, alloc_sz);
        let words =
            std::slice::from_raw_parts_mut(base.as_ptr().cast::<PtabCacheLine>(), total_lines);
        if !legacy {
            for (cl, line) in words[slot_lines..].iter_mut().enumerate() {
                for (cli, slot) in line.0.iter_mut().enumerate() {
                    *slot.get_mut() = (cli * tab_cache_lines + cl) as *mut ();
                }
            }
        }
        &*words
    }
}
