//! The reply protocol used by `erlang:alloc_info/1` and `erlang:memory/0,1`.
//!
//! Port of erts/emulator/beam/erl_bif_info.c:2499 and
//! erts/emulator/beam/erl_alloc.c (erts_request_alloc_info, reply_alloc_info), OTP-29.1.1.

use super::{MemorySources, Process, VmError, badarg};
use arinsal_alloc::alloc_util::{AllocatorInfo, CarrierPoolStats, Strategy};
use arinsal_etf::OwnedTerm;
use arinsal_sched::{ErtsMiscAuxWorkArgument, ProcRef, Scheduler};
use arinsal_term::erl_term::{TagValDef, tag_val_def, tuple_arity, tuple_element};
use arinsal_term::{Term, global_atoms};
use std::sync::Arc;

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
pub(crate) fn system_info(process: &mut Process, selector: Term) -> Option<Result<Term, VmError>> {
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
            Err(VmError::TrapExport(crate::ExportTrap::new(
                export,
                vec![tuple_element(selector, 1).expect("two-element allocator selector")],
            )))
        }
        ("memory_internal" | "allocator" | "allocator_sizes", 3) => erts_request_alloc_info(
            process,
            tuple_element(selector, 1).expect("allocator request reference"),
            tuple_element(selector, 2).expect("allocator request list"),
            operation != "allocator",
            operation == "memory_internal",
        ),
        ("memory_internal" | "allocator" | "allocator_sizes", _) => Err(badarg()),
        _ => return None,
    })
}

// Port of erts/emulator/beam/erl_alloc.c (ErtsAllocInfoReq), OTP-29.1.1.
struct ErtsAllocInfoReq {
    proc: ProcRef<Process>,
    reference: OwnedTerm,
    allocators: Vec<(&'static str, Option<super::AllocatorSystemInfo>)>,
    sources: Option<MemorySources>,
    requester: usize,
    only_sizes: bool,
    internal: bool,
    scheduler: Arc<Scheduler<Process>>,
}

// Port of erts/emulator/beam/erl_alloc.c (erts_request_alloc_info), OTP-29.1.1.
fn erts_request_alloc_info(
    process: &mut Process,
    reference: Term,
    allocators: Term,
    only_sizes: bool,
    internal: bool,
) -> Result<Term, VmError> {
    let names = validate_request(reference, allocators)?;
    let reference = arinsal_term::to_owned(reference).map_err(|_| badarg())?;
    // Port of erl_alloc.c:3102 (reply_alloc_info) atom initialization. Done on
    // the caller before aux workers build replies, so the intern order matches
    // the aux-thread-then-requester order and does not race.
    super::alloc_atoms::note_memory_internal(&names, only_sizes);
    // `allocated_areas` runs after this reply is built and interns its labels then.
    // Intern them first so `atom_space` matches the bytes added to `std_alloc`.
    if internal {
        super::alloc_atoms::note_allocated_areas();
    }
    let sources = (only_sizes
        && names.iter().any(|name| {
            *name == "test_alloc" || arinsal_alloc::typed::allocator_names().contains(name)
        }))
    .then(|| MemorySources::gather(process));
    let configured = arinsal_args::active_allocator_options();
    let allocators = names
        .into_iter()
        .map(|name| (name, super::allocator_reply_spec(name, &configured)))
        .collect::<Vec<_>>();
    let scheduler = process.runtime.scheduler()?;
    let (proc, requester) = arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
        (arinsal_sched::erts_current_proc_ref(esdp), esdp.no())
    })
    .expect("allocator info BIF runs on a normal scheduler");
    let request = Arc::new(ErtsAllocInfoReq {
        proc,
        reference,
        allocators,
        sources,
        requester,
        only_sizes,
        internal,
        scheduler: Arc::clone(scheduler),
    });
    let aux_threads = arinsal_erts_process::ssi::erts_no_aux_work_threads() as usize;
    if aux_threads > 2 {
        scheduler.erts_schedule_multi_misc_aux_work_fn(
            true,
            1,
            aux_threads - 1,
            reply_alloc_info,
            Arc::clone(&request),
        );
    }
    send_alloc_info_reply(&request);
    Ok(Term::atom(arinsal_term::atoms::TRUE))
}

// Port of erts/emulator/beam/erl_alloc.c (reply_alloc_info), OTP-29.1.1.
fn reply_alloc_info(arg: ErtsMiscAuxWorkArgument) {
    let request = arg
        .downcast::<Arc<ErtsAllocInfoReq>>()
        .expect("allocator info aux work argument");
    send_alloc_info_reply(&request);
}

