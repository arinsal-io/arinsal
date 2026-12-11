//! The map BIFs of erl_map.c.
//!
//! Port of erts/emulator/beam/erl_map.c (maps_from_list_1, maps_from_keys_2, maps_keys_1,
//! maps_values_1 and their YCF helpers; erts_debug_map_info_1,
//! erts_internal_map_to_tuple_keys_1, erts_internal_term_type_1,
//! erts_internal_map_hashmap_children_1, erts_internal_map_next_3) and
//! erts/emulator/beam/utils.c (erts_ycf_trap_driver, erts_ycf_trap_driver_trap_helper),
//! OTP-29.1.1. Each BIF is `bif_table[].f` with `(c_p, reg, I)`. A call that runs out of
//! reductions keeps its walk in a magic binary, disables collection, and `BIF_TRAP`s to its
//! own export with the magic reference in X0 and the other arguments unchanged; the export
//! calls the same body, which recognises its state.

use crate::bif_traps::TrapContext;
use crate::natives::bif::{bif_badarg, bif_trap_export};
use arinsal_beamasm::ProcessHeader;
use arinsal_maps::{HashmapMergeContext, MAP_MERGE_LOOP_FACTOR, MapError};
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{
    ErtsCodePtr, HeapReservation, MAX_SMALL, MagicBin, MapNodeChildren, Term, TermBuilder,
    TermKind, WStack, atoms, hashmap_node_children,
};

#[path = "erl_map/raw.rs"]
mod raw;
use raw::MapBuildWalk;

static MAPS_MERGE_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();

/// Initialize the private map merge continuation export.
// Port of erts/emulator/beam/erl_map.c (hashmap_merge_trap_export initialization), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &MAPS_MERGE_TRAP_EXPORT,
        "maps",
        "merge_trap",
        1,
        crate::bif_table::bif!(maps_merge_trap_1),
    );
}

fn maps_merge_trap_export() -> &'static arinsal_term::ExportEntry {
    MAPS_MERGE_TRAP_EXPORT.get()
}

/// `sizeof(erts_ycf_trap_driver_state_holder)` on a 64-bit build: the magic binary's
/// `orig_size`.
// Port of erts/emulator/beam/utils.c (erts_ycf_trap_driver_state_holder), OTP-29.1.1.
const ERTS_YCF_TRAP_HOLDER_SIZE: usize = 24;

/// `iterations_per_red` of maps_from_list_1 and maps_from_keys_2.
const FROM_LIST_ITERATIONS_PER_RED: i64 = 40;
/// `iterations_per_red` of maps_keys_1 and maps_values_1.
const PROJECTION_ITERATIONS_PER_RED: i64 = 15;

/// The YCF trap state of `maps:from_list/1` and `maps:from_keys/2`.
type BuildState = TrapContext<Option<MapBuildWalk>>;
/// The YCF trap state of `maps:keys/1` and `maps:values/1`.
type ProjectionState = TrapContext<Option<MapProjectionWalk>>;

/// `maps:from_list/1`.
// Port of erts/emulator/beam/erl_map.c (maps_from_list_1), OTP-29.1.1.
pub(crate) extern "C" fn maps_from_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(maps_build(
        c_p,
        reg,
        i,
        crate::bif_table::BIF_MAPS_FROM_LIST_1,
        false,
    ))
}

/// `maps:from_keys/2`.
// Port of erts/emulator/beam/erl_map.c (maps_from_keys_2), OTP-29.1.1.
pub(crate) extern "C" fn maps_from_keys_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(maps_build(
        c_p,
        reg,
        i,
        crate::bif_table::BIF_MAPS_FROM_KEYS_2,
        true,
    ))
}

/// `maps:keys/1`.
// Port of erts/emulator/beam/erl_map.c (maps_keys_1), OTP-29.1.1.
pub(crate) extern "C" fn maps_keys_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(maps_projection(c_p, reg, i, true))
}

/// `maps:values/1`.
// Port of erts/emulator/beam/erl_map.c (maps_values_1), OTP-29.1.1.
pub(crate) extern "C" fn maps_values_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(maps_projection(c_p, reg, i, false))
}

/// `map_size/1`.
// Port of erts/emulator/beam/erl_map.c (map_size_1), OTP-29.1.1.
pub(crate) extern "C" fn map_size_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [map] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(match arinsal_maps::size(map) {
        // A map's size is far below the small integer limit.
        Ok(size) => Term::small(size as i64).map_or(0, crate::native_hooks::raw),
        Err(_) => bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, map),
    })
}

/// `map_get/2`.
// Port of erts/emulator/beam/erl_map.c (map_get_2), OTP-29.1.1.
pub(crate) extern "C" fn map_get_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key, map] = crate::bif_table::bif_args::<2>(reg);
    if map.is_flatmap() || map.is_hashmap() {
        if let Ok(Some(value)) = arinsal_maps::get(map, key) {
            return crate::native_hooks::from_raw(crate::native_hooks::raw(value));
        }
        return crate::native_hooks::from_raw(bif_error_fvalue(
            c_p,
            arinsal_term::exc::EXC_BADKEY,
            key,
        ));
    }
    crate::native_hooks::from_raw(bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, map))
}

