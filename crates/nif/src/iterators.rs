//! Port of erts/emulator/beam/erl_nif.c:3630-3850 (enif_map_iterator_*), OTP-29.1.1.
//!
//! The iterator points into the map: nothing is copied. A small map needs no memory of its own, a
//! hashmap the stack of its walk.
use crate::ErlNifEnv;
use crate::raw::deref_mut;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::raw::{HashMapIterator, MapRef};
use arinsal_term::{Term, hashmap_leaf_pair};
use std::hint::black_box;
use std::ptr::NonNull;

/// `ErlNifMapIterator` (erl_nif.h); "all fields all internal and may change".
#[repr(C)]
pub struct ErlNifMapIterator {
    map: Term,
    size: usize,
    idx: usize,
    u: MapIteratorState,
    spare: [usize; 2],
}

// A NIF library compiled against erl_nif.h reserves a term, two `ERL_NIF_UINT`, a union of two
// pointers and `void *__spare__[2]` for the iterator that `enif_map_iterator_create` writes.
const _: () = assert!(
    size_of::<ErlNifMapIterator>() == 7 * size_of::<usize>()
        && align_of::<ErlNifMapIterator>() == align_of::<usize>()
);

/// `ErlNifMapIterator.u`; `map` tells which one is in use.
#[repr(C)]
#[derive(Clone, Copy)]
union MapIteratorState {
    flat: FlatState,
    hash: HashState,
}

/// `u.flat`: the current key and value.
#[repr(C)]
#[derive(Clone, Copy)]
struct FlatState {
    ks: *const Term,
    vs: *const Term,
}

/// `u.hash`: the stack of the walk and the current leaf (`kv`, `THE_NON_VALUE` for `NULL`).
#[repr(C)]
#[derive(Clone, Copy)]
struct HashState {
    wstack: *mut HashMapIterator,
    kv: Term,
}

/// The uninitialized iterator a C caller declares on its stack before
/// `enif_map_iterator_create`.
impl Default for ErlNifMapIterator {
    fn default() -> Self {
        Self {
            map: Term::NIL,
            size: 0,
            idx: 0,
            u: MapIteratorState {
                flat: FlatState {
                    ks: std::ptr::null(),
                    vs: std::ptr::null(),
                },
            },
            spare: [0; 2],
        }
    }
}

impl ErlNifMapIterator {
    /// `u.flat` of an iterator over a flatmap.
    #[inline(always)]
    fn flat(&mut self) -> &mut FlatState {
        debug_assert!(!self.map.is_hashmap());
        // SAFETY: enif_map_iterator_create wrote `u.flat` for a flatmap.
        unsafe { &mut self.u.flat }
    }

    /// `u.hash` of an iterator over a hashmap.
    #[inline(always)]
    fn hash(&mut self) -> &mut HashState {
        debug_assert!(self.map.is_hashmap());
        // SAFETY: enif_map_iterator_create wrote `u.hash` for a hashmap.
        unsafe { &mut self.u.hash }
    }
}

impl HashState {
    /// `hashmap_iterator_init(&iter->u.hash.wstack->ws, map, reverse)`.
    fn init(&mut self, map: Term, reverse: bool) {
        deref_mut(self.wstack).init(map, reverse);
    }

    /// `kv = hashmap_iterator_next(&iter->u.hash.wstack->ws)`.
    fn next(&mut self) {
        self.kv = deref_mut(self.wstack)
            .next_leaf()
            .unwrap_or(Term::NON_VALUE);
    }

    /// `kv = hashmap_iterator_prev(&iter->u.hash.wstack->ws)`.
    fn prev(&mut self) {
        self.kv = deref_mut(self.wstack)
            .prev_leaf()
            .unwrap_or(Term::NON_VALUE);
    }
}

/// `ERL_NIF_MAP_ITERATOR_FIRST` (`ERL_NIF_MAP_ITERATOR_HEAD`).
pub const ERL_NIF_MAP_ITERATOR_FIRST: i32 = 1;
/// `ERL_NIF_MAP_ITERATOR_LAST` (`ERL_NIF_MAP_ITERATOR_TAIL`).
const ERL_NIF_MAP_ITERATOR_LAST: i32 = 2;

#[inline(never)]
pub extern "C" fn enif_map_iterator_create(
    _: *mut ErlNifEnv,
    map: Term,
    out: *mut ErlNifMapIterator,
    entry: i32,
) -> i32 {
    let last = match entry {
        ERL_NIF_MAP_ITERATOR_FIRST => false,
        ERL_NIF_MAP_ITERATOR_LAST => true,
        _ => return 0,
    };
    let Ok(size) = arinsal_maps::size(map) else {
        return 0;
    };
    let (idx, u) = if map.is_hashmap() {
        let bytes = size_of::<HashMapIterator>();
        let wstack = erts_alloc_fnf(ErtsAlcType::NIF, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::NIF, bytes))
            .cast::<HashMapIterator>()
            .as_ptr();
        // SAFETY: the new block has the size of the stack and is word aligned.
        unsafe { wstack.write(HashMapIterator::new()) };
        let mut hash = HashState {
            wstack,
            kv: Term::NON_VALUE,
        };
        hash.init(map, last);
        if last {
            hash.prev()
        } else {
            hash.next()
        };
        (if last { size } else { 1 }, MapIteratorState { hash })
    } else {
        // SAFETY: a map that is no hashmap is a flatmap; the environment keeps it alive and in
        // place for as long as the NIF may use the iterator.
        let (keys, values) = unsafe { MapRef::flatmap_val(map) }.terms();
        // An empty map is fine but leaves the iterator before its first pair.
        let offset = if last { size.wrapping_sub(1) } else { 0 };
        let flat = FlatState {
            ks: keys.as_ptr().wrapping_add(offset),
            vs: values.as_ptr().wrapping_add(offset),
        };
        (offset.wrapping_add(1), MapIteratorState { flat })
    };
    // SAFETY: the caller provides a full ErlNifMapIterator.
    unsafe {
        out.write(ErlNifMapIterator {
            map,
            size,
            idx,
            u,
            spare: [0; 2],
        });
    }
    1
}

