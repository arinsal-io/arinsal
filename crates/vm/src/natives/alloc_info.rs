//! The reply protocol used by `erlang:alloc_info/1` and `erlang:memory/0,1`.
//!
//! Port of erts/emulator/beam/erl_bif_info.c:2499,
//! erts/emulator/beam/erl_alloc.c (erts_request_alloc_info, reply_alloc_info),
//! erts/emulator/beam/erl_alloc_util.c (erts_alcu_info, erts_alcu_sz_info, info_carriers,
//! info_cpool, info_calls, sz_info_fix, add_fix_types),
//! erts/emulator/sys/common/erl_mseg.c (erts_mseg_info), and
//! erts/emulator/sys/common/erl_mmap.c (erts_mmap_info), OTP-29.1.1.

use super::{
    allocator_options_size, bld_alloc_util_options, bld_allocator_options, bld_bytes_list,
    bld_char_list, bld_kv_cons, bld_mmap_options, bld_sys_alloc_options, mmap_options_size,
    sint_words, sys_alloc_options_size, uint_words,
};
use crate::ProcRef;
use crate::natives::bif::{erts_bif_prep_error, erts_bif_prep_trap_ret};
use arinsal_alloc::ALLOCATOR_NAMES;
use arinsal_alloc::alloc_util::{
    AllocatorCallCounts, AllocatorClassInfo, AllocatorInfo, CarrierPoolStats, erts_alc_cc_giga_val,
    erts_alc_cc_val,
};
use arinsal_term::erl_term::{TagValDef, tag_val_def, tuple_arity, tuple_element};
use arinsal_term::{HeapAlloc, MagicBin, Term, TermBuilder, atoms, global_atoms};
use std::sync::atomic::AtomicUsize;

#[path = "alloc_info/raw.rs"]
mod raw;

static ALLOC_SIZES_EXPORT: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
static ALLOC_INFO_EXPORT: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();

/// Initialize the allocator-info result continuations.
// Port of erts/emulator/beam/erl_bif_info.c (erts_bif_info_init), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_export_ref(&ALLOC_SIZES_EXPORT, "erlang", "alloc_sizes", 1);
    crate::bif_traps::init_export_ref(&ALLOC_INFO_EXPORT, "erlang", "alloc_info", 1);
}

fn alloc_sizes_export() -> &'static arinsal_term::ExportEntry {
    ALLOC_SIZES_EXPORT
        .get()
        .copied()
        .expect("alloc_sizes export initialized by erl_init")
}

/// Handle allocator and internal memory requests made by preloaded `erlang.erl`.
// Port of erts/emulator/beam/erl_bif_info.c (info_1_tuple), OTP-29.1.1.
pub(crate) fn system_info(p: &mut crate::CP<'_>, selector: Term) -> Option<Term> {
    let operation = global_atoms().text(tuple_element(selector, 0)?.as_atom()?)?;
    let arity = tuple_arity(selector)?;
    Some(match (operation, arity) {
        ("allocator" | "allocator_sizes", 2) => {
            let export = if operation == "allocator" {
                ALLOC_INFO_EXPORT
                    .get()
                    .expect("alloc_info export initialized by erl_init")
            } else {
                alloc_sizes_export()
            };
            erts_bif_prep_trap_ret(
                p,
                export,
                &[tuple_element(selector, 1).expect("two-element allocator selector")],
            )
        }
        ("memory_internal" | "allocator" | "allocator_sizes", 3) => erts_request_alloc_info(
            p,
            tuple_element(selector, 1).expect("allocator request reference"),
            tuple_element(selector, 2).expect("allocator request list"),
            operation != "allocator",
            operation == "memory_internal",
        ),
        ("memory_internal" | "allocator" | "allocator_sizes", _) => {
            erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG)
        }
        _ => return None,
    })
}

/// Thread-safe storage for an internal reference copied into each reply.
// Port of erts/emulator/beam/erl_bif_unique.h:346-451 (ErtsIRefStorage, erts_iref_storage_*),
// OTP-29.1.1.
pub(crate) enum ErtsIRefStorage {
    Ordinary([u32; 3]),
    PidRef([u32; 3], u64),
    Magic(MagicBin),
}

impl ErtsIRefStorage {
    pub(crate) fn save(reference: Term) -> Option<Self> {
        if !reference.is_internal_ref() {
            return None;
        }
        if let Some(owner) = reference.magic_owner() {
            return Some(Self::Magic(owner));
        }
        let ids = reference.local_ref_numbers()?;
        match reference.local_pid_ref_pid_word()? {
            Some(pid_word) => Some(Self::PidRef(ids, pid_word)),
            None => Some(Self::Ordinary(ids)),
        }
    }

    pub(crate) fn heap_size(&self) -> usize {
        match self {
            Self::Ordinary(_) | Self::Magic(_) => 3,
            Self::PidRef(_, _) => 4,
        }
    }

    pub(crate) fn make_ref<H: HeapAlloc + ?Sized>(&self, builder: &mut TermBuilder<'_, H>) -> Term {
        match self {
            Self::Ordinary(ids) => builder.local_ref(*ids),
            Self::PidRef(ids, pid_word) => builder
                .local_pid_ref_from_words(*ids, *pid_word as u32, (*pid_word >> 32) as u32)
                .expect("saved PID ref has a valid local PID"),
            Self::Magic(owner) => builder.magic_ref(owner.clone()),
        }
    }
}

// Port of erts/emulator/beam/erl_alloc.c (ErtsAllocInfoReq), OTP-29.1.1.
struct ErtsAllocInfoReq {
    refc: AtomicUsize,
    proc: ProcRef,
    iref: ErtsIRefStorage,
    allocators: Vec<&'static str>,
    requester: usize,
    only_sizes: bool,
    internal: bool,
}