/// `is_map_key/2`.
// Port of erts/emulator/beam/erl_map.c (is_map_key_2), OTP-29.1.1.
pub(crate) extern "C" fn is_map_key_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key, map] = crate::bif_table::bif_args::<2>(reg);
    if map.is_flatmap() || map.is_hashmap() {
        let found = matches!(arinsal_maps::get(map, key), Ok(Some(_)));
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(if found {
            atoms::TRUE
        } else {
            atoms::FALSE
        })));
    }
    crate::native_hooks::from_raw(bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, map))
}

/// `const long reds = iterations_per_red * ERTS_BIF_REDS_LEFT(p)`.
#[inline(always)]
fn ycf_reds(p: &crate::CP<'_>, iterations_per_red: i64) -> i64 {
    i64::from(p.heap().abi.fcalls) * iterations_per_red
}

/// `BUMP_REDS(p, (init_reds - nr_of_reductions) / iterations_per_red)`.
// Port of erts/emulator/beam/utils.c (erts_ycf_trap_driver) and bif.h (BUMP_REDS), OTP-29.1.1.
#[inline(always)]
fn ycf_bump_reds(p: &mut crate::CP<'_>, init: i64, left: i64, iterations_per_red: i64) {
    let used = ((init - left) / iterations_per_red).clamp(0, i64::from(i32::MAX)) as i32;
    crate::natives::bif::bump_reds(p, used);
}

/// `is_boxed(term)`: the primary tag test `is_internal_magic_ref` starts with.
#[inline(always)]
fn is_boxed(term: Term) -> bool {
    term.tagged_word() & 3 == 2
}

/// Resumable `maps:keys/1` and `maps:values/1` walk over a HAMT.
// Port of erts/emulator/beam/erl_map.c:2801-2878 (hashmap_keys, hashmap_values), OTP-29.1.1.
struct MapProjectionWalk {
    iter: arinsal_term::MapReverseIter,
    keys: bool,
    pending: Option<Term>,
    output: arinsal_maps::ConsCursor,
}

impl MapProjectionWalk {
    /// The flatmap helpers build a list without entering a YCF loop.
    // Port of erts/emulator/beam/erl_map.c:1207-1237 and :2262-2292, OTP-29.1.1.
    #[inline]
    fn start_flat(
        map: Term,
        keys: bool,
        heap: &mut ProcessHeapHandle<'_>,
    ) -> Result<Option<Term>, MapError> {
        let checked = arinsal_maps::checked_map(map)?;
        match checked.kind() {
            arinsal_maps::CheckedMapKind::Flatmap(flat) => {
                if flat.size() == 0 {
                    return Ok(Some(Term::NIL));
                }
                Ok(Some(arinsal_maps::flatmap_projection_list(
                    flat, keys, heap,
                )))
            }
            arinsal_maps::CheckedMapKind::Hashmap(_) => Ok(None),
        }
    }

    /// Reserve the full result and initialize a reversed HAMT iterator before yielding.
    // Port of erts/emulator/beam/erl_map.c:2825-2827 and :2869-2871, OTP-29.1.1.
    #[inline(never)]
    fn start_hashmap(
        map: Term,
        keys: bool,
        heap: &mut ProcessHeapHandle<'_>,
    ) -> Result<Self, MapError> {
        let checked = arinsal_maps::checked_map(map)?;
        let iter = arinsal_term::MapReverseIter::new(map).expect("checked hashmap");
        Ok(Self {
            iter,
            keys,
            pending: None,
            output: arinsal_maps::ConsCursor::halloc(heap, checked.size()),
        })
    }

    /// Run the YCF loop, retaining the condition's current leaf when its loop budget expires.
    fn step(&mut self, reds: &mut i64) -> bool {
        if let Some(item) = self.pending.take() {
            self.output.cons(item);
        }
        for (key, value) in self.iter.by_ref() {
            let item = if self.keys { key } else { value };
            *reds -= 1;
            if *reds <= 0 {
                self.pending = Some(item);
                return false;
            }
            self.output.cons(item);
        }
        true
    }

    /// Finish after the reverse iterator has exhausted every map entry.
    fn finish(self) -> Term {
        self.output.res()
    }
}

/// `BIF_ERROR(p, reason)` of a body below.
#[cold]
#[inline(never)]
fn map_error(c_p: *mut ProcessHeader, error: MapError) -> u64 {
    match error {
        MapError::Badmap(value) => bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, value),
        MapError::Badkey(value) => bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADKEY, value),
        MapError::Badarg(_) => bif_badarg(c_p),
    }
}

/// `erts_ycf_trap_driver_trap_helper`: `reg[0]` is the state, the rest are the BIF's own
/// arguments, and the trap goes to the BIF's export.
// Port of erts/emulator/beam/utils.c (erts_ycf_trap_driver_trap_helper), OTP-29.1.1.
#[cold]
#[inline(never)]
fn ycf_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
    bif_number: usize,
    arity: usize,
    state_mref: Term,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let mut args = crate::bif_table::bif_arg_vec(reg, arity);
    args[0] = state_mref;
    bif_trap_export(p, crate::bif_table::trap_export(bif_number), &args)
}

