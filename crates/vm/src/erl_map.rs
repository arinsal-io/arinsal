//! Map runtime symbols called by BeamAsm generated code.
//!
//! Port of erts/emulator/beam/erl_map.c and erl_map.h (`MAP_HEADER_FLATMAP_SZ`,
//! `erts_map_from_ks_and_vs`), OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use arinsal_term::Term;

fn term(raw: u64) -> Term {
    crate::native_hooks::from_raw(raw)
}

fn raw(value: Term) -> u64 {
    crate::native_hooks::raw(value)
}

/// Returns a pointer to the value stored under `key` in `map`.
// Port of erts/emulator/beam/erl_map.c:186-217 (erts_maps_get), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_get(key: u64, map: u64) -> *const u64 {
    match arinsal_maps::get_ptr(term(map), term(key)) {
        Ok(Some(value)) => value,
        Ok(None) | Err(_) => std::ptr::null(),
    }
}

/// Looks up a key in a map, replacing it only when present.
// Port of erts/emulator/beam/erl_map.c:2036-2103 (erts_maps_update), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_update(
    c_p: *mut ProcessHeader,
    key: u64,
    value: u64,
    map: u64,
    result: *mut u64,
) -> i32 {
    let p = &mut crate::CP::bif_p(c_p);
    // HAlloc: the young heap, else a heap fragment; erts_maps_update never fails to allocate.
    let mut heap = crate::ProcessHeapHandle(p.heap_mut());
    if let Ok(updated) = arinsal_maps::update(term(map), term(key), term(value), &mut heap) {
        crate::raw::beam_common_ffi::write_word(result, raw(updated));
        1
    } else {
        0
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMapsUpdateFn = erts_maps_update;

/// Inserts or replaces one key in a map.
// Port of erts/emulator/beam/erl_map.c:2105-2232 (erts_maps_put), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_put(c_p: *mut ProcessHeader, key: u64, value: u64, map: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    // HAlloc: the young heap, else a heap fragment; erts_maps_put never fails to allocate.
    let mut heap = crate::ProcessHeapHandle(p.heap_mut());
    match arinsal_maps::put(term(map), term(key), term(value), &mut heap) {
        Ok(updated) => raw(updated),
        Err(error) => crate::beam_common::set_map_error(p, error),
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMapsPutFn = erts_maps_put;

/// Heap words required for a flatmap with `size` entries (`1..=32`): key tuple + flatmap object.
// Port of erts/emulator/beam/erl_map.h (MAP_HEADER_FLATMAP_SZ), OTP-29.1.1.
#[inline]
pub(crate) const fn flatmap_words(size: usize) -> usize {
    2 * size + 4
}

/// Build a flatmap directly in `flatmap_words(N)` reserved heap words (`1 <= N <= 32`).
// Port of erts/emulator/beam/erl_map.c:673 (erts_map_from_ks_and_vs), OTP-29.1.1.
pub(crate) fn bld_flatmap<const N: usize, H: arinsal_term::HeapAlloc + ?Sized>(
    builder: &mut arinsal_term::TermBuilder<'_, H>,
    mut pairs: [(Term, Term); N],
) -> Term {
    // Port of erts/emulator/beam/erl_map.h:185 (MAP_HEADER_FLATMAP), OTP-29.1.1.
    const MAP_HEADER_FLATMAP: u64 = 0x12c;
    debug_assert!((1..=32).contains(&N));
    pairs.sort_by(|a, b| arinsal_term::flat_key_cmp(a.0, b.0).cmp(&0));
    debug_assert!(
        pairs
            .windows(2)
            .all(|w| arinsal_term::flat_key_cmp(w[0].0, w[1].0) < 0)
    );
    let mut block = builder.reserve_boxed_words(flatmap_words(N), 0);
    block.write_header((N as u64) << 6);
    for (key, _) in pairs {
        block.write_term(key);
    }
    let key_tuple = block.term_at(0);
    block.write_header(MAP_HEADER_FLATMAP);
    block.write_header(N as u64);
    block.write_term(key_tuple);
    for (_, value) in pairs {
        block.write_term(value);
    }
    block.finish_at(N + 1)
}