// Port of erts/emulator/beam/erl_alloc.c:3362 (erts_request_alloc_info), OTP-29.1.1.
fn erts_request_alloc_info(
    p: &mut crate::CP<'_>,
    reference: Term,
    allocators: Term,
    only_sizes: bool,
    internal: bool,
) -> Term {
    let Some((iref, names)) = validate_request(reference, allocators) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    // Port of erl_alloc.c:3102 (reply_alloc_info) atom initialization. Done on
    // the caller before aux workers build replies, so the intern order matches
    // the aux-thread-then-requester order and does not race.
    super::alloc_atoms::note_memory_internal(&names, only_sizes);
    let allocators = names;
    let (proc, requester) =
        crate::erts_get_scheduler_data(|esdp| (crate::erts_current_proc_ref(esdp), esdp.no()))
            .expect("allocator info BIF runs on a normal scheduler");
    let aux_threads = arinsal_erts_process::ssi::erts_no_aux_work_threads() as usize;
    let request = ErtsAllocInfoReq {
        refc: AtomicUsize::new(aux_threads - 1),
        proc,
        iref,
        allocators,
        requester,
        only_sizes,
        internal,
    };
    raw::request_replies(aux_threads - 1, request);
    Term::atom(atoms::TRUE)
}

// The requester and the queued workers both report the allocator index of the executing thread.
// Port of erts/emulator/beam/erl_alloc.c:3102 (reply_alloc_info), OTP-29.1.1.
fn send_alloc_info_reply(request: &ErtsAllocInfoReq) {
    let ix = arinsal_alloc::thread_alloc_ix();
    let entries = gather_allocator_entries(
        &request.allocators,
        ix,
        request.requester,
        request.only_sizes,
        request.internal,
    );
    // Pass 1: exact message heap size, as reply_alloc_info does with szp.
    let hsz = 4 // outer {Ref, Ix, AiList}
        + request.iref.heap_size()
        + uint_words(ix as u64)
        + allocator_entries_size(&entries);
    // Pass 2: single message heap via erts_alloc_message_heap and direct build.
    let current = (ix == request.requester).then(|| request.proc.ptr().as_non_null().as_ptr());
    super::Message::alloc_message_heap(
        &request.proc,
        current,
        Term::atom(atoms::SYSTEM),
        hsz,
        |hp| {
            let mut builder = TermBuilder::new(hp);
            let reference = request.iref.make_ref(&mut builder);
            let ai_list = bld_allocator_entries(&mut builder, &entries);
            let ix_term = builder.int_from_u64(ix as u64);
            builder.tuple3(reference, ix_term, ai_list)
        },
        |node, locks| {
            let _ =
                crate::erl_process::erts_scheduler().erts_queue_message(&request.proc, locks, node);
        },
    );
}

// Port of erts/emulator/beam/erl_alloc.c:3381-3426 (erts_request_alloc_info), OTP-29.1.1.
fn validate_request(
    reference: Term,
    allocators: Term,
) -> Option<(ErtsIRefStorage, Vec<&'static str>)> {
    let iref = ErtsIRefStorage::save(reference)?;
    if tag_val_def(allocators) != TagValDef::List {
        return None;
    }
    let mut names = Vec::new();
    arinsal_term::erl_term::for_each_list_term(allocators, |item| {
        let name = item.as_atom().and_then(|atom| global_atoms().text(atom));
        let name = arinsal_alloc::typed::allocator_names()
            .iter()
            .copied()
            .chain([
                "sys_alloc",
                "test_alloc",
                "alloc_util",
                "mseg_alloc",
                "erts_mmap",
            ])
            .find(|known| Some(*known) == name)
            .ok_or(())?;
        if names.contains(&name) {
            return Err(());
        }
        names.push(name);
        Ok(())
    })
    .ok()?;
    Some((iref, names))
}

const FIX_TYPE_SPECS: [(&str, arinsal_alloc::typed::ErtsAlcType); 10] = [
    ("proc", arinsal_alloc::typed::ErtsAlcType::PROC),
    ("msg_ref", arinsal_alloc::typed::ErtsAlcType::MSG_REF),
    ("ll_ptimer", arinsal_alloc::typed::ErtsAlcType::LL_PTIMER),
    ("hl_ptimer", arinsal_alloc::typed::ErtsAlcType::HL_PTIMER),
    ("bif_timer", arinsal_alloc::typed::ErtsAlcType::BIF_TIMER),
    (
        "magic_indirection",
        arinsal_alloc::typed::ErtsAlcType::MINDIRECTION,
    ),
    (
        "process_signal_queue_buffers",
        arinsal_alloc::typed::ErtsAlcType::SIGQ_BUFFERS,
    ),
    (
        "sl_thr_q_element",
        arinsal_alloc::typed::ErtsAlcType::THR_Q_EL_SL,
    ),
    ("monitor", arinsal_alloc::typed::ErtsAlcType::MONITOR),
    ("link", arinsal_alloc::typed::ErtsAlcType::LINK),
];