/// `erts_create_magic_binary(sizeof(erts_ycf_trap_driver_state_holder), …)` and
/// `erts_mk_magic_ref` of a new trap state.
// Port of erts/emulator/beam/utils.c (erts_ycf_trap_driver: the "We need to trap" arm),
// OTP-29.1.1.
fn create_state_mref<T: arinsal_term::MagicPayload>(
    p: &mut crate::CP<'_>,
    state: T,
    c_payload_size: usize,
) -> Term {
    let state: MagicBin = MagicBin::with_erts_payload_size_and_refn(
        state,
        c_payload_size,
        crate::unique::next_ref_words(),
    );
    let mut heap = ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).magic_ref(state)
}

/// `erts_ycf_trap_driver` over `maps_from_list_1_helper` / `maps_from_keys_2_helper`.
// Port of erts/emulator/beam/utils.c (erts_ycf_trap_driver) and erl_map.c
// (maps_from_keys_2_helper, maps_from_list_1_helper, hashmap_from_validated_list), OTP-29.1.1.
#[inline(always)]
fn maps_build(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
    bif_number: usize,
    from_keys: bool,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let arity = if from_keys { 2 } else { 1 };
    let (list, fill) = if from_keys {
        let [list, fill] = crate::bif_table::bif_args::<2>(reg);
        (list, fill)
    } else {
        (crate::bif_table::bif_args::<1>(reg)[0], Term::NIL)
    };
    let init = ycf_reds(p, FROM_LIST_ITERATIONS_PER_RED);
    let mut reds = init;
    // Continue a trapped call: the state is ours when its holder is a `BuildState`.
    let resumed = is_boxed(list).then(|| {
        list.with_magic_payload_mut::<BuildState, _>(|state| {
            // erts_set_gc_state(p, 1)
            p.set_gc_enabled(true);
            let guard = &mut state.0;
            let walk = guard.as_mut()?;
            let mut heap = ProcessHeapHandle(p.heap_mut());
            let mut random = || crate::erts_sched_local_random(0);
            let step = walk.step(&mut heap, &mut reds, &mut random);
            if !matches!(step, Ok(None)) {
                // The trap state is gone: ycf_continue returned without a new trap state.
                *guard = None;
            }
            Some(step)
        })
    });
    let step = match resumed.flatten() {
        Some(Some(step)) => {
            ycf_bump_reds(p, init, reds, FROM_LIST_ITERATIONS_PER_RED);
            match step {
                Ok(Some(value)) => return crate::native_hooks::raw(value),
                Ok(None) => {
                    p.set_gc_enabled(false);
                    return ycf_trap(c_p, reg, i, bif_number, arity, list);
                }
                Err(error) => return map_error(c_p, error),
            }
        }
        // A spent state (its holder has no trap state) starts a new call, as erts does.
        _ => {
            let mut walk = if from_keys {
                MapBuildWalk::from_keys(list, fill)
            } else {
                MapBuildWalk::from_list(list)
            };
            let step = {
                let mut heap = ProcessHeapHandle(p.heap_mut());
                let mut random = || crate::erts_sched_local_random(0);
                walk.step(&mut heap, &mut reds, &mut random)
            };
            (walk, step)
        }
    };
    let (walk, step) = step;
    ycf_bump_reds(p, init, reds, FROM_LIST_ITERATIONS_PER_RED);
    match step {
        Ok(Some(value)) => crate::native_hooks::raw(value),
        Ok(None) => build_first_trap(c_p, reg, i, p, bif_number, arity, walk),
        Err(error) => map_error(c_p, error),
    }
}

/// The first yield of a `maps:from_list/1` / `maps:from_keys/2` call: its state binary, then
/// `erts_set_gc_state(p, 0)` and the trap.
#[cold]
#[inline(never)]
fn build_first_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    bif_number: usize,
    arity: usize,
    walk: MapBuildWalk,
) -> u64 {
    let state_mref =
        create_state_mref::<BuildState>(p, TrapContext::new(Some(walk)), ERTS_YCF_TRAP_HOLDER_SIZE);
    p.set_gc_enabled(false);
    ycf_trap(c_p, reg, i, bif_number, arity, state_mref)
}

/// `erts_ycf_trap_driver` over `maps_keys_1_helper` / `maps_values_1_helper`.
// Port of erts/emulator/beam/utils.c (erts_ycf_trap_driver) and erl_map.c (maps_keys_1_helper,
// maps_values_1_helper, hashmap_keys, hashmap_values), OTP-29.1.1.
#[inline(always)]
fn maps_projection(c_p: *mut ProcessHeader, reg: *mut Term, i: ErtsCodePtr, keys: bool) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [map] = crate::bif_table::bif_args::<1>(reg);
    let init = ycf_reds(p, PROJECTION_ITERATIONS_PER_RED);
    // `is_internal_magic_ref(bif_args[0])` with the driver's destructor: continue a trapped
    // call before looking at the argument as a map.
    if is_boxed(map)
        && map.with_magic_payload_mut::<ProjectionState, _>(|state| state.0.is_some()) == Some(true)
    {
        return projection_resume(c_p, reg, i, p, keys, map, init);
    }
    // `erts_ycf_trap_driver` also runs and accounts for the flatmap helper's entry.
    let flat = {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        MapProjectionWalk::start_flat(map, keys, &mut heap)
    };
    match flat {
        Ok(Some(value)) => {
            ycf_bump_reds(p, init, init, PROJECTION_ITERATIONS_PER_RED);
            crate::native_hooks::raw(value)
        }
        Ok(None) => projection_hashmap(c_p, reg, i, p, keys, map, init),
        Err(error) => {
            ycf_bump_reds(p, init, init, PROJECTION_ITERATIONS_PER_RED);
            map_error(c_p, error)
        }
    }
}