// The requester and the queued workers both report the allocator index of the executing thread.
// Port of erts/emulator/beam/erl_alloc.c (reply_alloc_info), OTP-29.1.1.
fn send_alloc_info_reply(request: &ErtsAllocInfoReq) {
    let ix = arinsal_alloc::thread_alloc_ix();
    let data = allocator_data_owned(
        &request.allocators,
        request.sources.as_ref(),
        ix,
        request.requester,
        request.only_sizes,
        request.internal,
    );
    let reply = OwnedTerm::Tuple(vec![
        request.reference.clone(),
        OwnedTerm::Int(ix as i64),
        data,
    ]);
    let message = super::Message::from_owned(&reply).expect("allocator info reply encodes on heap");
    let _ = request
        .scheduler
        .erts_queue_system_message(&request.proc, message);
}

// Port of erts/emulator/beam/erl_alloc.c (erts_request_alloc_info), OTP-29.1.1.
fn validate_request(reference: Term, allocators: Term) -> Result<Vec<&'static str>, VmError> {
    if tag_val_def(reference) != TagValDef::Ref || tag_val_def(allocators) != TagValDef::List {
        return Err(badarg());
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
            .ok_or_else(badarg)?;
        if names.contains(&name) {
            return Err(badarg());
        }
        names.push(name);
        Ok(())
    })
    .map_err(|_| badarg())?;
    Ok(names)
}

/// The replying thread reports its own instances. The requester also reports index zero.
// Port of erts/emulator/beam/erl_alloc.c:3102 (reply_alloc_info with `air->only_sz`), OTP-29.1.1.
fn allocator_data_owned(
    allocators: &[(&str, Option<super::AllocatorSystemInfo>)],
    sources: Option<&MemorySources>,
    ix: usize,
    requester: usize,
    only_sizes: bool,
    internal: bool,
) -> OwnedTerm {
    use OwnedTerm as O;
    let mut entries = Vec::new();
    let global_instances = ix == requester;
    for &(name, spec) in allocators {
        match name {
            "mseg_alloc" => {
                entries.push(mseg_instance_owned(ix, only_sizes));
                if global_instances {
                    entries.push(mseg_instance_owned(0, only_sizes));
                }
            }
            "erts_mmap" => {
                if global_instances {
                    entries.extend(mmap_instances_owned(only_sizes));
                }
            }
            "sys_alloc" | "alloc_util" => {
                if global_instances {
                    let info = match (name, only_sizes) {
                        ("sys_alloc", false) => owned_list(vec![super::option(
                            "options",
                            owned_list(super::sys_alloc_option_terms()),
                        )]),
                        ("alloc_util", false) => {
                            let configured = arinsal_args::active_allocator_options();
                            let (_, _, _, _, ycs, mmc, sac) =
                                super::allocator_global_settings(&configured.flags);
                            super::alloc_util_option_terms(ycs, mmc, sac)
                        }
                        _ => O::Nil,
                    };
                    entries.push(O::Tuple(vec![O::Atom(name.into()), O::Int(0), info]));
                }
            }
            _ => {
                let Some(spec) = spec.filter(|spec| {
                    spec.enabled && arinsal_alloc::typed::instance_count(name).is_some()
                }) else {
                    if global_instances {
                        entries.push(super::option(name, O::Atom("false".into())));
                    }
                    continue;
                };
                // erts conses the local instance in front of the global instance.
                let local = (spec.thread_specific && ix != 0).then_some(ix);
                let global = global_instances.then_some(0);
                for instance in local.into_iter().chain(global) {
                    let info = arinsal_alloc::typed::allocator_info(name, instance)
                        .expect("allocator instance for replying thread");
                    let details = if only_sizes {
                        let external = if instance == 0 {
                            sources
                                .expect("memory sources for requested allocator")
                                .blocks_in(name)
                        } else {
                            0
                        };
                        instance_sizes_owned(name, &info, external, internal)
                    } else {
                        instance_info_owned(name, &info, spec)
                    };
                    entries.push(O::Tuple(vec![
                        O::Atom(name.into()),
                        O::Int(instance as i64),
                        details,
                    ]));
                }
            }
        }
    }
    owned_list(entries)
}