struct FixTypesSnapshot {
    pooled: bool,
    entries: [(&'static str, usize, usize); FIX_TYPE_SPECS.len()],
}

enum AllocEntry {
    Disabled(&'static str),
    SysAlloc(Option<arinsal_alloc::SysAllocStat>),
    AllocUtil(Option<(i64, u64, bool)>),
    ErtsMmap {
        name: &'static str,
        info: Option<(
            &'static arinsal_alloc::mmap::ErtsMemMapper,
            arinsal_alloc::mmap::ErtsMmapInfoStruct,
        )>,
    },
    Mseg {
        index: usize,
        info: arinsal_alloc::mseg::InstanceInfo,
        only_sizes: bool,
    },
    InstanceInfo {
        allocator: &'static str,
        instance: usize,
        info: AllocatorInfo,
        fix_types: Option<FixTypesSnapshot>,
    },
    InstanceSizes {
        allocator: &'static str,
        instance: usize,
        info: AllocatorInfo,
        fix_types: Option<FixTypesSnapshot>,
    },
}

/// Snapshot the replying thread's instances once before Pass 1 sizing and Pass 2 building.
// Port of erts/emulator/beam/erl_alloc.c:3146-3333 (reply_alloc_info), OTP-29.1.1.
fn gather_allocator_entries(
    allocators: &[&'static str],
    ix: usize,
    requester: usize,
    only_sizes: bool,
    internal: bool,
) -> Vec<AllocEntry> {
    let mut entries = Vec::new();
    let global_instances = ix == requester;
    for &name in allocators {
        match name {
            "mseg_alloc" => {
                entries.push(AllocEntry::Mseg {
                    index: ix,
                    info: arinsal_alloc::mseg::erts_mseg_info(ix, true),
                    only_sizes,
                });
                if global_instances {
                    entries.push(AllocEntry::Mseg {
                        index: 0,
                        info: arinsal_alloc::mseg::erts_mseg_info(0, true),
                        only_sizes,
                    });
                }
            }
            "erts_mmap" => {
                if global_instances {
                    use arinsal_alloc::mmap::{
                        ERTS_DFLT_MMAPPER, ERTS_LITERAL_MMAPPER, ErtsMemMapper, ErtsMmapInfoStruct,
                        erts_mmap_info,
                    };
                    let info = |mm: &'static ErtsMemMapper| {
                        let mut emis = ErtsMmapInfoStruct::default();
                        erts_mmap_info(mm, &mut emis);
                        (mm, emis)
                    };
                    entries.push(AllocEntry::ErtsMmap {
                        name: "literal_mmap",
                        info: (!only_sizes).then(|| info(&ERTS_LITERAL_MMAPPER)),
                    });
                    entries.push(AllocEntry::ErtsMmap {
                        name: "default_mmap",
                        info: (!only_sizes).then(|| info(&ERTS_DFLT_MMAPPER)),
                    });
                }
            }
            "sys_alloc" => {
                if global_instances {
                    entries.push(AllocEntry::SysAlloc(
                        (!only_sizes).then(arinsal_alloc::sys_alloc_stat),
                    ));
                }
            }
            "alloc_util" => {
                if global_instances {
                    let opts = (!only_sizes).then(|| {
                        let alcu = arinsal_alloc::alloc_util::erts_alcu_au_info_options();
                        (alcu.ycs as i64, alcu.mmc as u64, alcu.sac)
                    });
                    entries.push(AllocEntry::AllocUtil(opts));
                }
            }
            _ => {
                // erts_allctrs_info[ai]: a disabled allocator replies `{A, false}`.
                let Some(ai) = arinsal_alloc::typed::allocator_info_entry(name)
                    .filter(|ai| ai.enabled && ai.alloc_util)
                else {
                    if global_instances {
                        entries.push(AllocEntry::Disabled(name));
                    }
                    continue;
                };
                // erts conses the local instance in front of the global instance.
                let local = (ai.thr_spec != 0 && ix != 0).then_some(ix);
                let global = global_instances.then_some(0);
                for instance in local.into_iter().chain(global) {
                    let info = arinsal_alloc::typed::allocator_info(name, instance, true)
                        .expect("allocator instance for replying thread");
                    if only_sizes {
                        let fix_types = (name == "fix_alloc"
                            && (internal || info.mbcs_pool.is_none()))
                        .then(|| snapshot_fix_types(info.instance, info.mbcs_pool.is_some()));
                        entries.push(AllocEntry::InstanceSizes {
                            allocator: name,
                            instance,
                            info,
                            fix_types,
                        });
                    } else {
                        let fix_types = (name == "fix_alloc" && info.mbcs_pool.is_none())
                            .then(|| snapshot_fix_types(info.instance, false));
                        entries.push(AllocEntry::InstanceInfo {
                            allocator: name,
                            instance,
                            info,
                            fix_types,
                        });
                    }
                }
            }
        }
    }
    entries
}

fn snapshot_fix_types(instance: usize, pooled: bool) -> FixTypesSnapshot {
    let entries = FIX_TYPE_SPECS.map(|(name, allocation_type)| {
        let (allocated, used) = arinsal_alloc::typed::fix_bytes(allocation_type, instance)
            .expect("registered fixed-size type");
        (name, allocated, used)
    });
    FixTypesSnapshot { pooled, entries }
}

fn allocator_entries_size(entries: &[AllocEntry]) -> usize {
    entries.iter().map(alloc_entry_size).sum()
}

fn bld_allocator_entries<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    entries: &[AllocEntry],
) -> Term {
    let mut list = Term::NIL;
    for entry in entries.iter().rev() {
        list = bld_alloc_entry(builder, entry, list);
    }
    list
}

fn alloc_entry_size(entry: &AllocEntry) -> usize {
    match entry {
        AllocEntry::Disabled(_) => 5,
        AllocEntry::SysAlloc(stat) => {
            6 + stat
                .as_ref()
                .map_or(0, |stat| 5 + sys_alloc_options_size(stat))
        }
        AllocEntry::AllocUtil(opts) => {
            6 + opts.map_or(0, |(ycs, mmc, _)| 15 + uint_words(mmc) + sint_words(ycs))
        }
        AllocEntry::ErtsMmap { info, .. } => {
            6 + info
                .as_ref()
                .map_or(0, |(mm, emis)| mmap_info_size(mm, emis))
        }
        AllocEntry::Mseg {
            index,
            info,
            only_sizes,
        } => 6 + uint_words(*index as u64) + mseg_details_size(info, *only_sizes),
        AllocEntry::InstanceInfo {
            instance,
            info,
            fix_types,
            ..
        } => 6 + uint_words(*instance as u64) + instance_info_size(info, fix_types.as_ref()),
        AllocEntry::InstanceSizes {
            instance,
            info,
            fix_types,
            ..
        } => 6 + uint_words(*instance as u64) + instance_sizes_size(info, fix_types.as_ref()),
    }
}

fn bld_alloc_entry<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    entry: &AllocEntry,
    tail: Term,
) -> Term {
    match entry {
        AllocEntry::Disabled(name) => bld_kv_cons(
            builder,
            crate::atom_cache::put(name),
            Term::atom(atoms::FALSE),
            tail,
        ),
        AllocEntry::SysAlloc(stat) => {
            let info = match stat {
                Some(stat) => {
                    let opts = bld_sys_alloc_options(builder, stat);
                    bld_kv_cons(builder, crate::atom_cache::put("options"), opts, Term::NIL)
                }
                None => Term::NIL,
            };
            let item = builder.tuple3(
                crate::atom_cache::put("sys_alloc"),
                Term::make_small(0),
                info,
            );
            builder.cons(item, tail)
        }
        AllocEntry::AllocUtil(opts) => {
            let info = match *opts {
                Some((ycs, mmc, sac)) => bld_alloc_util_options(builder, ycs, mmc, sac),
                None => Term::NIL,
            };
            let item = builder.tuple3(
                crate::atom_cache::put("alloc_util"),
                Term::make_small(0),
                info,
            );
            builder.cons(item, tail)
        }
        AllocEntry::ErtsMmap { name, info } => {
            let details = match info {
                Some((mm, emis)) => bld_mmap_info(builder, mm, emis),
                None => Term::NIL,
            };
            let item = builder.tuple3(
                crate::atom_cache::put("erts_mmap"),
                crate::atom_cache::put(name),
                details,
            );
            builder.cons(item, tail)
        }
        AllocEntry::Mseg {
            index,
            info,
            only_sizes,
        } => {
            let details = bld_mseg_details(builder, info, *only_sizes);
            let idx = builder.int_from_u64(*index as u64);
            let item = builder.tuple3(crate::atom_cache::put("mseg_alloc"), idx, details);
            builder.cons(item, tail)
        }
        AllocEntry::InstanceInfo {
            allocator,
            instance,
            info,
            fix_types,
        } => {
            let details = bld_instance_info(builder, allocator, info, fix_types.as_ref());
            let inst = builder.int_from_u64(*instance as u64);
            let item = builder.tuple3(crate::atom_cache::put(allocator), inst, details);
            builder.cons(item, tail)
        }
        AllocEntry::InstanceSizes {
            allocator,
            instance,
            info,
            fix_types,
        } => {
            let details = bld_instance_sizes(builder, info, fix_types.as_ref());
            let inst = builder.int_from_u64(*instance as u64);
            let item = builder.tuple3(crate::atom_cache::put(allocator), inst, details);
            builder.cons(item, tail)
        }
    }
}

#[inline]
fn series4_size(current: u64, max: u64, ever: u64) -> usize {
    5 + uint_words(current) + uint_words(max) + uint_words(ever)
}

#[inline]
fn bld_series4<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    name: &str,
    current: u64,
    max: u64,
    ever: u64,
) -> Term {
    let cur = builder.int_from_u64(current);
    let max = builder.int_from_u64(max);
    let ever = builder.int_from_u64(ever);
    builder.tuple4(crate::atom_cache::put(name), cur, max, ever)
}