/// The hashmap arm of a new `maps:keys/1` / `maps:values/1` call.
#[inline(never)]
fn projection_hashmap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    keys: bool,
    map: Term,
    init: i64,
) -> u64 {
    let bif_number = if keys {
        crate::bif_table::BIF_MAPS_KEYS_1
    } else {
        crate::bif_table::BIF_MAPS_VALUES_1
    };
    let mut reds = init;
    let started = {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        MapProjectionWalk::start_hashmap(map, keys, &mut heap)
    };
    let mut walk = match started {
        Ok(walk) => walk,
        Err(error) => {
            ycf_bump_reds(p, init, reds, PROJECTION_ITERATIONS_PER_RED);
            return map_error(c_p, error);
        }
    };
    let done = walk.step(&mut reds);
    ycf_bump_reds(p, init, reds, PROJECTION_ITERATIONS_PER_RED);
    if done {
        return crate::native_hooks::raw(walk.finish());
    }
    let state_mref = create_state_mref::<ProjectionState>(
        p,
        TrapContext::new(Some(walk)),
        ERTS_YCF_TRAP_HOLDER_SIZE,
    );
    p.set_gc_enabled(false);
    ycf_trap(c_p, reg, i, bif_number, 1, state_mref)
}

/// X0 is the trap state of a yielded call: the next slice of its walk.
// Port of erts/emulator/beam/utils.c (erts_ycf_trap_driver: "Continue a trapped call"),
// OTP-29.1.1.
#[cold]
#[inline(never)]
fn projection_resume(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    keys: bool,
    state_mref: Term,
    init: i64,
) -> u64 {
    let bif_number = if keys {
        crate::bif_table::BIF_MAPS_KEYS_1
    } else {
        crate::bif_table::BIF_MAPS_VALUES_1
    };
    let mut reds = init;
    // erts_set_gc_state(p, 1) precedes ycf_continue in erts_ycf_trap_driver.
    p.set_gc_enabled(true);
    let resumed = state_mref.with_magic_payload_mut::<ProjectionState, _>(|state| {
        let guard = &mut state.0;
        let walk = guard.as_mut()?;
        if walk.step(&mut reds) {
            guard.take().map(|walk| Some(walk.finish()))
        } else {
            Some(None)
        }
    });
    let Some(Some(result)) = resumed else {
        unreachable!("the caller checked the trap state");
    };
    ycf_bump_reds(p, init, reds, PROJECTION_ITERATIONS_PER_RED);
    match result {
        Some(value) => crate::native_hooks::raw(value),
        None => {
            p.set_gc_enabled(false);
            ycf_trap(c_p, reg, i, bif_number, 1, state_mref)
        }
    }
}

/// `sizeof(HashmapMergeContext)` on a 64-bit build: the magic binary's `orig_size`.
// Port of erts/emulator/beam/erl_map.c (HashmapMergeContext), OTP-29.1.1.
const ERTS_HASHMAP_MERGE_CONTEXT_SIZE: usize = size_of::<HashmapMergeContext>();
const _: () = assert!(ERTS_HASHMAP_MERGE_CONTEXT_SIZE == 56);

/// The trap state of `hashmap_merge`: the `HashmapMergeContext` of its magic binary.
type MergeState = TrapContext<HashmapMergeContext>;

/// `BIF_P->fvalue = value; BIF_ERROR(BIF_P, BADMAP | BADKEY)`: the BIF allocates nothing.
/// `handle_error` builds `{badmap, Value}` / `{badkey, Value}` (`expand_error_value`) after
/// `raise_exception_shared` has synced HTOP: a guard BIF (`map_get/2`, `map_size/1`,
/// `is_map_key/2`) runs under `emit_enter_runtime<Update::eReductions>`, where `c_p->htop`
/// is stale and a young-heap `HAlloc` would be overwritten.
// Port of erts/emulator/beam/erl_map.c (map_get_2, map_size_1, is_map_key_2, maps_get_2, ...:
// `BIF_P->fvalue = ...; BIF_ERROR(BIF_P, BADMAP/BADKEY)`), bif.h (BIF_ERROR) and
// beam_common.c (expand_error_value), OTP-29.1.1.
#[cold]
#[inline(never)]
fn bif_error_fvalue(c_p: *mut ProcessHeader, freason: u64, value: Term) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    p.heap_mut().abi.exc.freason = freason;
    p.heap_mut().abi.exc.fvalue = value.word();
    arinsal_term::THE_NON_VALUE
}

