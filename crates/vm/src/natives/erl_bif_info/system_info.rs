//! `system_info_1` and `info_1_tuple`: one dispatcher over the selector, as erl_bif_info.c has
//! it; the items whose data another erts file owns call that file's builder.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (system_info_1, info_1_tuple), OTP-29.1.1.

use crate::erl_map::{bld_flatmap, flatmap_words};
use crate::natives::bif::{erts_bif_prep_error, erts_bif_prep_trap_ret};
use crate::natives::erl_alloc;
use crate::utils::{bld_bytes_list, bld_char_list, bld_kv_cons, non_neg};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::erl_term::{tuple_arity, tuple_element};
use arinsal_term::exc::EXC_BADARG;
use arinsal_term::{
    HeapAlloc, HeapReservation, ProcessHeapHandle, Term, TermBuilder, atoms,
    erts_is_atom_utf8_bytes, global_atoms,
};
use std::sync::atomic::Ordering::Relaxed;

/// `system_info/1`.
// Port of erts/emulator/beam/erl_bif_info.c:2773 (system_info_1), OTP-29.1.1.
pub(crate) extern "C" fn system_info_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [selector] = crate::bif_table::bif_args::<1>(reg);
    system_info(p, selector).word()
}

/// The body of `system_info_1`: the `BIF_ARG_1 == am_*` / `ERTS_IS_ATOM_STR` chain in the C
/// order; a tuple goes to `info_1_tuple`, anything unmatched is `badarg`.
// Port of erts/emulator/beam/erl_bif_info.c:2773-3633 (system_info_1), OTP-29.1.1.
pub(crate) fn system_info(p: &mut crate::CP<'_>, arg1: Term) -> Term {
    // Port of HAllocX/erts_heap_alloc: BIF heap allocation moves to a heap fragment if the
    // young heap cannot fit the next object.
    fn hp<'a>(p: &'a mut crate::CP<'_>) -> HeapReservation<'a, crate::ProcessHeap> {
        HeapReservation::new(p.heap_mut(), 0)
    }
    let am = Term::atom;
    let true_false = |value: bool| am(if value { atoms::TRUE } else { atoms::FALSE });
    let is_str = |text: &str| erts_is_atom_utf8_bytes(text.as_bytes(), arg1);
    if let Some(arity) = tuple_arity(arg1) {
        info_1_tuple(p, arg1, arity)
    } else if arg1 == am(atoms::SCHEDULER_ID) {
        // `erts_proc_sched_data(BIF_P)->no`.
        let scheduler_id = crate::erts_proc_sched_data(p, |_, esdp| esdp.no())
            .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)");
        Term::make_small(scheduler_id as i64)
    } else if arg1 == am(atoms::COMPAT_REL) {
        Term::make_small(i64::from(crate::erl_init::ERTS_COMPAT_REL.load(Relaxed)))
    } else if arg1 == am(atoms::MULTI_SCHEDULING) {
        let msb = crate::erts_is_multi_scheduling_blocked();
        am(if msb == 0 {
            atoms::ENABLED
        } else if msb > 0 {
            atoms::BLOCKED
        } else {
            atoms::BLOCKED_NORMAL
        })
    } else if arg1 == am(atoms::BUILD_TYPE) || arg1 == am(atoms::EMU_TYPE) {
        atom(env!("ARINSAL_BUILD_TYPE"))
    } else if arg1 == am(atoms::EMU_FLAVOR) {
        // `#if defined(BEAMASM)`: `ERTS_DECL_AM(jit)`.
        atom("jit")
    } else if arg1 == am(atoms::TIME_OFFSET) {
        atom(crate::erl_time_sup::erts_time_offset_state().as_atom_str())
    } else if is_str("os_monotonic_time_source") {
        bld_monotonic_time_source(&mut hp(p))
    } else if is_str("os_system_time_source") {
        bld_system_time_source(&mut hp(p))
    } else if is_str("time_correction") {
        true_false(crate::erl_time_sup::erts_has_time_correction())
    } else if is_str("start_time") {
        signed(
            &mut hp(p),
            crate::erl_time_sup::erts_get_monotonic_start_time(),
        )
    } else if is_str("end_time") {
        signed(
            &mut hp(p),
            crate::erl_time_sup::erts_get_monotonic_end_time(),
        )
    } else if is_str("time_warp_mode") {
        atom(crate::erl_time_sup::erts_time_warp_mode().as_atom_str())
    } else if arg1 == am(atoms::OUTSTANDING_SYSTEM_REQUESTS_LIMIT) {
        integer(
            &mut hp(p),
            crate::natives::code::erts_get_outstanding_system_requests_limit(),
        )
    } else if arg1 == am(atoms::ALLOCATED_AREAS) {
        erl_alloc::erts_allocated_areas(p)
    } else if is_str("hipe_architecture") {
        am(atoms::UNDEFINED)
    } else if arg1 == am(atoms::TRACE_CONTROL_WORD) {
        crate::natives::erl_db_util::db_get_trace_control_word()
    } else if is_str("ets_realloc_moves") {
        true_false(crate::db::ERTS_ETS_REALLOC_ALWAYS_MOVES.load(Relaxed))
    } else if is_str("ets_always_compress") {
        true_false(crate::db::ERTS_ETS_ALWAYS_COMPRESS.load(Relaxed))
    } else if is_str("snifs") {
        build_snifs_term(&mut hp(p))
    } else if arg1 == am(atoms::SEQUENTIAL_TRACER) {
        crate::seq_trace::system_tracer_info(p)
    } else if arg1 == am(atoms::GARBAGE_COLLECTION) {
        let rows = [
            (atoms::FULLSWEEP_AFTER, fullsweep_after()),
            (atoms::MIN_HEAP_SIZE, min_heap_size()),
            (atoms::MIN_BIN_VHEAP_SIZE, min_bin_vheap_size()),
            (
                atoms::MAX_HEAP_SIZE,
                crate::erl_init::H_MAX_SIZE.load(Relaxed) as i64,
            ),
        ];
        let mut hp = HeapReservation::new(p.heap_mut(), rows.len() * (3 + 2));
        let mut res = Term::NIL;
        for (key, value) in rows {
            let tup = tuple(&mut hp, &[am(key), Term::make_small(value)]);
            res = TermBuilder::new(&mut hp).cons(tup, res);
        }
        res
    } else if arg1 == am(atoms::FULLSWEEP_AFTER) {
        tuple2(p, atoms::FULLSWEEP_AFTER, fullsweep_after())
    } else if arg1 == am(atoms::MIN_HEAP_SIZE) {
        tuple2(p, atoms::MIN_HEAP_SIZE, min_heap_size())
    } else if arg1 == am(atoms::MAX_HEAP_SIZE) {
        let mut factory = arinsal_term::HeapFactory::proc_init(p.heap_mut());
        let res = crate::erl_gc::erts_max_heap_size_map(
            &mut factory,
            p.heap_mut(),
            crate::erl_gc::max_heap_size(),
        );
        factory.close(p.heap_mut());
        res
    } else if arg1 == am(atoms::MIN_BIN_VHEAP_SIZE) {
        tuple2(p, atoms::MIN_BIN_VHEAP_SIZE, min_bin_vheap_size())
    } else if arg1 == am(atoms::PROCESS_COUNT) {
        non_neg(p, process_count() as u64)
    } else if arg1 == am(atoms::PROCESS_LIMIT) {
        integer(
            &mut hp(p),
            u64::from(arinsal_term::ptab::process_table_layout().max()),
        )
    } else if arg1 == am(atoms::PORT_COUNT) {
        non_neg(p, crate::port::erts_port().erts_ptab_count() as u64)
    } else if arg1 == am(atoms::PORT_LIMIT) {
        integer(
            &mut hp(p),
            u64::from(arinsal_term::ptab::port_table_layout().max()),
        )
    } else if arg1 == am(atoms::INFO)
        || arg1 == am(atoms::PROCS)
        || arg1 == am(atoms::LOADED)
        || arg1 == am(atoms::DIST)
    {
        // The `erts_print_*` text of a dsbuf, as a binary.
        // "Need to be the only thread running...": MAIN released and `current_process = NULL`
        // while thread progress is blocked, for every one of the four reports.
        let mut dump = Vec::new();
        crate::erl_process::erts_info_dump_blocked(p, || {
            if arg1 == am(atoms::INFO) {
                crate::r#break::info(&mut dump);
            } else if arg1 == am(atoms::PROCS) {
                crate::r#break::process_info(&mut dump);
            } else if arg1 == am(atoms::LOADED) {
                crate::r#break::loaded(&mut dump);
            } else {
                dump = crate::dist::distribution_info();
            }
        });
        info_dsbuf(p, &dump)
    } else if arg1 == am(atoms::ASYNC_DIST) {
        // `erts_default_spo_flags & SPO_ASYNC_DIST` (+pad).
        true_false(
            crate::erl_process::ERTS_DEFAULT_SPO_FLAGS.load(Relaxed)
                & crate::erl_process::SPO_ASYNC_DIST
                != 0,
        )
    } else if is_str("dist_ctrl") {
        dist_ctrl_info(p)
    } else if arg1 == am(atoms::SYSTEM_VERSION) {
        string(&mut hp(p), &erts_print_system_version())
    } else if arg1 == am(atoms::SYSTEM_ARCHITECTURE) {
        // erts/emulator/utils/make_version:74 (ERLANG_ARCHITECTURE).
        string(&mut hp(p), env!("ARINSAL_SYSTEM_ARCHITECTURE"))
    } else if arg1 == am(atoms::OS_TYPE) {
        arinsal_term::global_os_type()
    } else if arg1 == am(atoms::ALLOCATOR) {
        erl_alloc::erts_allocator_options(p)
    } else if arg1 == am(atoms::THREAD_POOL_SIZE) {
        non_neg(p, crate::drv::erts_async_max_threads() as u64)
    } else if arg1 == am(atoms::ALLOC_UTIL_ALLOCATORS) {
        erl_alloc::erts_alloc_util_allocators(p)
    } else if arg1 == am(atoms::OS_VERSION) {
        arinsal_term::global_os_version()
    } else if arg1 == am(atoms::VERSION) {
        string(&mut hp(p), env!("ARINSAL_ERTS_VERSION"))
    } else if arg1 == am(atoms::MACHINE) {
        string(&mut hp(p), "BEAM")
    // The C chain's second `am_garbage_collection` branch (`am_generational`) is never
    // reached; `am_instruction_counts` needs ERTS_OPCODE_COUNTER_SUPPORT, off in OTP builds.
    } else if arg1 == am(atoms::WORDSIZE) {
        Term::make_small(std::mem::size_of::<Term>() as i64)
    } else if arg1 == am(atoms::ENDIAN) {
        am(if cfg!(target_endian = "little") {
            atoms::LITTLE
        } else {
            atoms::BIG
        })
    } else if arg1 == am(atoms::HEAP_SIZES) {
        crate::erl_gc::erts_heap_sizes(p)
    } else if arg1 == am(atoms::HEAP_TYPE) {
        am(atoms::PRIVATE)
    } else if is_str("cpu_topology") {
        // Traps to `erlang:format_cpu_topology/1` with the internal term of the used
        // topology.
        let res = crate::natives::erl_cpu_topology::erts_get_cpu_topology_term(p, am(atoms::USED));
        erts_bif_prep_trap_ret(
            p,
            crate::natives::bif::erts_format_cpu_topology_trap(),
            &[res],
        )
    } else if is_str("update_cpu_info") {
        atom(
            if crate::natives::erl_cpu_topology::erts_update_cpu_info() {
                "changed"
            } else {
                "unchanged"
            },
        )
    } else if arg1 == am(atoms::THREADS) {
        am(atoms::TRUE)
    } else if arg1 == am(atoms::CREATION) {
        non_neg(p, u64::from(crate::node_tables::this_node().1))
    } else if arg1 == am(atoms::BREAK_IGNORED) {
        true_false(crate::erl_init::IGNORE_BREAK.load(Relaxed))
    } else if is_str("logical_processors") {
        logical_processors(
            p,
            crate::natives::erl_cpu_topology::erts_get_logical_processors().ncpu,
        )
    } else if is_str("logical_processors_online") {
        logical_processors(
            p,
            crate::natives::erl_cpu_topology::erts_get_logical_processors().ncpuonln,
        )
    } else if is_str("logical_processors_available") {
        logical_processors(
            p,
            crate::natives::erl_cpu_topology::erts_get_logical_processors().ncpuavail,
        )
    } else if is_str("cpu_quota") {
        logical_processors(
            p,
            crate::natives::erl_cpu_topology::erts_get_logical_processors().ncpuquota,
        )
    } else if is_str("otp_release") {
        string(&mut hp(p), env!("ARINSAL_OTP_RELEASE"))
    } else if is_str("driver_version") {
        crate::ddll::text_term(
            p,
            &format!(
                "{}.{}",
                crate::drv::layout::ERL_DRV_EXTENDED_MAJOR_VERSION,
                crate::drv::layout::ERL_DRV_EXTENDED_MINOR_VERSION
            ),
        )
    } else if is_str("nif_version") {
        crate::ddll::text_term(p, "2.18")
    } else if is_str("smp_support") {
        am(atoms::TRUE)
    } else if is_str("scheduler_bind_type") {
        crate::natives::erl_cpu_topology::erts_bound_schedulers_term()
    } else if is_str("scheduler_bindings") {
        let bindings =
            crate::erts_proc_sched_data_ref(p.process(), crate::erts_get_schedulers_binds)
                .expect("system_info runs on a scheduler");
        let values = bindings
            .into_iter()
            .map(|cpu| cpu.map_or_else(|| atom("unbound"), |cpu| Term::make_small(cpu as i64)))
            .collect::<Vec<_>>();
        crate::utils::tuple(p, &values)
    } else if is_str("constant_pool_support") {
        am(atoms::TRUE)
    } else if is_str("schedulers") || is_str("schedulers_total") {
        non_neg(p, crate::erts_no_schedulers() as u64)
    } else if is_str("schedulers_state") {
        let [total, online, active] = crate::erts_schedulers_state()[0];
        crate::utils::tuple(
            p,
            &[
                Term::make_small(total as i64),
                Term::make_small(online as i64),
                Term::make_small(active as i64),
            ],
        )
    } else if is_str("all_schedulers_state") {
        all_schedulers_state(p)
    } else if is_str("schedulers_online") {
        Term::make_small(crate::erts_schedulers_state()[0][1] as i64)
    } else if is_str("schedulers_active") {
        Term::make_small(crate::erts_schedulers_state()[0][2] as i64)
    } else if is_str("dirty_cpu_schedulers") {
        Term::make_small(crate::erts_schedulers_state()[1][0] as i64)
    } else if is_str("dirty_cpu_schedulers_online") {
        Term::make_small(crate::erts_schedulers_state()[1][1] as i64)
    } else if is_str("dirty_io_schedulers") {
        Term::make_small(crate::erts_schedulers_state()[2][0] as i64)
    } else if is_str("run_queues") {
        // `erts_no_run_queues`: one run queue per normal scheduler.
        non_neg(p, crate::erts_no_schedulers() as u64)
    } else if is_str("port_parallelism") {
        true_false(crate::port::ERTS_PORT_PARALLELISM.load(Relaxed))
    } else if is_str("c_compiler_used") {
        c_compiler_used(&mut hp(p))
    } else if is_str("context_reductions") {
        // CONTEXT_REDS.
        integer(&mut hp(p), 4000)
    } else if is_str("kernel_poll") {
        // `#if ERTS_ENABLE_KERNEL_POLL`.
        true_false(env!("ARINSAL_KERNEL_POLL") == "true")
    } else if is_str("lock_checking") || is_str("lock_counting") || is_str("debug_compiled") {
        // ERTS_ENABLE_LOCK_CHECK, ERTS_ENABLE_LOCK_COUNT and DEBUG are off in OTP builds.
        am(atoms::FALSE)
    } else if is_str("check_io") {
        crate::check_io::erts_check_io_info(p)
    } else if is_str("multi_scheduling_blockers") {
        if crate::erts_no_schedulers() == 1 {
            Term::NIL
        } else {
            crate::erts_multi_scheduling_blockers(p, false)
        }
    } else if is_str("normal_multi_scheduling_blockers") {
        if crate::erts_no_schedulers() == 1 {
            Term::NIL
        } else {
            crate::erts_multi_scheduling_blockers(p, true)
        }
    } else if is_str("modified_timing_level") {
        crate::erl_init::modified_timing_level()
            .and_then(|level| Term::small(i64::from(level)))
            .unwrap_or_else(|| am(atoms::UNDEFINED))
    } else if is_str("port_tasks") {
        am(atoms::TRUE)
    } else if is_str("io_thread") {
        am(atoms::FALSE)
    } else if is_str("scheduling_statistics") {
        crate::natives::erl_process::erts_sched_stat_term(p, false)
    } else if is_str("total_scheduling_statistics") {
        crate::natives::erl_process::erts_sched_stat_term(p, true)
    } else if is_str("taints") {
        crate::natives::erl_nif::erts_nif_taints(p)
    } else if is_str("reader_groups_map") {
        crate::natives::erl_cpu_topology::reader_groups_map(p)
    } else if is_str("decentralized_counter_groups_map") {
        crate::natives::erl_cpu_topology::decentralized_counter_groups_map(p)
    } else if is_str("dist_buf_busy_limit") {
        // `erts_dist_buf_busy_limit` in bytes (+zdbbl, set before the node is alive).
        non_neg(p, crate::dist::erts_dist_buf_busy_limit() as u64)
    } else if is_str("delayed_node_table_gc") {
        // erl_node_tables.c (erts_delayed_node_table_gc): the live delay, which
        // `erts_debug:set_internal_state(node_tab_delayed_delete, _)` changes.
        match crate::node_tables::delayed_node_table_gc() {
            crate::node_tables::NODE_TAB_DELAY_GC_INFINITY => am(atoms::INFINITY),
            secs => non_neg(p, secs),
        }
    } else if is_str("ethread_info") {
        ethread_info(p)
    } else if is_str("ethread_used_tse") {
        // erts/lib_src/common/ethr_aux.c (ethr_no_used_tse).
        non_neg(p, arinsal_thr_progress::ethread::ethr_no_used_tse() as u64)
    } else if is_str("emu_args") {
        emu_args(p)
    } else if is_str("beam_jump_table") {
        // The loaded select instructions use jump-table dispatch.
        am(atoms::TRUE)
    } else if is_str("dynamic_trace") {
        // No USE_DTRACE / USE_SYSTEMTAP / USE_LTTNG.
        am(atoms::NONE)
    } else if is_str("dynamic_trace_probes") {
        // No USE_VM_PROBES.
        am(atoms::FALSE)
    } else if is_str("thread_progress") {
        crate::thread_progress_debug_print_state();
        am(atoms::TRUE)
    } else if arg1 == am(atoms::MESSAGE_QUEUE_DATA) {
        am(
            if crate::erl_process::ERTS_DEFAULT_SPO_FLAGS.load(Relaxed)
                & crate::erl_process::SPO_OFF_HEAP_MSGQ
                != 0
            {
                atoms::OFF_HEAP
            } else {
                atoms::ON_HEAP
            },
        )
    } else if is_str("compile_info") {
        compile_info(p)
    } else if is_str("ets_limit") {
        integer(&mut hp(p), crate::db::erts_db_get_max_tabs() as u64)
    } else if is_str("ets_count") {
        non_neg(
            p,
            crate::erl_process::erts_scheduler_if_started()
                .map(|scheduler| scheduler.erts_ets_table_count())
                .unwrap_or(0) as u64,
        )
    } else if is_str("atom_limit") {
        non_neg(p, global_atoms().limit() as u64)
    } else if is_str("atom_count") {
        non_neg(p, global_atoms().len() as u64)
    } else if is_str("tolerant_timeofday") {
        if crate::erl_time_sup::erts_has_time_correction()
            && crate::erl_time_sup::erts_time_offset_state()
                == crate::erl_time_sup::ErtsTimeOffsetState::Final
        {
            am(atoms::ENABLED)
        } else {
            am(atoms::DISABLED)
        }
    } else if is_str("eager_check_io") {
        am(atoms::TRUE)
    } else if is_str("literal_test") {
        // ERTS_HAVE_IS_IN_LITERAL_RANGE on ARCH_64: `DECL_AM(range)`.
        atom("range")
    } else if is_str("system_logger") {
        crate::erl_trace::erts_get_system_logger()
    } else if is_str("max_integer") {
        max_integer(p)
    } else if is_str("halt_flush_timeout") {
        Some(crate::erl_init::ERTS_HALT_FLUSH_TIMEOUT.load(Relaxed))
            .filter(|timeout| *timeout >= 0)
            .and_then(Term::small)
            .unwrap_or_else(|| am(atoms::INFINITY))
    } else if is_str("embedded_3pps") {
        embedded_3pps(p)
    } else {
        erts_bif_prep_error(p, EXC_BADARG)
    }
}