#[inline]
fn call_entry_size(giga: u64, count: u64) -> usize {
    6 + uint_words(giga) + uint_words(count)
}

#[inline]
fn bld_call_entry<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    name: &str,
    giga: u64,
    count: u64,
    tail: Term,
) -> Term {
    let g = builder.int_from_u64(giga);
    let c = builder.int_from_u64(count);
    let item = builder.tuple3(crate::atom_cache::put(name), g, c);
    builder.cons(item, tail)
}

// Port of erts/emulator/sys/common/erl_mmap.c:2462 (erts_mmap_info), OTP-29.1.1.
fn mmap_info_size(
    mm: &'static arinsal_alloc::mmap::ErtsMemMapper,
    emis: &arinsal_alloc::mmap::ErtsMmapInfoStruct,
) -> usize {
    let options = arinsal_alloc::mmap::erts_mmap_info_options(mm);
    let mut hsz = 5 + mmap_options_size(&options);
    if arinsal_alloc::mmap::erts_mmap_supercarrier(mm) {
        hsz += 5; // {supercarrier, ...}
        hsz += 5
            + 6 * 5
            + emis
                .sizes
                .iter()
                .map(|&v| uint_words(v as u64))
                .sum::<usize>();
        hsz += 5
            + 6 * 5
            + emis
                .segs
                .iter()
                .map(|&v| uint_words(v as u64))
                .sum::<usize>();
    }
    if !arinsal_alloc::mmap::erts_mmap_no_os_mmap(mm) {
        hsz += 15 + uint_words(emis.os_used as u64);
    }
    hsz
}

// Port of erts/emulator/sys/common/erl_mmap.c:2462 (erts_mmap_info), OTP-29.1.1.
fn bld_mmap_info<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    mm: &'static arinsal_alloc::mmap::ErtsMemMapper,
    emis: &arinsal_alloc::mmap::ErtsMmapInfoStruct,
) -> Term {
    const SIZES: [&str; 6] = [
        "total",
        "total_sa",
        "total_sua",
        "used",
        "used_sa",
        "used_sua",
    ];
    const SEGMENTS: [&str; 6] = [
        "used",
        "max",
        "allocated",
        "reserved",
        "used_sa",
        "used_sua",
    ];
    let mut groups = Term::NIL;
    if !arinsal_alloc::mmap::erts_mmap_no_os_mmap(mm) {
        let used_term = builder.int_from_u64(emis.os_used as u64);
        let used_list = bld_kv_cons(
            builder,
            crate::atom_cache::put("used"),
            used_term,
            Term::NIL,
        );
        let sizes_list = bld_kv_cons(
            builder,
            crate::atom_cache::put("sizes"),
            used_list,
            Term::NIL,
        );
        groups = bld_kv_cons(builder, crate::atom_cache::put("os"), sizes_list, groups);
    }
    if arinsal_alloc::mmap::erts_mmap_supercarrier(mm) {
        let mut free_segs = Term::NIL;
        for (tag, value) in SEGMENTS.into_iter().zip(emis.segs).rev() {
            let v = builder.int_from_u64(value as u64);
            free_segs = bld_kv_cons(builder, crate::atom_cache::put(tag), v, free_segs);
        }
        let mut sizes = Term::NIL;
        for (tag, value) in SIZES.into_iter().zip(emis.sizes).rev() {
            let v = builder.int_from_u64(value as u64);
            sizes = bld_kv_cons(builder, crate::atom_cache::put(tag), v, sizes);
        }
        let mut sc_list = Term::NIL;
        sc_list = bld_kv_cons(
            builder,
            crate::atom_cache::put("free_segs"),
            free_segs,
            sc_list,
        );
        sc_list = bld_kv_cons(builder, crate::atom_cache::put("sizes"), sizes, sc_list);
        groups = bld_kv_cons(
            builder,
            crate::atom_cache::put("supercarrier"),
            sc_list,
            groups,
        );
    }
    let options = bld_mmap_options(builder, &arinsal_alloc::mmap::erts_mmap_info_options(mm));
    bld_kv_cons(builder, crate::atom_cache::put("options"), options, groups)
}