/// `maps:merge/2`.
// Port of erts/emulator/beam/erl_map.c (maps_merge_2, flatmap_merge, map_merge_mixed),
// OTP-29.1.1.
pub(crate) extern "C" fn maps_merge_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [map_a, map_b] = crate::bif_table::bif_args::<2>(reg);
    if map_a == map_b {
        // Merging upon itself always returns itself.
        if map_a.is_map() {
            return crate::native_hooks::from_raw(crate::native_hooks::raw(map_a));
        }
        return crate::native_hooks::from_raw(bif_error_fvalue(
            c_p,
            arinsal_term::exc::EXC_BADMAP,
            map_a,
        ));
    }
    if map_a.is_flatmap() {
        if map_b.is_flatmap() {
            let mut heap = ProcessHeapHandle(p.heap_mut());
            return crate::native_hooks::from_raw(crate::native_hooks::raw(
                arinsal_maps::flatmap_merge(map_a, map_b, &mut heap),
            ));
        }
        if map_b.is_hashmap_head() {
            // Will always become a tree.
            return crate::native_hooks::from_raw(map_merge_mixed(p, map_a, map_b, false));
        }
        return crate::native_hooks::from_raw(bif_error_fvalue(
            c_p,
            arinsal_term::exc::EXC_BADMAP,
            map_b,
        ));
    }
    if map_a.is_hashmap_head() {
        if map_b.is_hashmap_head() {
            return crate::native_hooks::from_raw(hashmap_merge(p, [map_a, map_b], false, None));
        }
        if map_b.is_flatmap() {
            return crate::native_hooks::from_raw(map_merge_mixed(p, map_b, map_a, true));
        }
        return crate::native_hooks::from_raw(bif_error_fvalue(
            c_p,
            arinsal_term::exc::EXC_BADMAP,
            map_b,
        ));
    }
    crate::native_hooks::from_raw(bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, map_a))
}

/// Convert the flatmap to a HAMT, then `hashmap_merge`.
// Port of erts/emulator/beam/erl_map.c (map_merge_mixed), OTP-29.1.1.
fn map_merge_mixed(p: &mut crate::CP<'_>, flat: Term, tree: Term, swap_args: bool) -> u64 {
    let converted = {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        arinsal_maps::map_merge_mixed_hashmap(flat, &mut heap)
    };
    match converted {
        None => crate::native_hooks::raw(tree),
        Some(res) => hashmap_merge(p, [res, tree], swap_args, None),
    }
}

/// `maps:merge_trap/1`, `hashmap_merge_trap_export`.
// Port of erts/emulator/beam/erl_map.c (maps_merge_trap_1), OTP-29.1.1.
pub(crate) extern "C" fn maps_merge_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [state_mref] = crate::bif_table::bif_args::<1>(reg);
    // `erts_magic_ref2bin(BIF_ARG_1)`: only `hashmap_merge` traps here, with its own state.
    crate::native_hooks::from_raw(
        state_mref
            .with_magic_payload_mut::<MergeState, _>(|state| {
                hashmap_merge(p, [Term::NIL; 2], false, Some(&mut state.0))
            })
            .unwrap_or_else(|| bif_badarg(c_p)),
    )
}

/// `hashmap_merge`: runs the merge for `MAP_MERGE_LOOP_FACTOR * ERTS_BIF_REDS_LEFT(p)` loop
/// steps, then returns the map (re-enabling collection after a trap) or `BIF_TRAP1`s to
/// `hashmap_merge_trap_export` with the context's magic reference.
// Port of erts/emulator/beam/erl_map.c (hashmap_merge: the ctx == NULL / resume_from_trap
// entries, `BUMP_REDS`, and the `trap:` label), OTP-29.1.1.
fn hashmap_merge(
    p: &mut crate::CP<'_>,
    maps: [Term; 2],
    swap_args: bool,
    context: Option<&mut HashmapMergeContext>,
) -> u64 {
    let mut local = HashmapMergeContext::default();
    let resumed = context.is_some();
    let ctx = context.unwrap_or(&mut local);
    let factor = MAP_MERGE_LOOP_FACTOR;
    let initial_reds = (p.heap().abi.fcalls.max(0) as isize).saturating_mul(factor);
    let mut reds = initial_reds;
    let merged = {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        arinsal_maps::hashmap_merge(maps, swap_args, ctx, &mut reds, &mut heap)
    };
    match merged {
        Some(value) => {
            if resumed {
                // erts_set_gc_state(p, 1)
                p.set_gc_enabled(true);
            }
            ycf_bump_reds(p, initial_reds as i64, reds as i64, factor as i64);
            crate::native_hooks::raw(value)
        }
        None => {
            let state_mref = if resumed {
                ctx.trap_bin
            } else {
                let created = create_state_mref::<MergeState>(
                    p,
                    TrapContext::new(local),
                    ERTS_HASHMAP_MERGE_CONTEXT_SIZE,
                );
                created
                    .with_magic_payload_mut::<MergeState, _>(|state| {
                        state.trap_bin = created;
                        p.set_gc_enabled(false);
                    })
                    .expect("hashmap_merge_ctx_destructor identifies this context");
                created
            };
            // BUMP_ALL_REDS(p); ERTS_BIF_PREP_TRAP1(..., ctx->trap_bin).
            crate::natives::bif::bump_all_reds(p);
            let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
            crate::natives::bif::erts_bif_prep_trap(
                p,
                reg,
                maps_merge_trap_export(),
                &[state_mref],
            );
            arinsal_term::THE_NON_VALUE
        }
    }
}

