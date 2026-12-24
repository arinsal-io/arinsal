//! The `erts_debug:get_internal_state/1` selectors of the optimizing tier: its counters, image
//! replay, region statistics and install requests. Beyond erts: erts has no such tier.
//!
//! The lists are built with the `erts_bld_*` builders as erl_bif_info.c
//! (erts_debug_get_internal_state_1) does, OTP-29.1.1.

use super::uint_words;
use crate::natives::bif::erts_bif_prep_error;
use arinsal_term::exc::EXC_BADARG;
use arinsal_term::{HeapReservation, Term, TermBuilder, atoms};

/// Beyond erts: `erts_debug:get_internal_state(tier2)`, the optimizing tier's counters:
/// `[{sampled, N}, ..., {compiled, N}, {installed, N}, {unlinks, [{Cause, N}]}]`.
/// Uses the `erts_bld_*` counter builders from erl_bif_info.c.
pub(super) fn tier2_internal_state(p: &mut crate::CP<'_>) -> Term {
    use arinsal_tier2_rt::UNLINK_CAUSES;
    let c = crate::beamasm_integration::tier2::erts_tier2().counters();
    let scalars = [
        ("sampled", c.sampled),
        ("hot", c.hot),
        ("images", c.images),
        ("image_bytes", c.image_bytes),
        ("compile_pending", c.compile_pending),
        ("compiled", c.compiled),
        ("excluded", c.excluded),
        ("installed", c.installed),
    ];
    let lists: [(&str, &[&str], &[u64]); 1] = [("unlinks", &UNLINK_CAUSES, &c.unlinks)];
    // A `{Name, N}` cell costs a cons, a 2-tuple and the integer.
    let cell = |n: u64| 2 + 3 + uint_words(n);
    let sz = scalars.iter().map(|&(_, n)| cell(n)).sum::<usize>()
        + lists
            .iter()
            .map(|(_, _, values)| 2 + 3 + values.iter().map(|&n| cell(n)).sum::<usize>())
            .sum::<usize>();
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for &(name, names, values) in lists.iter().rev() {
        let mut items = Term::NIL;
        for (&item, &n) in names.iter().zip(values).rev() {
            let n = builder.int_from_u64(n);
            let cell = builder.tuple2(crate::atom_cache::put(item), n);
            items = builder.cons(cell, items);
        }
        let cell = builder.tuple2(crate::atom_cache::put(name), items);
        res = builder.cons(cell, res);
    }
    for &(name, n) in scalars.iter().rev() {
        let n = builder.int_from_u64(n);
        let cell = builder.tuple2(crate::atom_cache::put(name), n);
        res = builder.cons(cell, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

/// Beyond erts: `erts_debug:get_internal_state({tier2_image, Module})`, the function-image
/// replay of the current instance of `Module` compared with its installed code:
/// `{Functions, Instructions, ReplayNanoseconds}`, `none` without a current instance that
/// kept an image source, or `{mismatch, Text}`.
pub(super) fn tier2_image_state(p: &mut crate::CP<'_>, module: arinsal_term::Atom) -> Term {
    match crate::beamasm_integration::tier2::erts_tier2_check_image(module) {
        Ok((functions, ops, nanos)) => {
            let (functions, ops) = (functions as u64, ops as u64);
            let sz = 4 + uint_words(functions) + uint_words(ops) + uint_words(nanos);
            let mut hp = HeapReservation::new(p.heap_mut(), sz);
            let mut builder = TermBuilder::new(&mut hp);
            let functions = builder.int_from_u64(functions);
            let ops = builder.int_from_u64(ops);
            let nanos = builder.int_from_u64(nanos);
            let res = builder.tuple3(functions, ops, nanos);
            debug_assert_eq!(hp.cursor(), hp.limit());
            res
        }
        Err(None) => Term::atom(atoms::NONE),
        Err(Some(text)) => {
            let mut hp = HeapReservation::new(p.heap_mut(), 3 + 2 * text.len());
            let mut builder = TermBuilder::new(&mut hp);
            let mut list = Term::NIL;
            for byte in text.bytes().rev() {
                list = builder.cons(Term::make_small(i64::from(byte)), list);
            }
            let res = builder.tuple2(crate::atom_cache::put("mismatch"), list);
            debug_assert_eq!(hp.cursor(), hp.limit());
            res
        }
    }
}

/// Beyond erts: `erts_debug:get_internal_state(tier2_regions)`, live region memory, table
/// stats, IR-skip counts and unlink counters by cause:
/// `{Allocations, Bytes, TableLen, RetiredLen, [{Reason, Count}, ...],
/// [{purge, N}, {breakpoint, N}, {nif, N}, {exit_storm, N}]}`.
pub(super) fn tier2_regions_state(p: &mut crate::CP<'_>) -> Term {
    use arinsal_tier2_rt::{SKIP_REASONS, UNLINK_CAUSES};
    let (allocs, bytes, table_len, retired_len, skips) =
        crate::beamasm_integration::tier2::erts_tier2_region_stats();
    let unlinks = crate::beamasm_integration::tier2::erts_tier2()
        .counters()
        .unlinks;
    let (table_len, retired_len) = (table_len as u64, retired_len as u64);
    let cell = |n: u64| 2 + 3 + uint_words(n);
    let sz = 7
        + uint_words(allocs)
        + uint_words(bytes)
        + uint_words(table_len)
        + uint_words(retired_len)
        + skips.iter().map(|&n| cell(n)).sum::<usize>()
        + unlinks.iter().map(|&n| cell(n)).sum::<usize>();
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut builder = TermBuilder::new(&mut hp);
    let a = builder.int_from_u64(allocs);
    let b = builder.int_from_u64(bytes);
    let t = builder.int_from_u64(table_len);
    let r = builder.int_from_u64(retired_len);
    let mut skip_list = Term::NIL;
    for (name, &count) in SKIP_REASONS.iter().zip(skips.iter()).rev() {
        let count_term = builder.int_from_u64(count);
        let pair = builder.tuple2(crate::atom_cache::put(name), count_term);
        skip_list = builder.cons(pair, skip_list);
    }
    let mut unlink_list = Term::NIL;
    for (&name, &n) in UNLINK_CAUSES.iter().zip(&unlinks).rev() {
        let n = builder.int_from_u64(n);
        let pair = builder.tuple2(crate::atom_cache::put(name), n);
        unlink_list = builder.cons(pair, unlink_list);
    }
    let res = builder.tuple(&[a, b, t, r, skip_list, unlink_list]);
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

/// Beyond erts: `erts_debug:get_internal_state({tier2_install, M, F, A})`: `M:F/A` becomes hot
/// now and its compile is queued for the compiler thread, which installs its region if the
/// install rule admits it (`erts_tier2_request_mfa`): `true`, or `false` when nothing was
/// queued. `tier2_idle` waits for the install.
pub(super) fn tier2_install_state(
    p: &mut crate::CP<'_>,
    module: arinsal_term::Atom,
    function: arinsal_term::Atom,
    arity_term: Term,
) -> Term {
    let Some(arity) =
        arinsal_arith::big::term_to_uint(arity_term).and_then(|v| usize::try_from(v).ok())
    else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let queued = crate::beamasm_integration::tier2::erts_tier2_request_mfa(module, function, arity);
    Term::atom(if queued { atoms::TRUE } else { atoms::FALSE })
}

/// Beyond erts: `erts_debug:get_internal_state({tier2_installed, M, F, A})`, checks both the
/// region table and the function's `ERTS_ASM_BP_FLAG_TIER2`.
pub(super) fn tier2_installed_state(
    p: &mut crate::CP<'_>,
    module: arinsal_term::Atom,
    function: arinsal_term::Atom,
    arity_term: Term,
) -> Term {
    let Some(arity) =
        arinsal_arith::big::term_to_uint(arity_term).and_then(|v| usize::try_from(v).ok())
    else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    match crate::beamasm_integration::tier2::erts_tier2_is_installed_mfa(module, function, arity) {
        Some(true) => Term::atom(atoms::TRUE),
        Some(false) => Term::atom(atoms::FALSE),
        None => Term::atom(atoms::NONE),
    }
}