#[inline(never)]
pub extern "C" fn enif_map_iterator_destroy(_: *mut ErlNifEnv, iter: *mut ErlNifMapIterator) {
    let iter = deref_mut(iter);
    if iter.map.is_hashmap() {
        let wstack = iter.hash().wstack;
        // SAFETY: create wrote the stack, and destroy ends its use (WSTACK_DESTROY).
        unsafe { wstack.drop_in_place() };
        erts_free(ErtsAlcType::NIF, NonNull::new(wstack).unwrap().cast());
    }
}

#[inline(never)]
pub extern "C" fn enif_map_iterator_is_head(
    _: *mut ErlNifEnv,
    iter: *mut ErlNifMapIterator,
) -> i32 {
    let iter = deref_mut(iter);
    i32::from(iter.size == 0 || iter.idx == 0)
}

#[inline(never)]
pub extern "C" fn enif_map_iterator_is_tail(
    _: *mut ErlNifEnv,
    iter: *mut ErlNifMapIterator,
) -> i32 {
    let iter = deref_mut(iter);
    i32::from(iter.size == 0 || iter.idx > iter.size)
}

#[inline(never)]
pub extern "C" fn enif_map_iterator_next(_: *mut ErlNifEnv, iter: *mut ErlNifMapIterator) -> i32 {
    let iter = deref_mut(iter);
    if iter.idx <= iter.size {
        if iter.map.is_hashmap() {
            let map = iter.map;
            let before_first = iter.idx < 1;
            let hash = iter.hash();
            if before_first {
                hash.init(map, false);
            }
            hash.next();
        } else {
            let flat = iter.flat();
            flat.ks = flat.ks.wrapping_add(1);
            flat.vs = flat.vs.wrapping_add(1);
        }
        iter.idx += 1;
    }
    i32::from(iter.idx <= iter.size)
}

#[inline(never)]
pub extern "C" fn enif_map_iterator_prev(_: *mut ErlNifEnv, iter: *mut ErlNifMapIterator) -> i32 {
    let iter = deref_mut(iter);
    if iter.idx > 0 {
        if iter.map.is_hashmap() {
            let map = iter.map;
            let after_last = iter.idx > iter.size;
            let hash = iter.hash();
            if after_last {
                hash.init(map, true);
            }
            hash.prev();
        } else {
            let flat = iter.flat();
            flat.ks = flat.ks.wrapping_sub(1);
            flat.vs = flat.vs.wrapping_sub(1);
        }
        iter.idx -= 1;
    }
    i32::from(iter.idx > 0)
}

#[inline(never)]
pub extern "C" fn enif_map_iterator_get_pair(
    _: *mut ErlNifEnv,
    iter: *mut ErlNifMapIterator,
    key: *mut Term,
    value: *mut Term,
) -> i32 {
    let iter = deref_mut(iter);
    if iter.idx == 0 || iter.idx > iter.size {
        return 0;
    }
    let (k, v) = if iter.map.is_hashmap() {
        hashmap_leaf_pair(iter.hash().kv).expect("a leaf at 1..=size")
    } else {
        let flat = iter.flat();
        // SAFETY: `idx` is in 1..=size, so both pointers are at a live element of the map.
        unsafe { (*flat.ks, *flat.vs) }
    };
    // SAFETY: the caller provides both results.
    unsafe {
        *key = k;
        *value = v;
    }
    1
}

pub(crate) fn retain_exports() {
    black_box(enif_map_iterator_create as *const ());
}

/// The exported C symbols of this file's `enif_*` functions, which dynamically loaded NIF
/// libraries resolve by name. Static NIFs call the Rust items above directly.
// Port of erts/emulator/beam/erl_nif.h (the `enif_*` API of a NIF library), OTP-29.1.1.
mod dyn_export {
    use super::*;
    #[unsafe(no_mangle)]
    extern "C" fn enif_map_iterator_create(
        a0: *mut ErlNifEnv,
        a1: Term,
        a2: *mut ErlNifMapIterator,
        a3: i32,
    ) -> i32 {
        super::enif_map_iterator_create(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_map_iterator_destroy(a0: *mut ErlNifEnv, a1: *mut ErlNifMapIterator) {
        super::enif_map_iterator_destroy(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_map_iterator_is_head(a0: *mut ErlNifEnv, a1: *mut ErlNifMapIterator) -> i32 {
        super::enif_map_iterator_is_head(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_map_iterator_is_tail(a0: *mut ErlNifEnv, a1: *mut ErlNifMapIterator) -> i32 {
        super::enif_map_iterator_is_tail(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_map_iterator_next(a0: *mut ErlNifEnv, a1: *mut ErlNifMapIterator) -> i32 {
        super::enif_map_iterator_next(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_map_iterator_prev(a0: *mut ErlNifEnv, a1: *mut ErlNifMapIterator) -> i32 {
        super::enif_map_iterator_prev(a0, a1)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_map_iterator_get_pair(
        a0: *mut ErlNifEnv,
        a1: *mut ErlNifMapIterator,
        a2: *mut Term,
        a3: *mut Term,
    ) -> i32 {
        super::enif_map_iterator_get_pair(a0, a1, a2, a3)
    }
}