// Port of reply_alloc_info (ERTS_ALC_INFO_A_ERTS_MMAP), erl_alloc.c, OTP-29.1.1.
fn mmap_instances_owned(only_sizes: bool) -> [OwnedTerm; 2] {
    use OwnedTerm as O;
    use arinsal_alloc::mmap::{default_mapper, literal_mapper};

    let instance = |name: &str, mapper: &arinsal_alloc::mmap::MemMapper| {
        let info = if only_sizes {
            O::Nil
        } else {
            mmap_info_owned(mapper.info())
        };
        O::Tuple(vec![
            O::Atom("erts_mmap".into()),
            O::Atom(name.into()),
            info,
        ])
    };
    let default = instance("default_mmap", default_mapper());
    let literal = instance("literal_mmap", literal_mapper());
    [literal, default]
}

// Port of erts_mmap_info, erts/emulator/sys/common/erl_mmap.c, OTP-29.1.1.
fn mmap_info_owned(info: arinsal_alloc::mmap::MmapInfo) -> OwnedTerm {
    use super::option;
    let mut groups = vec![option("options", mmap_options_owned(info.options))];
    if let Some(sc) = info.supercarrier {
        let sizes = [
            "total",
            "total_sa",
            "total_sua",
            "used",
            "used_sa",
            "used_sua",
        ];
        let segments = [
            "used",
            "max",
            "allocated",
            "reserved",
            "used_sa",
            "used_sua",
        ];
        let fields = |tags: [&str; 6], values: [usize; 6]| {
            owned_list(
                tags.into_iter()
                    .zip(values)
                    .map(|(tag, value)| option(tag, mmap_uint(value)))
                    .collect(),
            )
        };
        groups.push(option(
            "supercarrier",
            owned_list(vec![
                option("sizes", fields(sizes, sc.sizes)),
                option("free_segs", fields(segments, sc.free_segs)),
            ]),
        ));
    }
    if let Some(used) = info.os_used {
        groups.push(option(
            "os",
            owned_list(vec![option(
                "sizes",
                owned_list(vec![option("used", mmap_uint(used))]),
            )]),
        ));
    }
    owned_list(groups)
}

// Port of erts_mmap_info_options, erts/emulator/sys/common/erl_mmap.c, OTP-29.1.1.
pub(super) fn mmap_options_owned(options: arinsal_alloc::mmap::MmapOptions) -> OwnedTerm {
    use super::option;
    let mut fields = vec![option("scs", mmap_uint(options.scs))];
    if let Some(sc) = options.supercarrier {
        let boolean = |value| OwnedTerm::Atom(if value { "true" } else { "false" }.into());
        fields.extend([
            option("sco", boolean(sc.sco)),
            option("scrpm", boolean(sc.scrpm)),
            option("scrfsd", mmap_uint(sc.scrfsd)),
        ]);
    }
    owned_list(fields)
}

fn mmap_uint(value: usize) -> OwnedTerm {
    i64::try_from(value).map_or_else(
        |_| OwnedTerm::BigInt(arinsal_etf::BigInt::from_digits(vec![value as u64], false)),
        OwnedTerm::Int,
    )
}