// Port of erts/emulator/sys/common/erl_mseg.c:1199
// (erts_mseg_info, info_memkind, info_options, info_status, info_calls), OTP-29.1.1.
fn mseg_details_size(info: &arinsal_alloc::mseg::InstanceInfo, only_sizes: bool) -> usize {
    let status = info.status;
    let sizes_sz = series4_size(
        status.size_current as u64,
        status.size_max as u64,
        status.size_max_ever as u64,
    );
    if only_sizes {
        return 2 + sizes_sz;
    }
    let status_sz = (5 + uint_words(status.cached_segments as u64))
        + (5 + uint_words(status.cache_hits))
        + (2 + series4_size(
            status.segments_current as u64,
            status.segments_max as u64,
            status.segments_max_ever as u64,
        ))
        + (5 + uint_words(status.segments_watermark as u64))
        + (2 + sizes_sz);
    let calls = info.calls;
    let calls_sz = [
        calls.alloc,
        calls.dealloc,
        calls.realloc,
        calls.create_resize,
        calls.create,
        calls.destroy,
        calls.recreate,
        calls.clear_cache,
        calls.check_cache,
    ]
    .into_iter()
    .map(|c| call_entry_size(u64::from(c.giga), u64::from(c.count)))
    .sum::<usize>();
    let config = info.config;
    let options_sz = (5 + uint_words(config.absolute_bad_fit as u64))
        + (5 + uint_words(config.relative_bad_fit as u64))
        + (5 + uint_words(config.max_cache_size as u64));
    let memkind_sz = (5 + 2 * "all memory".len()) + (5 + status_sz) + (5 + calls_sz);
    (5 + 2 * info.version.len()) + (5 + options_sz) + (5 + memkind_sz)
}

// Port of erts/emulator/sys/common/erl_mseg.c:1199
// (erts_mseg_info, info_memkind, info_options, info_status, info_calls), OTP-29.1.1.
fn bld_mseg_details<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    info: &arinsal_alloc::mseg::InstanceInfo,
    only_sizes: bool,
) -> Term {
    let status = info.status;
    let sizes = bld_series4(
        builder,
        "segments_size",
        status.size_current as u64,
        status.size_max as u64,
        status.size_max_ever as u64,
    );
    if only_sizes {
        return builder.cons(sizes, Term::NIL);
    }
    let mut status_list = builder.cons(sizes, Term::NIL);
    let watermark = builder.int_from_u64(status.segments_watermark as u64);
    status_list = bld_kv_cons(
        builder,
        crate::atom_cache::put("segments_watermark"),
        watermark,
        status_list,
    );
    let segs = bld_series4(
        builder,
        "segments",
        status.segments_current as u64,
        status.segments_max as u64,
        status.segments_max_ever as u64,
    );
    status_list = builder.cons(segs, status_list);
    let cache_hits = builder.int_from_u64(status.cache_hits);
    status_list = bld_kv_cons(
        builder,
        crate::atom_cache::put("cache_hits"),
        cache_hits,
        status_list,
    );
    let cached = builder.int_from_u64(status.cached_segments as u64);
    status_list = bld_kv_cons(
        builder,
        crate::atom_cache::put("cached_segments"),
        cached,
        status_list,
    );

    let calls = info.calls;
    let call_entries = [
        ("mseg_alloc", calls.alloc),
        ("mseg_dealloc", calls.dealloc),
        ("mseg_realloc", calls.realloc),
        ("mseg_create_resize", calls.create_resize),
        ("mseg_create", calls.create),
        ("mseg_destroy", calls.destroy),
        ("mseg_recreate", calls.recreate),
        ("mseg_clear_cache", calls.clear_cache),
        ("mseg_check_cache", calls.check_cache),
    ];
    let mut calls_list = Term::NIL;
    for (name, count) in call_entries.into_iter().rev() {
        calls_list = bld_call_entry(
            builder,
            name,
            u64::from(count.giga),
            u64::from(count.count),
            calls_list,
        );
    }

    let mut memkind = Term::NIL;
    memkind = bld_kv_cons(
        builder,
        crate::atom_cache::put("calls"),
        calls_list,
        memkind,
    );
    memkind = bld_kv_cons(
        builder,
        crate::atom_cache::put("status"),
        status_list,
        memkind,
    );
    let memkind_name = bld_bytes_list(builder, b"all memory", Term::NIL);
    memkind = bld_kv_cons(
        builder,
        crate::atom_cache::put("name"),
        memkind_name,
        memkind,
    );

    let config = info.config;
    let mut options = Term::NIL;
    let mcs = builder.int_from_u64(config.max_cache_size as u64);
    options = bld_kv_cons(builder, crate::atom_cache::put("mcs"), mcs, options);
    let rmcbf = builder.int_from_u64(config.relative_bad_fit as u64);
    options = bld_kv_cons(builder, crate::atom_cache::put("rmcbf"), rmcbf, options);
    let amcbf = builder.int_from_u64(config.absolute_bad_fit as u64);
    options = bld_kv_cons(builder, crate::atom_cache::put("amcbf"), amcbf, options);

    let mut details = Term::NIL;
    details = bld_kv_cons(builder, crate::atom_cache::put("memkind"), memkind, details);
    details = bld_kv_cons(builder, crate::atom_cache::put("options"), options, details);
    let version = bld_bytes_list(builder, info.version.as_bytes(), Term::NIL);
    bld_kv_cons(builder, crate::atom_cache::put("version"), version, details)
}

