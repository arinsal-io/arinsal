//! Map runtime symbols called by BeamAsm generated code.
//!
//! Port of erts/emulator/beam/erl_map.c and erl_map.h (`MAP_HEADER_FLATMAP_SZ`,
//! `erts_map_from_ks_and_vs`), OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use arinsal_term::{Header, Term};

/// Returns a pointer to the value stored under `key` in `map`.
// Port of erts/emulator/beam/erl_map.c:186-217 (erts_maps_get), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_get(key: Term, map: Term) -> *const Term {
    arinsal_maps::checked_map(map)
        .ok()
        .and_then(|map| map.get_ptr(key))
        .map_or(std::ptr::null(), |value| value.as_ptr())
}

/// Looks up a key in a map, replacing it only when present.
// Port of erts/emulator/beam/erl_map.c:2036-2103 (erts_maps_update), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_update(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
    result: *mut Term,
) -> i32 {
    if let Ok((updated, _)) = maps_update(c_p, key, value, map) {
        crate::raw::beam_common_ffi::write_term(result, updated);
        1
    } else {
        0
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMapsUpdateFn = erts_maps_update;

// Port of erts/emulator/beam/erl_map.c:2036-2103 (erts_maps_update), OTP-29.1.1.
#[inline(always)]
pub(crate) fn maps_update(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
) -> arinsal_maps::MapResult<(Term, Option<bool>)> {
    let p = &mut crate::CP::bif_p(c_p);
    // HAlloc reserves from the young heap or a heap fragment.
    arinsal_maps::update_with_freshness(
        map,
        key,
        value,
        &mut crate::ProcessHeapHandle(p.heap_mut()),
    )
}

/// Inserts or replaces one key in a map.
// Port of erts/emulator/beam/erl_map.c:2105-2232 (erts_maps_put), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_maps_put(
    c_p: *mut ProcessHeader,
    key: Term,
    value: Term,
    map: Term,
) -> Term {
    maps_put(c_p, key, value, map)
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::ErtsMapsPutFn = erts_maps_put;

// Port of erts/emulator/beam/erl_map.c:2105-2232 (erts_maps_put), OTP-29.1.1.
#[inline(always)]
pub(crate) fn maps_put(c_p: *mut ProcessHeader, key: Term, value: Term, map: Term) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    // HAlloc: the young heap, else a heap fragment; erts_maps_put never fails to allocate.
    let mut heap = crate::ProcessHeapHandle(p.heap_mut());
    match arinsal_maps::put(map, key, value, &mut heap) {
        Ok(updated) => updated,
        Err(error) => crate::beam_common::set_map_error(p, error),
    }
}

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
    const MAP_HEADER_FLATMAP: Header = Header::make_map_header(0, 1, 0);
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
    block.write_header(MAP_HEADER_FLATMAP.bits());
    block.write_header(N as u64);
    block.write_term(key_tuple);
    for (_, value) in pairs {
        block.write_term(value);
    }
    block.finish_at(N + 1)
}
