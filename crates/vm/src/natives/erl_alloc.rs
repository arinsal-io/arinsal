//! The allocator information terms of erl_alloc.c.
//!
//! Port of erts/emulator/beam/erl_alloc.c (erts_alloc_util_allocators, erts_allocator_options,
//! erts_allocated_areas, erts_memory, erts_alloc_set_dyn_param), OTP-29.1.1. The `erlang:alloc_info/1` reply protocol
//! (`erts_request_alloc_info`, `reply_alloc_info`) is the `alloc_info` child module.

use crate::process::Message;
use crate::utils::{
    bld_char_list, bld_kv_cons, bld_tuple, cons_list, non_neg, sint_words, tuple, uint_words,
};
use arinsal_term::{HeapAlloc, HeapReservation, Term, TermBuilder, global_atoms};

#[path = "alloc_atoms.rs"]
mod alloc_atoms;
#[path = "alloc_info.rs"]
pub(crate) mod alloc_info;

/// `erlang:system_flag(erts_alloc, {Alloc, Param, Value})`.
// Port of erts/emulator/beam/erl_alloc.c:3445 (`erts_alloc_set_dyn_param`), OTP-29.1.1.
pub(crate) fn erts_alloc_set_dyn_param(p: &mut crate::CP<'_>, value: Term) -> Term {
    if arinsal_term::erl_term::tuple_arity(value) != Some(3) {
        return crate::natives::bif::erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    }
    let [allocator, parameter, integer] =
        [0, 1, 2].map(|ix| arinsal_term::erl_term::tuple_element(value, ix).expect("arity 3"));
    if allocator.as_atom().is_none()
        || parameter.as_atom().is_none()
        || !matches!(
            arinsal_term::erl_term::tag_val_def(integer),
            arinsal_term::erl_term::TagValDef::Small | arinsal_term::erl_term::TagValDef::Big
        )
    {
        return crate::natives::bif::erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    }
    // `erts_alc_a2ad[ERTS_ALC_A_MIN..=ERTS_ALC_A_MAX]`, matched with `erts_is_atom_str`.
    const ALLOCATORS: &[&str] = &[
        "sys_alloc",
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
        "test_alloc",
    ];
    let Some(&allocator) = ALLOCATORS
        .iter()
        .find(|name| arinsal_term::erts_is_atom_utf8_bytes(name.as_bytes(), allocator))
    else {
        return crate::natives::bif::erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    let enabled = arinsal_alloc::typed::allocator_info_entry(allocator)
        .is_some_and(|info| info.enabled != 0 && info.alloc_util != 0);
    if !enabled {
        return Term::atom(arinsal_term::atoms::NOTSUP);
    }
    if parameter != Term::atom(arinsal_term::atoms::SBCT) {
        return Term::atom(arinsal_term::atoms::NOTSUP);
    }
    let Some(amount) = arinsal_arith::big::term_to_uint(integer) else {
        return crate::natives::bif::erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    let accepted = usize::try_from(amount)
        .ok()
        .and_then(|amount| arinsal_alloc::typed::try_set_dyn_sbct(allocator, amount));
    if accepted != Some(true) {
        return Term::atom(arinsal_term::atoms::NOTSUP);
    }
    Term::atom(arinsal_term::atoms::OK)
}

// Port of erts/emulator/beam/erl_alloc.c:2805 (erts_alloc_util_allocators), OTP-29.1.1.
pub(crate) fn erts_alloc_util_allocators(p: &mut crate::CP<'_>) -> Term {
    // Names are interned from the highest allocator down, as erl_alloc.c does.
    alloc_atoms::note_alloc_util_allocator_names();
    const NAMES: &[&str] = &[
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
    ];
    let mut hp = HeapReservation::new(p.heap_mut(), 2 * NAMES.len());
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for name in NAMES.iter().rev() {
        res = builder.cons(crate::atom_cache::put(name), res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_alloc.c:2903 (erts_allocator_options),
// erts/emulator/beam/erl_alloc_util.c (erts_alcu_info_options, erts_alcu_au_info_options),
// erts/emulator/sys/common/erl_mseg.c (erts_mseg_info_options) and
// erts/emulator/sys/common/erl_mmap.c (erts_mmap_info_options), OTP-29.1.1.
pub(crate) fn erts_allocator_options(p: &mut crate::CP<'_>) -> Term {
    use alloc_info::Bld;
    alloc_atoms::note_allocator_catalog();
    // Port of erl_alloc_util.c (erts_alcu_au_info_options), OTP-29.1.1: the values
    // erts_alcu_init stored.
    let alcu = arinsal_alloc::alloc_util::erts_alcu_au_info_options();
    let lock_memory = if arinsal_alloc::typed::lock_all_physical_memory() {
        "all"
    } else {
        "no"
    };
    let stat = arinsal_alloc::sys_alloc_stat();
    let mmap_opts =
        arinsal_alloc::mmap::erts_mmap_info_options(&arinsal_alloc::mmap::ERTS_DFLT_MMAPPER);
    // erts_allctrs_info[a].enabled, then erts_alcu_info_options of the instance a reports.
    let allocators = arinsal_alloc::ALLOCATOR_NAMES
        .iter()
        .map(|&name| (name, arinsal_alloc::typed::erts_alcu_info_options(name)))
        .collect::<Vec<_>>();
    let use_mseg = allocators.iter().any(|(_, opts)| opts.is_some());
    // Port of erl_mseg.c (erts_mseg_info_options), OTP-29.1.1.
    let mseg = use_mseg.then(|| arinsal_alloc::mseg::erts_mseg_info_options(0));

    // Port of erts/emulator/beam/erl_alloc.c:3010-3027 (`features`), OTP-29.1.1.
    let mut names = Vec::with_capacity(allocators.len() + 4);
    if arinsal_alloc::typed::allocator_is_enabled("sys_alloc") {
        names.push("sys_alloc");
    }
    for (name, opts) in &allocators {
        if opts.is_some() {
            names.push(*name);
        }
    }
    if use_mseg {
        names.push("mseg_alloc");
    }
    names.push("sys_aligned_alloc");
    names.push("literal_mmap");
    let glibc_version = allocator_glibc_version();

    // Pass 1: exact heap size, as erts_allocator_options does with szp.
    let mut hsz = 5; // outer 4-tuple
    if let Some((major, minor)) = glibc_version {
        hsz += 4 + sint_words(major) + sint_words(minor);
    }
    hsz += 2 * names.len(); // features list
    // settings: sys_alloc, the alloc_util allocators, [mseg_alloc], alloc_util, erts_mmap,
    // lock_physical_memory
    hsz += 5 * (4 + usize::from(use_mseg) + allocators.len());
    {
        use alloc_info::Bld;
        let mut b = Bld::<dyn HeapAlloc>::Sz(&mut hsz);
        alloc_info::sys_alloc_info_options(&mut b, &stat);
        for (_, opts) in &allocators {
            alloc_info::info_options(opts.as_ref(), None, Some(&mut b));
        }
        if let Some(cfg) = &mseg {
            alloc_info::erts_mseg_info_options(cfg, "option ", None, Some(&mut b));
        }
        alloc_info::erts_alcu_au_info_options(&alcu, None, Some(&mut b));
        alloc_info::erts_mmap_info_options(&mmap_opts, "option ", None, Some(&mut b));
    }

    // Pass 2: single HAlloc and direct build.
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);

    let mut settings = Term::NIL;
    settings = bld_kv_cons(
        &mut builder,
        crate::atom_cache::put("lock_physical_memory"),
        crate::atom_cache::put(lock_memory),
        settings,
    );
    let mmap_term = alloc_info::erts_mmap_info_options(
        &mmap_opts,
        "option ",
        None,
        Some(&mut Bld::Hp(&mut builder)),
    );
    settings = bld_kv_cons(
        &mut builder,
        crate::atom_cache::put("erts_mmap"),
        mmap_term,
        settings,
    );
    let au_term =
        alloc_info::erts_alcu_au_info_options(&alcu, None, Some(&mut Bld::Hp(&mut builder)));
    settings = bld_kv_cons(
        &mut builder,
        crate::atom_cache::put("alloc_util"),
        au_term,
        settings,
    );
    if let Some(cfg) = &mseg {
        let list = alloc_info::erts_mseg_info_options(
            cfg,
            "option ",
            None,
            Some(&mut Bld::Hp(&mut builder)),
        );
        settings = bld_kv_cons(
            &mut builder,
            crate::atom_cache::put("mseg_alloc"),
            list,
            settings,
        );
    }
    for (name, opts) in allocators.iter().rev() {
        let opts = alloc_info::info_options(opts.as_ref(), None, Some(&mut Bld::Hp(&mut builder)));
        settings = bld_kv_cons(&mut builder, crate::atom_cache::put(name), opts, settings);
    }
    let sys_term = alloc_info::sys_alloc_info_options(&mut Bld::Hp(&mut builder), &stat);
    settings = bld_kv_cons(
        &mut builder,
        crate::atom_cache::put("sys_alloc"),
        sys_term,
        settings,
    );

    let mut features = Term::NIL;
    for name in names.iter().rev() {
        features = builder.cons(crate::atom_cache::put(name), features);
    }

    let (malloc, malloc_version) = match glibc_version {
        Some((major, minor)) => {
            let minor_term = builder.int_from_i64(minor);
            let tail = builder.cons(minor_term, Term::NIL);
            let major_term = builder.int_from_i64(major);
            let version = builder.cons(major_term, tail);
            (crate::atom_cache::put("glibc"), version)
        }
        None => (Term::atom(arinsal_term::atoms::UNDEFINED), Term::NIL),
    };

    let res = builder.tuple4(malloc, malloc_version, features, settings);
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

/// First two elements of `erts_allocator_options`: `{glibc, [major, minor]}` when the C
/// headers define `__GLIBC__`, otherwise `{undefined, []}`.
// Port of erts/emulator/beam/erl_alloc.c:3029-3054, OTP-29.1.1.
fn allocator_glibc_version() -> Option<(i64, i64)> {
    let major = option_env!("ARINSAL_GLIBC_MAJOR")?.parse::<i64>().ok()?;
    let minor = option_env!("ARINSAL_GLIBC_MINOR")?.parse::<i64>().ok()?;
    Some((major, minor))
}

/// The `aa_values` of `erts_allocated_areas`: name, value count (`arity - 1`) and values.
// Port of erts/emulator/beam/erl_alloc.c:2580 (erts_allocated_areas), OTP-29.1.1.
fn allocated_area_values() -> [(&'static str, usize, [u64; 2]); 19] {
    let code = crate::load::code_table_bytes();
    let (reserved_atom_space, atom_space) = global_atoms().text_space_sizes();
    let atom_table = global_atoms().table_sz();
    // `external_alloc` is the data no alloc_util allocator holds, which `erlang:memory/0` adds
    // to `total` (the JIT keeps its code outside the allocators).
    [
        ("sys_misc", 1, [crate::sys_unix::erts_sys_misc_mem_sz(), 0]),
        ("static", 1, [0, 0]),
        ("atom_space", 2, [reserved_atom_space, atom_space]),
        ("atom_table", 1, [atom_table, 0]),
        ("module_table", 1, [code.module_table, 0]),
        ("export_table", 1, [code.export_table, 0]),
        ("export_list", 1, [code.export_list, 0]),
        ("register_table", 1, [0, 0]),
        ("fun_table", 1, [code.fun_table, 0]),
        ("fun_list", 1, [code.fun_list, 0]),
        ("module_refs", 1, [code.module_refs, 0]),
        ("loaded_code", 1, [code.loaded_code, 0]),
        (
            "dist_table",
            1,
            [crate::node_tables::erts_dist_table_size(), 0],
        ),
        ("node_table", 1, [0, 0]),
        ("bif_timer", 1, [0, 0]),
        (
            "process_table",
            1,
            [
                crate::erl_process::erts_scheduler_if_started()
                    .map_or(0, |scheduler| scheduler.process_table_bytes()),
                0,
            ],
        ),
        (
            "port_table",
            1,
            [crate::port::erts_port().erts_ptab_mem_size(), 0],
        ),
        (
            "ets_misc",
            1,
            [crate::db::erts_get_ets_misc_mem_size() as u64, 0],
        ),
        ("external_alloc", 1, [code.loaded_code, 0]),
    ]
}

/// `erts_allocated_areas(NULL, NULL, proc)`: the list of `{Name, Value...}` tuples.
pub(crate) fn erts_allocated_areas(p: &mut crate::CP<'_>) -> Term {
    // Gather all sizes before interning the area-name atoms for the return list.
    let areas = allocated_area_values();
    alloc_atoms::note_allocated_areas();
    let mut entries = Vec::with_capacity(areas.len());
    for (name, len, values) in areas {
        let mut fields = vec![atom_term(name)];
        for value in &values[..len] {
            fields.push(non_neg(p, *value));
        }
        entries.push(tuple(p, &fields));
    }
    cons_list(p, &entries)
}

/// `erts_allocated_areas(&to, to_arg, NULL)`: the `=allocated_areas` section.
// Port of erts/emulator/beam/erl_alloc.c (erts_allocated_areas, the print_to_p branch),
// OTP-29.1.1.
pub(crate) fn erts_allocated_areas_print(to: &mut impl std::io::Write) {
    use crate::erl_printf::{erts_printf_buf, erts_println};
    erts_printf_buf(to, b"=allocated_areas\n");
    for (name, len, values) in allocated_area_values() {
        match len {
            1 => erts_println!(to, "{name}: {}", values[0]),
            _ => erts_println!(to, "{name}: {} {}", values[0], values[1]),
        };
    }
}

fn atom_term(name: &str) -> Term {
    crate::atom_cache::put(name)
}

/// `erlang:memory/0` for the process: the formulas of erts_memory.
// Port of erts/emulator/beam/erl_alloc.c:2190 (erts_memory) and erlang.erl (`memory/0`),
// OTP-29.1.1: totals are sums of allocator block sizes, not of carriers.
pub(crate) fn memory_values() -> [(&'static str, u64); 9] {
    let code_tables = crate::load::code_table_bytes();
    let blocks =
        |allocator: &str| arinsal_alloc::typed::allocator_blocks_bytes(allocator).unwrap_or(0);
    // The temporary allocator ("Often not thread safe") and the test allocator are skipped.
    let mut total = arinsal_alloc::typed::allocator_names()
        .iter()
        .filter(|name| !matches!(**name, "temp_alloc" | "test_alloc"))
        .fold(0_u64, |sum, name| sum.saturating_add(blocks(name)));
    // `external_alloc`: JIT code is not held by an alloc_util allocator.
    total = total.saturating_add(code_tables.loaded_code);
    let (fix_allocated, fix_used) = fix_process_bytes();
    let process_table = crate::erl_process::erts_scheduler_if_started()
        .map_or(0, |scheduler| scheduler.process_table_bytes());
    let base = blocks("eheap_alloc").saturating_add(process_table);
    let processes = base.saturating_add(fix_allocated);
    let processes_used = base.saturating_add(fix_used);
    let (reserved_atom_space, atom_space) = global_atoms().text_space_sizes();
    let atom_table = global_atoms().table_sz();
    let atom = atom_table.saturating_add(reserved_atom_space);
    let atom_used = atom_table.saturating_add(atom_space);
    let code = code_tables
        .module_table
        .saturating_add(code_tables.export_table)
        .saturating_add(code_tables.export_list)
        .saturating_add(code_tables.fun_table)
        .saturating_add(code_tables.fun_list)
        .saturating_add(code_tables.module_refs)
        .saturating_add(code_tables.loaded_code);
    [
        ("total", total),
        ("processes", processes),
        ("processes_used", processes_used),
        ("system", total.saturating_sub(processes)),
        ("atom", atom),
        ("atom_used", atom_used),
        ("binary", blocks("binary_alloc")),
        ("code", code),
        (
            "ets",
            blocks("ets_alloc").saturating_add(crate::db::erts_get_ets_misc_mem_size() as u64),
        ),
    ]
}

/// Bytes of the fixed-size types `erts_memory` counts as process memory.
// Port of erts/emulator/beam/erl_alloc.c (erts_memory: `add_fix_values` for PROC, MONITOR,
// LINK, MSG_REF, LL_PTIMER, HL_PTIMER and BIF_TIMER), OTP-29.1.1.
pub(crate) fn fix_process_bytes() -> (u64, u64) {
    use arinsal_alloc::typed::ErtsAlcType;
    let instances = arinsal_alloc::typed::instance_count("fix_alloc").unwrap_or(0);
    [
        ErtsAlcType::PROC,
        ErtsAlcType::MONITOR,
        ErtsAlcType::LINK,
        ErtsAlcType::MSG_REF,
        ErtsAlcType::LL_PTIMER,
        ErtsAlcType::HL_PTIMER,
        ErtsAlcType::BIF_TIMER,
    ]
    .into_iter()
    .flat_map(|allocation_type| {
        (0..instances)
            .filter_map(move |instance| arinsal_alloc::typed::fix_bytes(allocation_type, instance))
    })
    .fold((0u64, 0u64), |(allocated, used), (a, u)| {
        (
            allocated.wrapping_add(a as u64),
            used.wrapping_add(u as u64),
        )
    })
}