// Port of erts/emulator/beam/erl_alloc_util.c:5834 (erts_alcu_info), OTP-29.1.1.
fn instance_info_size(info: &AllocatorInfo, fix_types: Option<&FixTypesSnapshot>) -> usize {
    let (strategy_version, util_version) = info.version;
    let mut hsz = 6
        + 2 * strategy_version.chars().count()
        + 2 * util_version.chars().count()
        + 5
        + allocator_options_size(&info.options);
    if let Some(fix) = fix_types {
        hsz += fix_types_size(fix);
    }
    hsz += 5 + info_carriers_size(&info.mbcs);
    if let Some(pool) = &info.mbcs_pool {
        hsz += info_cpool_size(pool, false);
    }
    hsz += 5 + info_carriers_size(&info.sbcs);
    hsz += 5 + info_calls_size(&info.calls);
    hsz
}

// Port of erts/emulator/beam/erl_alloc_util.c:5834 (erts_alcu_info), OTP-29.1.1.
fn bld_instance_info<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    allocator: &str,
    info: &AllocatorInfo,
    fix_types: Option<&FixTypesSnapshot>,
) -> Term {
    let (strategy_version, util_version) = info.version;
    let mut sections = Term::NIL;
    let calls = bld_info_calls(builder, allocator, &info.calls);
    sections = bld_kv_cons(builder, crate::atom_cache::put("calls"), calls, sections);
    let sbcs = bld_info_carriers(builder, &info.sbcs);
    sections = bld_kv_cons(builder, crate::atom_cache::put("sbcs"), sbcs, sections);
    if let Some(pool) = &info.mbcs_pool {
        sections = bld_info_cpool(builder, pool, false, sections);
    }
    let mbcs = bld_info_carriers(builder, &info.mbcs);
    sections = bld_kv_cons(builder, crate::atom_cache::put("mbcs"), mbcs, sections);
    if let Some(fix) = fix_types {
        sections = bld_fix_types(builder, fix, sections);
    }
    let options = bld_allocator_options(builder, &info.options);
    sections = bld_kv_cons(
        builder,
        crate::atom_cache::put("options"),
        options,
        sections,
    );
    let strat_str = bld_char_list(builder, strategy_version);
    let util_str = bld_char_list(builder, util_version);
    let versions = builder.tuple3(crate::atom_cache::put("versions"), strat_str, util_str);
    builder.cons(versions, sections)
}

// Port of erts/emulator/beam/erl_alloc_util.c:5200 (info_carriers), OTP-29.1.1.
fn info_carriers_size(class: &AllocatorClassInfo) -> usize {
    let blocks_sz: usize = class
        .blocks
        .iter()
        .filter(|b| b.max_ever.no != 0)
        .map(|b| {
            5 + (2 + series4_size(b.curr.no as u64, b.max.no as u64, b.max_ever.no as u64))
                + (2 + series4_size(
                    b.curr.size as u64,
                    b.max.size as u64,
                    b.max_ever.size as u64,
                ))
        })
        .sum();
    (5 + blocks_sz)
        + (2 + series4_size(
            class.carriers as u64,
            class.carriers_max as u64,
            class.carriers_max_ever as u64,
        ))
        + (5 + uint_words(class.mseg_alloc_carriers as u64))
        + (5 + uint_words(class.sys_alloc_carriers as u64))
        + (2 + series4_size(
            class.carriers_size as u64,
            class.carriers_size_max as u64,
            class.carriers_size_max_ever as u64,
        ))
        + (5 + uint_words(class.mseg_alloc_carriers_size as u64))
        + (5 + uint_words(class.sys_alloc_carriers_size as u64))
}

// Port of erts/emulator/beam/erl_alloc_util.c:5200 (info_carriers), OTP-29.1.1.
fn bld_info_carriers<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    class: &AllocatorClassInfo,
) -> Term {
    let mut list = Term::NIL;
    let sys_sz = builder.int_from_u64(class.sys_alloc_carriers_size as u64);
    list = bld_kv_cons(
        builder,
        crate::atom_cache::put("sys_alloc_carriers_size"),
        sys_sz,
        list,
    );
    let mseg_sz = builder.int_from_u64(class.mseg_alloc_carriers_size as u64);
    list = bld_kv_cons(
        builder,
        crate::atom_cache::put("mseg_alloc_carriers_size"),
        mseg_sz,
        list,
    );
    let carriers_size = bld_series4(
        builder,
        "carriers_size",
        class.carriers_size as u64,
        class.carriers_size_max as u64,
        class.carriers_size_max_ever as u64,
    );
    list = builder.cons(carriers_size, list);
    let sys_c = builder.int_from_u64(class.sys_alloc_carriers as u64);
    list = bld_kv_cons(
        builder,
        crate::atom_cache::put("sys_alloc_carriers"),
        sys_c,
        list,
    );
    let mseg_c = builder.int_from_u64(class.mseg_alloc_carriers as u64);
    list = bld_kv_cons(
        builder,
        crate::atom_cache::put("mseg_alloc_carriers"),
        mseg_c,
        list,
    );
    let carriers = bld_series4(
        builder,
        "carriers",
        class.carriers as u64,
        class.carriers_max as u64,
        class.carriers_max_ever as u64,
    );
    list = builder.cons(carriers, list);

    let mut blocks = Term::NIL;
    for (ix, b) in class.blocks.iter().enumerate() {
        if b.max_ever.no == 0 {
            continue;
        }
        let size = bld_series4(
            builder,
            "size",
            b.curr.size as u64,
            b.max.size as u64,
            b.max_ever.size as u64,
        );
        let stats = builder.cons(size, Term::NIL);
        let count = bld_series4(
            builder,
            "count",
            b.curr.no as u64,
            b.max.no as u64,
            b.max_ever.no as u64,
        );
        let stats = builder.cons(count, stats);
        blocks = bld_kv_cons(
            builder,
            crate::atom_cache::put(ALLOCATOR_NAMES[ix]),
            stats,
            blocks,
        );
    }
    bld_kv_cons(builder, crate::atom_cache::put("blocks"), blocks, list)
}