/// `maps:find/2`.
// Port of erts/emulator/beam/erl_map.c (maps_find_2), OTP-29.1.1.
pub(crate) extern "C" fn maps_find_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [key, map] = crate::bif_table::bif_args::<2>(reg);
    if !(map.is_flatmap() || map.is_hashmap()) {
        return crate::native_hooks::from_raw(bif_error_fvalue(
            c_p,
            arinsal_term::exc::EXC_BADMAP,
            map,
        ));
    }
    crate::native_hooks::from_raw(match arinsal_maps::get(map, key) {
        Ok(Some(value)) => {
            let mut heap = ProcessHeapHandle(p.heap_mut());
            crate::native_hooks::raw(
                TermBuilder::new(&mut heap).tuple2(Term::atom(atoms::OK), value),
            )
        }
        Ok(None) => crate::native_hooks::raw(Term::atom(atoms::ERROR)),
        Err(_) => bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, map),
    })
}

/// `maps:get/2`.
// Port of erts/emulator/beam/erl_map.c (maps_get_2), OTP-29.1.1.
pub(crate) extern "C" fn maps_get_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key, map] = crate::bif_table::bif_args::<2>(reg);
    if map.is_flatmap() || map.is_hashmap() {
        if let Ok(Some(value)) = arinsal_maps::get(map, key) {
            return crate::native_hooks::from_raw(crate::native_hooks::raw(value));
        }
        return crate::native_hooks::from_raw(bif_error_fvalue(
            c_p,
            arinsal_term::exc::EXC_BADKEY,
            key,
        ));
    }
    crate::native_hooks::from_raw(bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, map))
}

/// `maps:is_key/2`.
// Port of erts/emulator/beam/erl_map.c (maps_is_key_2), OTP-29.1.1.
pub(crate) extern "C" fn maps_is_key_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key, map] = crate::bif_table::bif_args::<2>(reg);
    if map.is_flatmap() || map.is_hashmap() {
        let found = matches!(arinsal_maps::get(map, key), Ok(Some(_)));
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(if found {
            atoms::TRUE
        } else {
            atoms::FALSE
        })));
    }
    crate::native_hooks::from_raw(bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, map))
}

/// The failure of a map operation as `BIF_ERROR` with the BIF's frame: `{badmap, Map}` or
/// `{badkey, Key}`.
// Port of erts/emulator/beam/erl_map.c (BIF_ERROR(BADMAP) / BIF_ERROR(BADKEY) of
// maps_put_3, maps_remove_2, maps_update_3, maps_take_2), OTP-29.1.1.
#[cold]
#[inline(never)]
fn map_failure(c_p: *mut ProcessHeader, error: arinsal_maps::MapError) -> u64 {
    use arinsal_maps::MapError;
    match error {
        MapError::Badmap(map) => bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, map),
        MapError::Badkey(key) => bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADKEY, key),
        _ => bif_badarg(c_p),
    }
}

/// `maps:put/3`.
// Port of erts/emulator/beam/erl_map.c (maps_put_3, erts_maps_put), OTP-29.1.1.
pub(crate) extern "C" fn maps_put_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [key, value, map] = crate::bif_table::bif_args::<3>(reg);
    let result = {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        arinsal_maps::put(map, key, value, &mut heap)
    };
    crate::native_hooks::from_raw(match result {
        Ok(res) => crate::native_hooks::raw(res),
        Err(error) => map_failure(c_p, error),
    })
}

/// `maps:update/3`.
// Port of erts/emulator/beam/erl_map.c (maps_update_3, erts_maps_update), OTP-29.1.1.
pub(crate) extern "C" fn maps_update_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [key, value, map] = crate::bif_table::bif_args::<3>(reg);
    if let Err(error) = arinsal_maps::checked_map(map) {
        return crate::native_hooks::from_raw(map_failure(c_p, error));
    }
    let mut result = 0;
    crate::native_hooks::from_raw(
        if crate::erl_map::erts_maps_update(c_p, key.word(), value.word(), map.word(), &mut result)
            != 0
        {
            result
        } else {
            map_failure(c_p, MapError::Badkey(key))
        },
    )
}

/// `maps:remove/2`.
// Port of erts/emulator/beam/erl_map.c (maps_remove_2, erts_maps_remove), OTP-29.1.1.
pub(crate) extern "C" fn maps_remove_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [key, map] = crate::bif_table::bif_args::<2>(reg);
    let result = {
        let mut heap = ProcessHeapHandle(p.heap_mut());
        arinsal_maps::remove(map, key, &mut heap)
    };
    crate::native_hooks::from_raw(match result {
        Ok(res) => crate::native_hooks::raw(res),
        Err(error) => map_failure(c_p, error),
    })
}