/// `make_small(no)` of a positive processor count, else `unknown`.
// Port of erts/emulator/beam/erl_bif_info.c:3192-3231 (system_info_1: logical_processors*,
// cpu_quota), OTP-29.1.1.
fn logical_processors(p: &mut crate::CP<'_>, no: i32) -> Term {
    if no > 0 {
        non_neg(p, no as u64)
    } else {
        atom("unknown")
    }
}

/// `build_snifs_term`: `{Module, Name, Arity}` of every BIF whose module is not dotted.
// Port of erts/emulator/beam/erl_bif_info.c (build_snifs_term), OTP-29.1.1.
fn build_snifs_term<H: HeapAlloc + ?Sized>(heap: &mut H) -> Term {
    let mut list = Term::NIL;
    for bif in &crate::bif_table::BIF_TABLE {
        let module = bif.module.as_atom().expect("BIF module atom");
        if !arinsal_term::atoms::PREDEFINED[module.0 as usize].contains('.') {
            let entry = tuple(
                heap,
                &[
                    bif.module,
                    bif.name,
                    Term::small(i64::from(bif.arity)).expect("small arity"),
                ],
            );
            list = TermBuilder::new(heap).cons(entry, list);
        }
    }
    list
}

/// The tuple selectors of `system_info_1`: the allocator requests and traps, `wordsize` and the
/// cpu topology terms.
// Port of erts/emulator/beam/erl_bif_info.c:2490-2622 (info_1_tuple), OTP-29.1.1.
fn info_1_tuple(p: &mut crate::CP<'_>, selector: Term, arity: usize) -> Term {
    use crate::natives::erl_alloc::alloc_info;
    let tp = |ix: usize| {
        tuple_element(selector, ix).expect("info_1_tuple reads elements below the tuple arity")
    };
    let am = Term::atom;
    // `sel = *tp++`: `{}` has no selector and matches no branch.
    let Some(sel) = tuple_element(selector, 0) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    if sel == am(atoms::MEMORY_INTERNAL) {
        if arity == 3 {
            return alloc_info::erts_request_alloc_info(p, tp(1), tp(2), true, true);
        }
    } else if sel == am(atoms::ALLOCATOR_SIZES) {
        match arity {
            2 => return erts_bif_prep_trap_ret(p, alloc_info::alloc_sizes_export(), &[tp(1)]),
            3 => return alloc_info::erts_request_alloc_info(p, tp(1), tp(2), true, false),
            _ => {}
        }
    } else if sel == am(atoms::WORDSIZE) && arity == 2 {
        if tp(1) == am(atoms::INTERNAL) {
            return Term::make_small(std::mem::size_of::<Term>() as i64);
        }
        if tp(1) == am(atoms::EXTERNAL) {
            return Term::make_small(std::mem::size_of::<usize>() as i64);
        }
    } else if sel == am(atoms::ALLOCATOR) {
        match arity {
            2 => return erts_bif_prep_trap_ret(p, alloc_info::alloc_info_export(), &[tp(1)]),
            3 => return alloc_info::erts_request_alloc_info(p, tp(1), tp(2), false, false),
            _ => {}
        }
    } else if erts_is_atom_utf8_bytes(b"internal_cpu_topology", sel) && arity == 2 {
        // erts returns the term as is: `THE_NON_VALUE` for a bad type, with `freason` unset.
        return crate::natives::erl_cpu_topology::erts_get_cpu_topology_term(p, tp(1));
    } else if erts_is_atom_utf8_bytes(b"cpu_topology", sel) && arity == 2 {
        let res = crate::natives::erl_cpu_topology::erts_get_cpu_topology_term(p, tp(1));
        if !res.is_non_value() {
            return erts_bif_prep_trap_ret(
                p,
                crate::natives::bif::erts_format_cpu_topology_trap(),
                &[res],
            );
        }
    } else if erts_is_atom_utf8_bytes(b"memory_checker", sel) {
        // No VALGRIND / ADDRESS_SANITIZER: only `test_leak` answers.
        if arity == 2 && erts_is_atom_utf8_bytes(b"test_leak", tp(1)) {
            return am(atoms::OK);
        }
    }
    // badarg:
    erts_bif_prep_error(p, EXC_BADARG)
}