// Port of erts/emulator/beam/erl_alloc_util.c:5387 (info_calls), OTP-29.1.1.
fn info_calls_size(calls: &AllocatorCallCounts) -> usize {
    [
        calls.alloc,
        calls.free,
        calls.realloc,
        calls.mseg_alloc,
        calls.mseg_dealloc,
        calls.mseg_realloc,
        calls.sys_alloc,
        calls.sys_free,
        calls.sys_realloc,
    ]
    .into_iter()
    .map(|c| call_entry_size(erts_alc_cc_giga_val(c), erts_alc_cc_val(c)))
    .sum()
}

// Port of erts/emulator/beam/erl_alloc_util.c:5387 (info_calls), OTP-29.1.1.
fn bld_info_calls<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    allocator: &str,
    calls: &AllocatorCallCounts,
) -> Term {
    let prefix = allocator.strip_suffix("alloc").unwrap_or(allocator);
    let (alloc_name, free_name, realloc_name) = match prefix {
        "temp_" => ("temp_alloc", "temp_free", "temp_realloc"),
        "sl_" => ("sl_alloc", "sl_free", "sl_realloc"),
        "std_" => ("std_alloc", "std_free", "std_realloc"),
        "ll_" => ("ll_alloc", "ll_free", "ll_realloc"),
        "eheap_" => ("eheap_alloc", "eheap_free", "eheap_realloc"),
        "ets_" => ("ets_alloc", "ets_free", "ets_realloc"),
        "fix_" => ("fix_alloc", "fix_free", "fix_realloc"),
        "literal_" => ("literal_alloc", "literal_free", "literal_realloc"),
        "binary_" => ("binary_alloc", "binary_free", "binary_realloc"),
        "driver_" => ("driver_alloc", "driver_free", "driver_realloc"),
        "test_" => ("test_alloc", "test_free", "test_realloc"),
        _ => unreachable!("unknown alloc_util allocator {allocator}"),
    };
    let entries = [
        (alloc_name, calls.alloc),
        (free_name, calls.free),
        (realloc_name, calls.realloc),
        ("mseg_alloc", calls.mseg_alloc),
        ("mseg_dealloc", calls.mseg_dealloc),
        ("mseg_realloc", calls.mseg_realloc),
        ("sys_alloc", calls.sys_alloc),
        ("sys_free", calls.sys_free),
        ("sys_realloc", calls.sys_realloc),
    ];
    let mut list = Term::NIL;
    for (name, count) in entries.into_iter().rev() {
        list = bld_call_entry(
            builder,
            name,
            erts_alc_cc_giga_val(count),
            erts_alc_cc_val(count),
            list,
        );
    }
    list
}

// Port of erts/emulator/beam/erl_alloc_util.c:5765 (erts_alcu_sz_info), :4897 (sz_info_fix) and
// :4969 (sz_info_carriers), OTP-29.1.1.
fn instance_sizes_size(info: &AllocatorInfo, fix_types: Option<&FixTypesSnapshot>) -> usize {
    let mut hsz = 0;
    if let Some(fix) = fix_types {
        hsz += fix_types_size(fix);
    }
    hsz += sz_info_carriers_size(&info.mbcs);
    if let Some(pool) = &info.mbcs_pool {
        hsz += info_cpool_size(pool, true);
    }
    hsz += sz_info_carriers_size(&info.sbcs);
    hsz
}

// Port of erts/emulator/beam/erl_alloc_util.c:5765 (erts_alcu_sz_info), OTP-29.1.1.
fn bld_instance_sizes<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    info: &AllocatorInfo,
    fix_types: Option<&FixTypesSnapshot>,
) -> Term {
    let mut sections = Term::NIL;
    sections = bld_sz_info_carriers(builder, "sbcs", &info.sbcs, sections);
    if let Some(pool) = &info.mbcs_pool {
        sections = bld_info_cpool(builder, pool, true, sections);
    }
    sections = bld_sz_info_carriers(builder, "mbcs", &info.mbcs, sections);
    if let Some(fix) = fix_types {
        sections = bld_fix_types(builder, fix, sections);
    }
    sections
}

// Port of erts/emulator/beam/erl_alloc_util.c:4969 (sz_info_carriers), OTP-29.1.1.
fn sz_info_carriers_size(class: &AllocatorClassInfo) -> usize {
    let blocks_sz: usize = class
        .blocks
        .iter()
        .filter(|b| b.curr.size != 0 || b.max.size != 0 || b.max_ever.size != 0)
        .map(|b| {
            5 + 2
                + series4_size(
                    b.curr.size as u64,
                    b.max.size as u64,
                    b.max_ever.size as u64,
                )
        })
        .sum();
    let carriers_sz = 2 + series4_size(
        class.carriers_size as u64,
        class.carriers_size_max as u64,
        class.carriers_size_max_ever as u64,
    );
    5 + (5 + blocks_sz) + carriers_sz
}