/// `maps:take/2`.
// Port of erts/emulator/beam/erl_map.c (maps_take_2), OTP-29.1.1.
pub(crate) extern "C" fn maps_take_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [key, map] = crate::bif_table::bif_args::<2>(reg);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let taken = arinsal_maps::take(map, key, &mut heap);
    let result = taken.map(|taken| {
        let mut builder = TermBuilder::new(&mut heap);
        taken.map(|(value, rest)| builder.tuple2(value, rest))
    });
    crate::native_hooks::from_raw(match result {
        Ok(Some(res)) => crate::native_hooks::raw(res),
        Ok(None) => crate::native_hooks::raw(Term::atom(atoms::ERROR)),
        Err(error) => map_failure(c_p, error),
    })
}

/// `erts_debug:map_info/1`.
// Port of erts/emulator/beam/erl_map.c (erts_debug_map_info_1, hashmap_info), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_map_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [node] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(if node.is_hashmap() {
        crate::native_hooks::raw(hashmap_info(p, node))
    } else if node.is_flatmap() {
        bif_badarg(c_p)
    } else {
        bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, node)
    })
}

/// Port of erts/emulator/beam/erl_map.c:3464 (hashmap_info), OTP-29.1.1.
fn hashmap_info(p: &mut crate::CP<'_>, node: Term) -> Term {
    // Port of erts/emulator/beam/erl_map.h:220 (`HAMT_MAX_LEVEL` on a 64-bit `erts_ihash_t`).
    const HAMT_MAX_LEVEL: usize = 16;
    // `_HEADER_MAP_SUBTAG_MASK`: two HAMT-type bits plus the map subtag.
    const HEADER_MAP_SUBTAG_MASK: u64 = 0xff;
    const HAMT_SUBTAG_NODE_BITMAP: u64 = (1 << 6) | 0x2c;
    const HAMT_SUBTAG_HEAD_ARRAY: u64 = (2 << 6) | 0x2c;
    const HAMT_SUBTAG_HEAD_BITMAP: u64 = (3 << 6) | 0x2c;
    let depth = crate::atom_cache::put("depth");
    let leafs = crate::atom_cache::put("leafs");
    let bitmaps = crate::atom_cache::put("bitmaps");
    let arrays = crate::atom_cache::put("arrays");
    let collisions = crate::atom_cache::put("collisions");
    let mut leaf_usage = [0usize; HAMT_MAX_LEVEL + 2];
    let mut bitmap_usage = [0usize; 16];
    let mut collision_usage = [0usize; 16];
    let mut nleaf = 0usize;
    let mut nbitmap = 0usize;
    let mut narray = 0usize;
    let mut ncollision = 0usize;
    let mut max_depth = 0usize;
    // DECLARE_ESTACK holds sixteen words, two per pending node.
    let mut stack = WStack::<(usize, Term), 8>::new();
    stack.push((0, node));
    while let Some((clvl, node)) = stack.pop() {
        if node.classify() == TermKind::List {
            nleaf += 1;
            leaf_usage[clvl] += 1;
            continue;
        }
        let Some(hdr) = node.header() else {
            debug_assert!(
                false,
                "hashmap_info boxed node (erts ASSERT(is_header) then walks ptr[sz+1])"
            );
            std::process::abort();
        };
        let children = MapNodeChildren::new(node);
        debug_assert!(
            children.is_some(),
            "hashmap_info boxed node (erts ASSERT(is_header) then walks ptr[sz+1])"
        );
        let Some(children) = children else {
            std::process::abort();
        };
        let sz = match hdr & HEADER_MAP_SUBTAG_MASK {
            HAMT_SUBTAG_NODE_BITMAP => {
                nbitmap += 1;
                let sz = ((hdr >> 16) & 0xffff).count_ones() as usize;
                debug_assert!(sz < 17);
                sz
            }
            HAMT_SUBTAG_HEAD_BITMAP => {
                nbitmap += 1;
                ((hdr >> 16) & 0xffff).count_ones() as usize
            }
            HAMT_SUBTAG_HEAD_ARRAY => {
                narray += 1;
                16
            }
            _ => {
                // ERTS_ASSERT(is_arity_value(hdr)): always on.
                assert_eq!(hdr & 63, 0, "hashmap_info collision node");
                debug_assert_eq!(clvl, HAMT_MAX_LEVEL);
                ncollision += 1;
                let sz = (hdr >> 6) as usize;
                debug_assert!(sz >= 2);
                sz
            }
        };
        debug_assert!(sz >= 1);
        match hdr & HEADER_MAP_SUBTAG_MASK {
            HAMT_SUBTAG_NODE_BITMAP | HAMT_SUBTAG_HEAD_BITMAP => {
                bitmap_usage[sz - 1] += 1;
            }
            _ if hdr & 63 == 0 => collision_usage[sz.min(16) - 1] += 1,
            _ => {}
        }
        let clvl = clvl + 1;
        debug_assert!(clvl <= HAMT_MAX_LEVEL + 1);
        if max_depth < clvl {
            max_depth = clvl;
        }
        // erts `while (sz--) { ESTACK_PUSH(clvl); ESTACK_PUSH(ptr[sz+1]); }`: last child first.
        for child in children {
            stack.push((clvl, child));
        }
    }
    let entries = [
        (leafs, nleaf, leaf_usage.as_slice()),
        (bitmaps, nbitmap, bitmap_usage.as_slice()),
        (collisions, ncollision, collision_usage.as_slice()),
    ];
    // hashmap_bld_tuple_uint sizes the tuple and two words per boxed Uint.
    let histogram_words: usize = entries
        .iter()
        .map(|(_, _, counts)| {
            1 + counts.len() + 2 * counts.iter().filter(|&&n| n > MAX_SMALL as usize).count()
        })
        .sum();
    let mut region = HeapReservation::new(p.heap_mut(), 2 + 3 + 4 * (2 + 4) + histogram_words);
    let mut builder = TermBuilder::new(&mut region);
    let mut result = Term::NIL;
    for (name, count, counts) in entries {
        let mut terms = [Term::NIL; HAMT_MAX_LEVEL + 2];
        for (term, &n) in terms.iter_mut().zip(counts) {
            *term = builder.int_from_u64(n as u64);
        }
        let info = builder.tuple(&terms[..counts.len()]);
        let item = builder.tuple3(name, Term::make_small(count as i64), info);
        result = builder.cons(item, result);
    }
    let arrays_item = builder.tuple3(arrays, Term::make_small(narray as i64), Term::NIL);
    result = builder.cons(arrays_item, result);
    let depth_item = builder.tuple2(depth, Term::make_small(max_depth as i64));
    builder.cons(depth_item, result)
}