fn fullsweep_after() -> i64 {
    i64::from(crate::erl_init::ERTS_MAX_GEN_GCS.load(Relaxed))
}

fn min_heap_size() -> i64 {
    i64::from(crate::erl_init::H_MIN_SIZE.load(Relaxed))
}

fn min_bin_vheap_size() -> i64 {
    i64::from(crate::erl_init::BIN_VH_MIN_SIZE.load(Relaxed))
}

fn tuple2(p: &mut crate::CP<'_>, key: arinsal_term::Atom, value: i64) -> Term {
    let mut hp = HeapReservation::new(p.heap_mut(), 3);
    tuple(&mut hp, &[Term::atom(key), Term::make_small(value)])
}

/// The `erts_print_*` text a `system_info(info | procs | loaded | dist)` dsbuf holds, as the
/// binary `erts_create_info_dsbuf` callers return.
// Port of erts/emulator/beam/erl_bif_info.c:2950-2979, OTP-29.1.1.
fn info_dsbuf(p: &mut crate::CP<'_>, text: &[u8]) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).new_binary_from_data(text)
}

/// `all_schedulers_state`: `{Type, Total, Online, Active}` of each scheduler type that exists.
// Port of erts/emulator/beam/erl_bif_info.c:3283-3330 (system_info_1 all_schedulers_state),
// OTP-29.1.1.
fn all_schedulers_state(p: &mut crate::CP<'_>) -> Term {
    let states = crate::erts_schedulers_state();
    let [dirty_cpu, dirty_io] = [states[1][0], states[2][0]];
    let count = 1 + usize::from(dirty_cpu != 0) + usize::from(dirty_io != 0);
    let mut hp = HeapReservation::new(p.heap_mut(), count * 7);
    let mut builder = TermBuilder::new(&mut hp);
    let mut result = Term::NIL;
    for (kind, [total, online, active]) in ["normal", "dirty_cpu", "dirty_io"]
        .into_iter()
        .zip(states)
        .rev()
    {
        if total != 0 {
            let state = builder.tuple4(
                crate::atom_cache::put(kind),
                Term::make_small(total as i64),
                Term::make_small(online as i64),
                Term::make_small(active as i64),
            );
            result = builder.cons(state, result);
        }
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    result
}

/// `erts_print_system_version(to, arg, c_p)`: the `system_version` line, shared by
/// `erlang:system_info(system_version)` and the crash dump header.
// Port of erts/emulator/beam/erl_bif_info.c:492 (erts_print_system_version), OTP-29.1.1.
pub(crate) fn erts_print_system_version() -> String {
    let [
        [total, online, _],
        [dirty_cpu, dirty_online, _],
        [dirty_io, _, _],
    ] = crate::erts_schedulers_state();
    let async_threads = crate::drv::erts_async_max_threads();
    format!(
        "Erlang/OTP {} [erts-{}] [arinsal {}] [{}-bit] [smp:{total}:{online}] [ds:{dirty_cpu}:{dirty_online}:{dirty_io}] [async-threads:{async_threads}] [{jit}]\n",
        env!("ARINSAL_OTP_RELEASE"),
        env!("ARINSAL_ERTS_VERSION"),
        crate::ARINSAL_VERSION,
        std::mem::size_of::<usize>() * 8,
        jit = system_version_jit_tag()
    )
}

/// JIT tag of `erts_system_version`: `NATIVE_ERLANG_STACK` prints `[jit:ns%s]`, ARM `[jit%s]`.
/// `%s` is `:fp` when `erts_frame_layout == ERTS_FRAME_LAYOUT_FP_RA`.
// Port of erts/emulator/beam/erl_bif_info.c:115-120 and :521, OTP-29.1.1.
fn system_version_jit_tag() -> &'static str {
    // x86-64 erts defines `NATIVE_ERLANG_STACK` and appends `:fp` under `ERTS_FRAME_LAYOUT_FP_RA`.
    // ARM erts does not define `NATIVE_ERLANG_STACK` (16-byte SP alignment).
    #[cfg(target_arch = "x86_64")]
    {
        match arinsal_beamasm::beam_asm::erts_frame_layout() {
            arinsal_beamasm::beam_asm::FrameLayout::FpRa => "jit:ns:fp",
            arinsal_beamasm::beam_asm::FrameLayout::Ra => "jit:ns",
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        "jit"
    }
}

fn c_compiler_used<H: HeapAlloc + ?Sized>(heap: &mut H) -> Term {
    let name = env!("ARINSAL_C_COMPILER");
    let version = env!("ARINSAL_C_COMPILER_VERSION");
    let version = if version == "undefined" {
        atom("undefined")
    } else if name == "msc" || name == "gnuc" && !version.contains(',') {
        integer(
            heap,
            version
                .parse()
                .expect("ARINSAL_C_COMPILER_VERSION is numeric"),
        )
    } else {
        let values = version
            .split(',')
            .map(|component| {
                integer(
                    heap,
                    component
                        .parse::<u64>()
                        .expect("ARINSAL_C_COMPILER_VERSION is numeric"),
                )
            })
            .collect::<Vec<_>>();
        tuple(heap, &values)
    };
    tuple(heap, &[atom(name), version])
}

fn atom(name: &str) -> Term {
    Term::atom(global_atoms().intern(name).expect("system_info atom"))
}

fn integer<H: HeapAlloc + ?Sized>(heap: &mut H, value: u64) -> Term {
    if let Ok(value) = i64::try_from(value)
        && let Some(term) = Term::small(value)
    {
        return term;
    }
    TermBuilder::new(heap).int_from_u64(value)
}

fn signed<H: HeapAlloc + ?Sized>(heap: &mut H, value: i64) -> Term {
    if let Some(term) = Term::small(value) {
        return term;
    }
    TermBuilder::new(heap).int_from_i64(value)
}

fn string<H: HeapAlloc + ?Sized>(heap: &mut H, value: &str) -> Term {
    let mut tail = Term::NIL;
    for ch in value.chars().rev() {
        let code = i64::from(ch as u32);
        tail = TermBuilder::new(heap).cons(
            Term::small(code).expect("a Unicode scalar value is a small integer"),
            tail,
        );
    }
    tail
}

/// `TUPLE_N`/`HAlloc(arity + 1)` of an element list whose arity is fixed by the caller.
fn tuple<H: HeapAlloc + ?Sized>(heap: &mut H, elements: &[Term]) -> Term {
    TermBuilder::new(heap)
        .tuple(elements)
        .expect("a system_info tuple is far below the tuple arity limit")
}

// Port of erts/emulator/beam/erl_time_sup.c:2161-2219 (bld_monotonic_time_source,
// erts_monotonic_time_source), OTP-29.1.1.
fn bld_monotonic_time_source<H: HeapAlloc + ?Sized>(heap: &mut H) -> Term {
    let Some(src) = crate::erl_time_sup::erts_monotonic_time_source() else {
        return Term::NIL;
    };
    let resolution = integer(heap, src.resolution);
    let used_resolution = integer(heap, src.used_resolution);
    let time = signed(heap, src.time);
    let mut pairs = Vec::with_capacity(7);
    pairs.push(pair(heap, "function", atom(src.function)));
    if let Some(clock_id) = src.clock_id {
        pairs.push(pair(heap, "clock_id", atom(clock_id)));
    }
    pairs.push(pair(heap, "resolution", resolution));
    pairs.push(pair(heap, "used_resolution", used_resolution));
    pairs.push(pair(
        heap,
        "extended",
        atom(if src.extended { "yes" } else { "no" }),
    ));
    pairs.push(pair(
        heap,
        "parallel",
        atom(if src.parallel { "yes" } else { "no" }),
    ));
    pairs.push(pair(heap, "time", time));
    let mut list = Term::NIL;
    for entry in pairs.into_iter().rev() {
        list = TermBuilder::new(heap).cons(entry, list);
    }
    list
}

// Port of erts/emulator/beam/erl_time_sup.c:2222-2262 (bld_system_time_source,
// erts_system_time_source), OTP-29.1.1.
fn bld_system_time_source<H: HeapAlloc + ?Sized>(heap: &mut H) -> Term {
    let src = crate::erl_time_sup::erts_system_time_source();
    let resolution = integer(heap, src.resolution);
    let time = signed(heap, src.time);
    let mut pairs = Vec::with_capacity(5);
    pairs.push(pair(heap, "function", atom(src.function)));
    if let Some(clock_id) = src.clock_id {
        pairs.push(pair(heap, "clock_id", atom(clock_id)));
    }
    pairs.push(pair(heap, "resolution", resolution));
    pairs.push(pair(
        heap,
        "parallel",
        atom(if src.parallel { "yes" } else { "no" }),
    ));
    pairs.push(pair(heap, "time", time));
    let mut list = Term::NIL;
    for entry in pairs.into_iter().rev() {
        list = TermBuilder::new(heap).cons(entry, list);
    }
    list
}

fn pair<H: HeapAlloc + ?Sized>(heap: &mut H, key: &str, value: Term) -> Term {
    tuple(heap, &[atom(key), value])
}

// Port of erts/emulator/beam/erl_bif_info.c:3487-3511 (system_info_1, compile_info), OTP-29.1.1.
fn compile_info(p: &mut crate::CP<'_>) -> Term {
    let ldflags = option_env!("CARGO_ENCODED_RUSTFLAGS").unwrap_or("");
    let cflags = std::env::consts::ARCH;
    let config_h = if cfg!(debug_assertions) {
        "debug_assertions"
    } else {
        "optimized"
    };
    let hsz = 3 * (2 + 3)
        + 2 * (ldflags.chars().count() + cflags.chars().count() + config_h.chars().count());
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    let text = bld_char_list(&mut builder, config_h);
    res = bld_kv_cons(&mut builder, crate::atom_cache::put("config_h"), text, res);
    let text = bld_char_list(&mut builder, cflags);
    res = bld_kv_cons(&mut builder, crate::atom_cache::put("cflags"), text, res);
    let text = bld_char_list(&mut builder, ldflags);
    res = bld_kv_cons(&mut builder, crate::atom_cache::put("ldflags"), text, res);
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_bif_info.c:3563-3634 (system_info_1, embedded_3pps), OTP-29.1.1.
fn embedded_3pps(p: &mut crate::CP<'_>) -> Term {
    const INCLUDED: &[&str] = &["ryu", "zstd", "zlib"];
    const EXCLUDED: &[&str] = &["asmjit", "pcre2", "STL"];
    let hsz = 2 * (INCLUDED.len() + EXCLUDED.len()) + flatmap_words(2);
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut included = Term::NIL;
    for name in INCLUDED.iter().rev() {
        included = builder.cons(crate::atom_cache::put(name), included);
    }
    let mut excluded = Term::NIL;
    for name in EXCLUDED.iter().rev() {
        excluded = builder.cons(crate::atom_cache::put(name), excluded);
    }
    let map = bld_flatmap(
        &mut builder,
        [
            (crate::atom_cache::put("included"), included),
            (crate::atom_cache::put("excluded"), excluded),
        ],
    );
    debug_assert_eq!(hp.cursor(), hp.limit());
    map
}

// Port of erts/emulator/beam/erl_bif_info.c:3445-3447 and
// erts/emulator/beam/utils.c:3261 (erts_get_emu_args), OTP-29.1.1.
fn emu_args(p: &mut crate::CP<'_>) -> Term {
    let args = crate::utils::erts_get_emu_args();
    let hsz: usize = args
        .iter()
        .map(|value| 2 * (value.chars().count() + 1))
        .sum();
    if hsz == 0 {
        return Term::NIL;
    }
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for value in args.iter().rev() {
        let arg = bld_char_list(&mut builder, value);
        res = builder.cons(arg, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_bif_info.c:2943 (system_info process_count), OTP-29.1.1.
fn process_count() -> usize {
    crate::erl_process::erts_scheduler_if_started().map_or(1, |scheduler| scheduler.process_count())
}

fn dist_ctrl_info(p: &mut crate::CP<'_>) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c:2984-3012 (system_info_1 dist_ctrl), OTP-29.1.1:
    // under the read lock of erts_dist_table_rwmtx, HAlloc i*(3+2) for the visible and hidden
    // entries and build `{dep->sysname, dep->cid}` pairs.
    use crate::node_tables::DeList;
    let table = crate::node_tables::erts_dist_table_rlock();
    let i = table.count(DeList::Visible) + table.count(DeList::Hidden);
    let mut hp = HeapReservation::new(p.heap_mut(), usize::try_from(i).unwrap_or(0) * 5);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for list in [DeList::Hidden, DeList::Visible] {
        table.walk(list, |dep| {
            debug_assert!(dep.cid().is_immed());
            res = bld_kv_cons(&mut builder, Term::atom(dep.sysname), dep.cid(), res);
        });
    }
    drop(table);
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_bif_info.c:3549-3553 (system_info_1, max_integer), OTP-29.1.1.
fn max_integer(p: &mut crate::CP<'_>) -> Term {
    // Port of erts/emulator/beam/erl_term.h (POS_BIG_SUBTAG = 0x08), OTP-29.1.1.
    const POS_BIG: u64 = 0x08;
    let arity = arinsal_term::erl_term::BIG_ARITY_MAX;
    let mut hp = HeapReservation::new(p.heap_mut(), 1 + arity);
    let mut block = TermBuilder::new(&mut hp).reserve_boxed_words(1 + arity, 0);
    block.write_header(((arity as u64) << 6) | POS_BIG);
    for _ in 0..arity {
        block.write_header(u64::MAX);
    }
    let res = block.finish();
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_bif_info.c:5484 (erts_get_ethread_info), OTP-29.1.1.
fn ethread_info(p: &mut crate::CP<'_>) -> Term {
    enum Entry<'a> {
        Pair(&'a str, &'a str),
        Atomic {
            label: &'a str,
            impl_name: &'a str,
            prefix: &'a str,
            ops_c_order: &'a [&'a str],
        },
    }

    impl Entry<'_> {
        fn words(&self) -> usize {
            match *self {
                Self::Pair(label, value) => 2 + 3 + 2 * (label.len() + value.len()),
                Self::Atomic {
                    label,
                    impl_name,
                    prefix,
                    ops_c_order,
                } => {
                    let ops_words: usize = ops_c_order
                        .iter()
                        .map(|op| 2 + 2 * (prefix.len() + op.len() + 2))
                        .sum();
                    2 + 4 + 2 * (label.len() + impl_name.len()) + ops_words
                }
            }
        }

        fn build<H: HeapAlloc + ?Sized>(&self, builder: &mut TermBuilder<'_, H>) -> Term {
            match *self {
                Self::Pair(label, value) => {
                    let a = bld_bytes_list(builder, label.as_bytes(), Term::NIL);
                    let b = bld_bytes_list(builder, value.as_bytes(), Term::NIL);
                    builder.tuple2(a, b)
                }
                Self::Atomic {
                    label,
                    impl_name,
                    prefix,
                    ops_c_order,
                } => {
                    let a = bld_bytes_list(builder, label.as_bytes(), Term::NIL);
                    let b = bld_bytes_list(builder, impl_name.as_bytes(), Term::NIL);
                    // `erts_bld_cons` of `ethr_native_*_ops()`: the C array is consed in order
                    // so the last HAVE name becomes the head of the Erlang list.
                    let mut ops = Term::NIL;
                    for &op in ops_c_order {
                        let tail = bld_bytes_list(builder, b"()", Term::NIL);
                        let tail = bld_bytes_list(builder, op.as_bytes(), tail);
                        let name = bld_bytes_list(builder, prefix.as_bytes(), tail);
                        ops = builder.cons(name, ops);
                    }
                    builder.tuple3(a, b, ops)
                }
            }
        }
    }

    // Native-atomic impl selected the way `ethread.h` includes a backend (OTP-29.1.1):
    // unless `ETHR_PREFER_GCC_NATIVE_IMPLS`, x86_64 takes `x86_64/ethread.h` → `i386/ethread.h`;
    // other arches take `gcc/ethread.h`.
    #[cfg(target_arch = "x86_64")]
    let entries: Vec<Entry<'_>> = {
        // i386/atomic.h HAVE_* names, in `ethr_atomics.c` `native_atomic32_ops` order.
        const I386_ATOMIC_OPS: &[&str] = &[
            "cmpxchg_mb",
            "xchg_mb",
            "set",
            "set_relb",
            "set_mb",
            "add_return_mb",
            "read",
            "add_mb",
            "inc_mb",
            "dec_mb",
        ];
        // i386/ethr_dw_atomic.h: only `ETHR_HAVE_ETHR_NATIVE_DW_ATOMIC_CMPXCHG_MB`.
        // su_dw read/set exist only when `ETHR_SIZEOF_PTR == 4`.
        const I386_DW_OPS: &[&str] = &["cmpxchg_mb"];
        let have_dw = crate::sys_time::ethr_x86_have_dw_cmpxchg();
        let sse2 = if crate::sys_time::ethr_x86_have_sse2() {
            "yes"
        } else {
            "no"
        };
        // `erts_get_ethread_info` conses from the tail: membar tuples first, then
        // rw-spinlocks, spinlocks, DW, 64-bit, 32-bit. Display order is the reverse.
        vec![
            Entry::Atomic {
                label: "32-bit native atomics",
                impl_name: "ethread",
                prefix: "ethr_native_atomic32_",
                ops_c_order: I386_ATOMIC_OPS,
            },
            Entry::Atomic {
                label: "64-bit native atomics",
                impl_name: "ethread",
                prefix: "ethr_native_atomic64_",
                ops_c_order: I386_ATOMIC_OPS,
            },
            Entry::Atomic {
                label: "Double word native atomics",
                impl_name: if have_dw { "ethread" } else { "no" },
                prefix: "ethr_native_dw_atomic_",
                ops_c_order: if have_dw { I386_DW_OPS } else { &[] },
            },
            Entry::Pair("Native spinlocks", "ethread"),
            Entry::Pair("Native rw-spinlocks", "ethread"),
            // ETHR_X86_MEMBAR_H__: `ETHR_X86_OUT_OF_ORDER` is undefined by default.
            Entry::Pair("x86_64 OOO", "no"),
            Entry::Pair("sse2", sse2),
        ]
    };
    #[cfg(not(target_arch = "x86_64"))]
    let (su_dw_ops, entries_holder);
    #[cfg(not(target_arch = "x86_64"))]
    let entries: Vec<Entry<'_>> = {
        // gcc/ethr_atomic.h HAVE_* names, in `ethr_atomics.c` array order, cons-reversed.
        const GCC_ATOMIC_OPS: &[&str] = &[
            "cmpxchg",
            "cmpxchg_acqb",
            "set",
            "set_relb",
            "add_return",
            "add_return_acqb",
            "add_return_relb",
            "read",
            "read_acqb",
            "and_retold",
            "and_retold_acqb",
            "and_retold_relb",
            "or_retold",
            "or_retold_acqb",
            "or_retold_relb",
        ];
        // `ethread_header_config.h` (configure) probe results, as masks of the operand sizes
        // (4|8|16) the builtin compiles and links for. Apple clang inlines the 16-byte `__atomic`
        // ops; gcc on aarch64 turns them into libatomic calls, so its probe fails and only the
        // `__sync` compare-and-swap covers the double word.
        const APPLE: bool = cfg!(target_vendor = "apple");
        const HAVE_ATOMIC_BUILTINS: u8 = if APPLE { 28 } else { 12 };
        const HAVE_SYNC_VAL_CAS: u8 = 28;
        // gcc/ethread.h: ETHR_GCC_MB_MOD_VERSIONS__ = MASK & ~ETHR_HAVE___atomic_compare_exchange_n.
        const MB_MOD_VERSIONS: u8 = 28 & !HAVE_ATOMIC_BUILTINS;
        const DW: u8 = 16; // 2 * ETHR_SIZEOF_PTR
        let have_atomic_dw = HAVE_ATOMIC_BUILTINS & DW != 0;
        let have_sync_dw = HAVE_SYNC_VAL_CAS & DW != 0;
        // gcc/ethr_dw_atomic.h: ETHR_NATIVE_DW_ATOMIC_IMPL.
        let dw_impl = match (have_sync_dw, have_atomic_dw) {
            (true, true) => "gcc_atomic_and_sync_builtins",
            (false, true) => "gcc_atomic_builtins",
            _ => "gcc_sync_builtins",
        };
        // `native_su_dw_atomic_ops` order of `ethr_atomics.c`.
        let mut ops: Vec<&str> = Vec::new();
        if have_atomic_dw {
            ops.extend(["cmpxchg", "cmpxchg_acqb"]);
        }
        if have_sync_dw && MB_MOD_VERSIONS & DW != 0 {
            ops.push("cmpxchg_mb");
        }
        if have_atomic_dw {
            ops.extend(["set", "set_relb", "read", "read_acqb"]);
        }
        su_dw_ops = ops;
        // ethr_optimized_fallbacks.h: ETHR_HAVE_PTHREAD_SPIN_LOCK (absent on Apple) selects
        // "pthread" before the native-atomics spinlock.
        let spinlock_impl = if APPLE { "native-atomics" } else { "pthread" };
        entries_holder = (dw_impl, spinlock_impl);
        vec![
            Entry::Atomic {
                label: "32-bit native atomics",
                impl_name: "gcc_atomic_and_sync_builtins",
                prefix: "ethr_native_atomic32_",
                ops_c_order: GCC_ATOMIC_OPS,
            },
            Entry::Atomic {
                label: "64-bit native atomics",
                impl_name: "gcc_atomic_and_sync_builtins",
                prefix: "ethr_native_atomic64_",
                ops_c_order: GCC_ATOMIC_OPS,
            },
            Entry::Atomic {
                label: "Double word native atomics",
                impl_name: entries_holder.0,
                prefix: "ethr_native_su_dw_atomic_",
                ops_c_order: &su_dw_ops,
            },
            Entry::Pair("Native spinlocks", entries_holder.1),
            Entry::Pair("Native rw-spinlocks", "native-atomics"),
        ]
    };

    let hsz: usize = entries.iter().map(Entry::words).sum();
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for entry in entries.iter().rev() {
        let tup = entry.build(&mut builder);
        res = builder.cons(tup, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}