// Port of erts/emulator/sys/common/erl_mseg.c
// (erts_mseg_info, info_memkind, info_options, info_status, info_calls), OTP-29.1.1.
fn mseg_instance_owned(index: usize, only_sizes: bool) -> OwnedTerm {
    use OwnedTerm as O;
    let info = arinsal_alloc::mseg::erts_mseg_info(index);
    let status = info.status;
    let uint = |value: u64| {
        i64::try_from(value).map_or_else(
            |_| O::BigInt(arinsal_etf::BigInt::from_digits(vec![value], false)),
            O::Int,
        )
    };
    let int = |value: usize| uint(value as u64);
    let series = |name: &str, current, max, ever| {
        O::Tuple(vec![
            O::Atom(name.into()),
            int(current),
            int(max),
            int(ever),
        ])
    };
    let pair = |name: &str, value| O::Tuple(vec![O::Atom(name.into()), value]);
    let chars =
        |value: &str| owned_list(value.bytes().map(|byte| O::Int(i64::from(byte))).collect());
    let sizes = series(
        "segments_size",
        status.size_current,
        status.size_max,
        status.size_max_ever,
    );
    let details = if only_sizes {
        owned_list(vec![sizes])
    } else {
        let status = owned_list(vec![
            pair("cached_segments", int(status.cached_segments)),
            pair("cache_hits", uint(status.cache_hits)),
            series(
                "segments",
                status.segments_current,
                status.segments_max,
                status.segments_max_ever,
            ),
            pair("segments_watermark", int(status.segments_watermark)),
            sizes,
        ]);
        let calls = info.calls;
        let calls = [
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
        let calls = owned_list(
            calls
                .into_iter()
                .map(|(name, count)| {
                    O::Tuple(vec![
                        O::Atom(name.into()),
                        uint(count.giga),
                        O::Int(i64::from(count.count)),
                    ])
                })
                .collect(),
        );
        let config = info.config;
        owned_list(vec![
            pair("version", chars(info.version)),
            pair(
                "options",
                owned_list(vec![
                    pair("amcbf", int(config.absolute_bad_fit)),
                    pair("rmcbf", int(config.relative_bad_fit)),
                    pair("mcs", int(config.max_cache_size)),
                ]),
            ),
            pair(
                "memkind",
                owned_list(vec![
                    pair("name", chars("all memory")),
                    pair("status", status),
                    pair("calls", calls),
                ]),
            ),
        ])
    };
    O::Tuple(vec![O::Atom("mseg_alloc".into()), int(index), details])
}

/// Full allocator information uses one snapshot of the owner's class and call counters.
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_info), OTP-29.1.1.
fn instance_info_owned(
    allocator: &str,
    info: &AllocatorInfo,
    mut spec: super::AllocatorSystemInfo,
) -> OwnedTerm {
    // erl_alloc.c (start_au_allocator): the shared temp_alloc instances use GoodFit.
    let global =
        info.instance == 0 || (allocator == "temp_alloc" && info.strategy == Strategy::GoodFit);
    let (strategy_version, util_version) = info.version;
    spec.sbct = info.options.sbct as u64;
    let mut sections = vec![
        owned_tuple(vec![
            OwnedTerm::Atom("versions".into()),
            super::owned_text(strategy_version),
            super::owned_text(util_version),
        ]),
        super::option(
            "options",
            super::allocator_options(&spec, global, Some(&info.options)),
        ),
    ];
    if allocator == "fix_alloc" && info.mbcs_pool.is_none() {
        sections.push(fix_types_owned(info.instance, false));
    }
    sections.push(super::option(
        "mbcs",
        super::allocator_class_info(allocator, &info.mbcs),
    ));
    if let Some(pool) = &info.mbcs_pool {
        sections.push(pool_info_owned(allocator, pool, false));
    }
    sections.push(super::option(
        "sbcs",
        super::allocator_class_info(allocator, &info.sbcs),
    ));
    sections.push(super::option(
        "calls",
        super::allocator_calls_info(allocator, &info.call_counts),
    ));
    owned_list(sections)
}

/// `erts_alcu_sz_info` of one instance: fixed-size types, then the `mbcs`, `mbcs_pool` and
/// `sbcs` carrier classes with their block and carrier sizes.
// Port of erts/emulator/beam/erl_alloc_util.c:5765 (erts_alcu_sz_info), :4897 (sz_info_fix) and
// :4969 (sz_info_carriers), OTP-29.1.1. `external` are the bytes Arinsal keeps outside this
// allocator that erts allocates from it.
fn instance_sizes_owned(
    allocator: &str,
    info: &AllocatorInfo,
    external: u64,
    internal: bool,
) -> OwnedTerm {
    use arinsal_alloc::alloc_util::AllocatorClassInfo;
    let class = |name: &str, class: &AllocatorClassInfo, external: u64| {
        let size = |current: usize, max: usize, max_ever: usize| {
            owned_tuple(vec![
                OwnedTerm::Atom("size".into()),
                OwnedTerm::Int(current as i64 + external as i64),
                OwnedTerm::Int(max as i64 + external as i64),
                OwnedTerm::Int(max_ever as i64 + external as i64),
            ])
        };
        let blocks = if class.blocks_size == 0
            && class.blocks_size_max == 0
            && class.blocks_size_max_ever == 0
            && external == 0
        {
            owned_list(Vec::new())
        } else {
            owned_list(vec![owned_tuple(vec![
                OwnedTerm::Atom(allocator.into()),
                owned_list(vec![size(
                    class.blocks_size,
                    class.blocks_size_max,
                    class.blocks_size_max_ever,
                )]),
            ])])
        };
        let carriers = owned_tuple(vec![
            OwnedTerm::Atom("carriers_size".into()),
            OwnedTerm::Int(class.carriers_size as i64),
            OwnedTerm::Int(class.carriers_size_max as i64),
            OwnedTerm::Int(class.carriers_size_max_ever as i64),
        ]);
        owned_tuple(vec![
            OwnedTerm::Atom(name.into()),
            owned_list(vec![
                owned_tuple(vec![OwnedTerm::Atom("blocks".into()), blocks]),
                carriers,
            ]),
        ])
    };
    let mut sections = Vec::new();
    if allocator == "fix_alloc" && (internal || info.mbcs_pool.is_none()) {
        sections.push(fix_types_owned(info.instance, info.mbcs_pool.is_some()));
    }
    sections.push(class("mbcs", &info.mbcs, external));
    if let Some(pool) = &info.mbcs_pool {
        sections.push(pool_info_owned(allocator, pool, true));
    }
    sections.push(class("sbcs", &info.sbcs, 0));
    owned_list(sections)
}