/// `erts_internal:map_to_tuple_keys/1`.
// Port of erts/emulator/beam/erl_map.c (erts_internal_map_to_tuple_keys_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_map_to_tuple_keys_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [value] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(if value.is_flatmap() {
        match value.flatmap_keys_tuple() {
            Some(keys) => crate::native_hooks::raw(keys),
            None => bif_badarg(c_p),
        }
    } else if value.is_hashmap() {
        bif_badarg(c_p)
    } else {
        bif_error_fvalue(c_p, arinsal_term::exc::EXC_BADMAP, value)
    })
}

/// `erts_internal:term_type/1`.
// Port of erts/emulator/beam/erl_map.c (erts_internal_term_type_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_term_type_1(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [value] = crate::bif_table::bif_args::<1>(reg);
    crate::native_hooks::from_raw(crate::native_hooks::raw(term_type(value)))
}

fn term_type(value: Term) -> Term {
    let name = match value.classify() {
        TermKind::Number => match value.header().map(|header| header & 63) {
            Some(0x18) => "hfloat",
            Some(0x08 | 0x0c) => "bignum",
            _ => "fixnum",
        },
        TermKind::Atom => "atom",
        TermKind::Ref => match value.header().map(|header| header & 63) {
            Some(0x10) => "reference",
            _ => "external_reference",
        },
        TermKind::Fun => {
            if value.header().is_some_and(|header| (header >> 24) & 1 != 0) {
                "export"
            } else {
                "fun"
            }
        }
        TermKind::Port => {
            if value.header().is_some() {
                "external_port"
            } else {
                "port"
            }
        }
        TermKind::Pid => {
            if value.header().is_some() {
                "external_pid"
            } else {
                "pid"
            }
        }
        TermKind::Tuple => "tuple",
        TermKind::Record => "tuple",
        TermKind::Map => match value.header().map(|header| (header >> 6) & 3) {
            Some(0) => "flatmap",
            Some(1) => "hashmap_node",
            Some(2 | 3) => "hashmap",
            _ => "hashmap",
        },
        TermKind::Nil => "nil",
        TermKind::List => "list",
        TermKind::Bitstring => match value.header().map(|header| header & 63) {
            Some(0x20) => "heap_binary",
            Some(0x24) => "sub_binary",
            _ => "refc_binary",
        },
        TermKind::BinRef => "refc_binary",
        TermKind::Catch => "catch",
        TermKind::Invalid => "invalid",
    };
    crate::atom_cache::put(name)
}

/// `erts_internal:map_hashmap_children/1`.
// Port of erts/emulator/beam/erl_map.c (erts_internal_map_hashmap_children_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_map_hashmap_children_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [value] = crate::bif_table::bif_args::<1>(reg);
    if value.classify() != TermKind::Map {
        return crate::native_hooks::from_raw(bif_error_fvalue(
            c_p,
            arinsal_term::exc::EXC_BADMAP,
            value,
        ));
    }
    let Some(children) = hashmap_node_children(value) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let mut builder = TermBuilder::new(&mut heap);
    let mut result = Term::NIL;
    for child in children {
        result = builder.cons(child, result);
    }
    crate::native_hooks::from_raw(crate::native_hooks::raw(result))
}

/// `erts_internal:map_next/3`.
// Port of erts/emulator/beam/erl_map.c (erts_internal_map_next_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_map_next_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<3>(reg);
    let mut fcalls = p.heap().abi.fcalls;
    crate::native_hooks::from_raw(
        match arinsal_maps::erts_internal_map_next_3(p.heap_mut(), &mut fcalls, args) {
            Some(value) => {
                p.heap_mut().abi.fcalls = fcalls;
                crate::native_hooks::raw(value)
            }
            None => bif_badarg(c_p),
        },
    )
}

arinsal_term::magic_payload!(
    BuildState => maps_from_keys_destructor,
    ProjectionState => maps_projection_destructor,
    MergeState => hashmap_merge_ctx_destructor,
);