// Port of erts/emulator/beam/erl_alloc_util.c:4969 (sz_info_carriers), OTP-29.1.1.
fn bld_sz_info_carriers<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    name: &str,
    class: &AllocatorClassInfo,
    tail: Term,
) -> Term {
    let carriers = bld_series4(
        builder,
        "carriers_size",
        class.carriers_size as u64,
        class.carriers_size_max as u64,
        class.carriers_size_max_ever as u64,
    );
    let inner = builder.cons(carriers, Term::NIL);
    let mut blocks = Term::NIL;
    for (ix, b) in class.blocks.iter().enumerate() {
        if b.curr.size == 0 && b.max.size == 0 && b.max_ever.size == 0 {
            continue;
        }
        let size = bld_series4(
            builder,
            "size",
            b.curr.size as u64,
            b.max.size as u64,
            b.max_ever.size as u64,
        );
        let size_list = builder.cons(size, Term::NIL);
        blocks = bld_kv_cons(
            builder,
            crate::atom_cache::put(ALLOCATOR_NAMES[ix]),
            size_list,
            blocks,
        );
    }
    let inner = bld_kv_cons(builder, crate::atom_cache::put("blocks"), blocks, inner);
    bld_kv_cons(builder, crate::atom_cache::put(name), inner, tail)
}

// Port of erts/emulator/beam/erl_alloc_util.c:5060 (info_cpool), OTP-29.1.1.
fn info_cpool_size(pool: &CarrierPoolStats, only_sizes: bool) -> usize {
    let blocks_sz: usize = (0..pool.blocks.len())
        .filter(|&ix| pool.blocks_size[ix] != 0 || (!only_sizes && pool.blocks[ix] != 0))
        .map(|ix| {
            let mut stats = 5 + uint_words(pool.blocks_size[ix] as u64);
            if !only_sizes {
                stats += 5 + uint_words(pool.blocks[ix] as u64);
            }
            5 + stats
        })
        .sum();
    let mut sections = (5 + blocks_sz) + (5 + uint_words(pool.carriers_size as u64));
    if !only_sizes {
        sections += 5 + uint_words(pool.carriers as u64);
        for count in [
            pool.entrance_removed,
            pool.skip_race,
            pool.skip_homecoming,
            pool.skip_not_pooled,
            pool.skip_busy,
            pool.skip_size,
            pool.fetch,
            pool.fail,
            pool.fail_pend_dealloc,
            pool.fail_shared,
            pool.fail_pooled,
        ] {
            sections += call_entry_size(erts_alc_cc_giga_val(count), erts_alc_cc_val(count));
        }
    }
    5 + sections
}

// Port of erts/emulator/beam/erl_alloc_util.c:5060 (info_cpool), OTP-29.1.1.
fn bld_info_cpool<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    pool: &CarrierPoolStats,
    only_sizes: bool,
    tail: Term,
) -> Term {
    let mut sections = Term::NIL;
    if !only_sizes {
        let calls = [
            ("entrance_removed", pool.entrance_removed),
            ("skip_race", pool.skip_race),
            ("skip_homecoming", pool.skip_homecoming),
            ("skip_not_pooled", pool.skip_not_pooled),
            ("skip_busy", pool.skip_busy),
            ("skip_size", pool.skip_size),
            ("fetch", pool.fetch),
            ("fail", pool.fail),
            ("fail_pend_dealloc", pool.fail_pend_dealloc),
            ("fail_shared", pool.fail_shared),
            ("fail_pooled", pool.fail_pooled),
        ];
        for (name, count) in calls.into_iter().rev() {
            sections = bld_call_entry(
                builder,
                name,
                erts_alc_cc_giga_val(count),
                erts_alc_cc_val(count),
                sections,
            );
        }
    }
    let carriers_size = builder.int_from_u64(pool.carriers_size as u64);
    sections = bld_kv_cons(
        builder,
        crate::atom_cache::put("carriers_size"),
        carriers_size,
        sections,
    );
    if !only_sizes {
        let carriers = builder.int_from_u64(pool.carriers as u64);
        sections = bld_kv_cons(
            builder,
            crate::atom_cache::put("carriers"),
            carriers,
            sections,
        );
    }
    let mut blocks = Term::NIL;
    for ((&nob, &bsz), name) in pool
        .blocks
        .iter()
        .zip(&pool.blocks_size)
        .zip(ALLOCATOR_NAMES)
    {
        if bsz == 0 && (nob == 0 || only_sizes) {
            continue;
        }
        let size = builder.int_from_u64(bsz as u64);
        let mut stats = bld_kv_cons(builder, crate::atom_cache::put("size"), size, Term::NIL);
        if !only_sizes {
            let count = builder.int_from_u64(nob as u64);
            stats = bld_kv_cons(builder, crate::atom_cache::put("count"), count, stats);
        }
        blocks = bld_kv_cons(builder, crate::atom_cache::put(name), stats, blocks);
    }
    sections = bld_kv_cons(builder, crate::atom_cache::put("blocks"), blocks, sections);
    bld_kv_cons(builder, crate::atom_cache::put("mbcs_pool"), sections, tail)
}

// Port of erts/emulator/beam/erl_alloc_util.c:4882-4966 (add_fix_types, sz_info_fix), OTP-29.1.1.
fn fix_types_size(fix: &FixTypesSnapshot) -> usize {
    let entries_sz: usize = fix
        .entries
        .iter()
        .map(|&(_, allocated, used)| 6 + uint_words(allocated as u64) + uint_words(used as u64))
        .sum();
    if fix.pooled {
        6 + uint_words(u64::MAX) + entries_sz
    } else {
        5 + entries_sz
    }
}

// Port of erts/emulator/beam/erl_alloc_util.c:4882-4966 (add_fix_types, sz_info_fix), OTP-29.1.1.
fn bld_fix_types<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    fix: &FixTypesSnapshot,
    tail: Term,
) -> Term {
    let mut types = Term::NIL;
    for &(name, allocated, used) in fix.entries.iter().rev() {
        let alloc_term = builder.int_from_u64(allocated as u64);
        let used_term = builder.int_from_u64(used as u64);
        let item = builder.tuple3(crate::atom_cache::put(name), alloc_term, used_term);
        types = builder.cons(item, types);
    }
    if fix.pooled {
        let mask = builder.int_from_u64(u64::MAX);
        let item = builder.tuple3(crate::atom_cache::put("fix_types"), mask, types);
        builder.cons(item, tail)
    } else {
        bld_kv_cons(builder, crate::atom_cache::put("fix_types"), types, tail)
    }
}