// Port of erts/emulator/beam/erl_alloc_util.c (info_cpool), OTP-29.1.1.
fn pool_info_owned(allocator: &str, pool: &CarrierPoolStats, only_sizes: bool) -> OwnedTerm {
    use OwnedTerm as O;
    let mut blocks = Vec::new();
    if pool.blocks_size != 0 || (!only_sizes && pool.blocks != 0) {
        let mut stats = Vec::new();
        if !only_sizes {
            stats.push(super::option("count", O::Int(pool.blocks as i64)));
        }
        stats.push(super::option("size", O::Int(pool.blocks_size as i64)));
        blocks.push(super::option(allocator, owned_list(stats)));
    }
    let mut sections = vec![super::option("blocks", owned_list(blocks))];
    if !only_sizes {
        sections.push(super::option("carriers", O::Int(pool.carriers as i64)));
    }
    sections.push(super::option(
        "carriers_size",
        O::Int(pool.carriers_size as i64),
    ));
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
        sections.extend(calls.into_iter().map(|(name, count)| {
            owned_tuple(vec![
                O::Atom(name.into()),
                O::Int(count.giga as i64),
                O::Int(i64::from(count.count)),
            ])
        }));
    }
    super::option("mbcs_pool", owned_list(sections))
}

/// The `fix_types` entry from fix_alloc's per-type counters.
// Port of erts/emulator/beam/erl_alloc_util.c (sz_info_fix, add_fix_types), OTP-29.1.1.
fn fix_types_owned(instance: usize, pooled: bool) -> OwnedTerm {
    use OwnedTerm as O;
    use arinsal_alloc::typed::{ErtsAlcType, fix_bytes};
    // Follow erl_alloc.types declaration order. ALLOC-FIX-TYPES-1 tracks the missing owners.
    let types = [
        ("proc", ErtsAlcType::PROC),
        ("msg_ref", ErtsAlcType::MSG_REF),
        ("ll_ptimer", ErtsAlcType::LL_PTIMER),
        ("hl_ptimer", ErtsAlcType::HL_PTIMER),
        ("bif_timer", ErtsAlcType::BIF_TIMER),
        ("magic_indirection", ErtsAlcType::MINDIRECTION),
        ("process_signal_queue_buffers", ErtsAlcType::SIGQ_BUFFERS),
        ("sl_thr_q_element", ErtsAlcType::THR_Q_EL_SL),
        ("monitor", ErtsAlcType::MONITOR),
        ("link", ErtsAlcType::LINK),
    ];
    let types = owned_list(
        types
            .into_iter()
            .map(|(name, allocation_type)| {
                let (allocated, used) =
                    fix_bytes(allocation_type, instance).expect("registered fixed-size type");
                let uint = |bytes: usize| {
                    i64::try_from(bytes)
                        .map(O::Int)
                        .unwrap_or_else(|_| O::BigInt(arinsal_etf::BigInt::from(bytes as u64)))
                };
                owned_tuple(vec![O::Atom(name.into()), uint(allocated), uint(used)])
            })
            .collect(),
    );
    if pooled {
        owned_tuple(vec![
            O::Atom("fix_types".into()),
            O::BigInt(arinsal_etf::BigInt::from(u64::MAX)),
            types,
        ])
    } else {
        super::option("fix_types", types)
    }
}

fn owned_tuple(fields: Vec<OwnedTerm>) -> OwnedTerm {
    OwnedTerm::Tuple(fields)
}

fn owned_list(elements: Vec<OwnedTerm>) -> OwnedTerm {
    OwnedTerm::List {
        elems: elements,
        tail: Box::new(OwnedTerm::Nil),
    }
}
