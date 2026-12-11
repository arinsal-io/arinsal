// Port of erts/emulator/beam/erl_init.c (erl_init and erl_first_process_otp), OTP-29.1.1.
use super::*;

/// Create a distributed child starting at `erts_internal:dist_spawn_init([MFA])`, with its
/// undecoded argument list and `dist_spawn_init` queued on its private queue and its remote
/// link / monitor installed before it can run.
// Port of erts/emulator/beam/erl_process.c:12437-13084 (erl_create_process, distributed spawn:
// `parent == NULL`, `so->edep`, `so->ede_hfrag`, remote SPO_LINK and SPO_MONITOR), OTP-29.1.1.
#[allow(clippy::too_many_arguments)] // The distributed ErlSpawnOpts fields erl_create_process reads.
pub(crate) fn spawn_mfa_unscheduled(
    mfa: Term,
    so: &crate::natives::erl_process::ErlSpawnOpts,
    edep: &mut Option<crate::dist::DistInput<'_>>,
    token: Term,
    link_dist: Option<crate::monitor_link::MonLnkDistPtr>,
    monitor: Option<(crate::proc_create::DistOrigin, Option<Term>)>,
    parent: Term,
    group_leader: Term,
) -> Result<crate::SpawnedProcess, crate::natives::erl_process::CreateError> {
    use crate::natives::erl_process::CreateError;
    let (m, f, mfa_arity) = so.mfa.ok_or(CreateError::Badarg)?;
    let (min_heap, min_bin_vheap, fullsweep_after, max_heap, priority, bound) = if so.use_args {
        (
            so.min_heap_size,
            so.min_vheap_size,
            so.max_gen_gcs,
            so.max_heap,
            so.priority,
            (so.scheduler != 0).then_some(so.scheduler),
        )
    } else {
        (
            crate::erl_init::H_MIN_SIZE.load(Ordering::Relaxed) as usize,
            crate::erl_init::BIN_VH_MIN_SIZE.load(Ordering::Relaxed) as usize,
            crate::erl_init::ERTS_MAX_GEN_GCS.load(Ordering::Relaxed) as u16,
            crate::erl_gc::max_heap_size(),
            crate::Priority::Normal,
            None,
        )
    };
    // Port of erts/emulator/beam/erl_process.c:12546-12591 (erl_create_process):
    // `args = [mfa]` for `erts_internal:dist_spawn_init/1`; the argument list payload stays
    // encoded in `edep` and is decoded on the child's heap when `dist_spawn_init/1` receives it.
    let mfa_words = arinsal_term::size_object(mfa);
    let arg_size = mfa_words + 2;
    let group_leader_words = if group_leader.is_immed() {
        0
    } else {
        arinsal_term::size_object(group_leader)
    };
    let parent_words = if parent.is_immed() {
        0
    } else {
        arinsal_term::size_object(parent)
    };
    let heap_words = arinsal_term::spawned_heap_words(
        arg_size
            .saturating_add(arinsal_term::s_reserved())
            .saturating_add(group_leader_words)
            .saturating_add(parent_words),
        min_heap,
    );
    let scheduler = crate::erl_process::erts_scheduler();
    let mut spawned = scheduler
        .spawn_unscheduled_init(
            // alloc_process: the fields are written into the allocated struct, with the
            // initial heap at its final size.
            |block| {
                crate::proc_create::raw::initialize_spawned(
                    block,
                    3,
                    heap_words,
                    min_heap,
                    min_bin_vheap as u64,
                    so.off_heap_msgq,
                );
            },
            |_, child| {
                child.heap_mut().set_fullsweep_after(fullsweep_after);
                child.set_max_heap(max_heap);
                child
                    .heap_mut()
                    .set_flag(arinsal_term::pflags::F_ASYNC_DIST, so.async_dist);
                child.heap_mut().abi.group_leader = if group_leader_words == 0 {
                    group_leader
                } else {
                    arinsal_term::copy_struct(
                        group_leader,
                        &mut arinsal_term::ProcessHeapHandle(child.heap_mut()),
                        group_leader_words,
                    )
                };
                // Port of erts/emulator/beam/erl_process.c:12756-12767 (erl_create_process),
                // OTP-29.1.1: copy the external parent PID onto the child heap.
                child.heap_mut().abi.parent = if parent_words == 0 {
                    parent
                } else {
                    arinsal_term::copy_struct(
                        parent,
                        &mut arinsal_term::ProcessHeapHandle(child.heap_mut()),
                        parent_words,
                    )
                };
                let copied_args = {
                    let mut heap = arinsal_term::ProcessHeapHandle(child.heap_mut());
                    let copied_mfa = arinsal_term::copy_struct(mfa, &mut heap, mfa_words);
                    TermBuilder::new(&mut heap).cons(copied_mfa, Term::NIL)
                };
                // erl_create_process: every MFA starts at beam_run_process, which applies
                // X0..X2 (`erts_internal:dist_spawn_init([MFA])`), while `p->u.initial` records
                // `so->mfa` (erl_process.c:13021-13023).
                child.start_at_run_process(
                    arinsal_term::atoms::ERTS_INTERNAL,
                    arinsal_term::atoms::DIST_SPAWN_INIT,
                    copied_args,
                    1,
                );
                child.set_initial_mfa(m, f, mfa_arity);
            },
            priority,
            bound,
            so.off_heap_msgq,
        )
        .ok_or_else(|| {
            // erl_create_process reports the allocation failure to the group leader first.
            crate::utils::send_error_to_logger_str(group_leader, "Too many processes\n");
            CreateError::SystemLimit
        })?;
    let pid = spawned.pid();
    // Port of erts/emulator/beam/erl_process.c:13025-13058 (erl_create_process, distributed spawn):
    // queue the undecoded argument list followed by `dist_spawn_init` and fetch them into the
    // child's private message queue before releasing minor locks so no message can overtake them.
    let dist_msg = crate::process::make_dist_message_node(
        edep.take().expect("distributed spawn payload"),
        token,
    );
    // `erts_queue_message(p, locks, erts_alloc_message(0, NULL), am_dist_spawn_init,
    // am_system)`, linked by the creator with MSGQ held.
    let mut init_msg = crate::erl_process::erts_alloc_message(0);
    let words = init_msg.message_words_mut();
    words.term = Term::atom(arinsal_term::atoms::DIST_SPAWN_INIT);
    words.set_token(Term::atom(arinsal_term::atoms::UNDEFINED));
    init_msg.set_from(Term::atom(arinsal_term::atoms::SYSTEM));
    spawned.queue_dist_spawn_messages(dist_msg, init_msg);
    // `erts_proc_unlock(p, locks & ERTS_PROC_LOCKS_ALL_MINOR)` before the remote link and
    // monitor are made (erl_process.c:13059), OTP-29.1.1.
    spawned.unlock_minor(crate::process_lock::ERTS_PROC_LOCKS_ALL_MINOR);
    // Port of erts/emulator/beam/erl_process.c (erl_create_process, remote SPO_LINK),
    // OTP-29.1.1. The child is visible to link-exit delivery and still main-locked.
    spawned.with_task::<_>(|child| {
        if let Some(dist) = link_dist {
            let (proc_half, dist_half) = crate::monitor_link::Link::create_external(
                crate::monitor_link::node_type::LINK_DIST_PROC,
                pid.into(),
                parent,
            );
            child.links_mut().insert(proc_half);
            if let Err(dist_half) = dist_half.dist_insert(dist) {
                crate::dist::send_link_exit_noconnection(dist_half);
            }
        }
        // Port of erts/emulator/beam/erl_process.c (erl_create_process, SPO_MONITOR with a
        // remote parent), OTP-29.1.1: the origin half goes into the connection and the target
        // half into the child's monitor tree, or both are released when the connection is
        // gone.
        if let Some((monitor, monitor_tag)) = monitor {
            crate::dist::insert_spawn_child_monitor(child, pid, monitor, monitor_tag);
        }
    });
    Ok(spawned)
}

/// Release the main lock of a distributed child after its spawn reply was sent and
/// schedule it (erl_create_process: `erts_proc_unlock(p, locks & ERTS_PROC_LOCK_MAIN)`,
/// then `schedule_process`).
// Port of erts/emulator/beam/erl_process.c:13104-13121 (erl_create_process), OTP-29.1.1.
pub(crate) fn schedule_spawn(spawned: crate::SpawnedProcess) {
    crate::erl_process::erts_scheduler().schedule_spawned(spawned);
}

impl Vm {
    /// Spawns `module:function(args)` as a system process on the boot scheduler before any
    /// scheduler thread runs: `SPO_SYSTEM_PROC` sets `ERTS_STC_FLG_SYSTEM_PROC`, so its
    /// termination brings the node down.
    // Port of erts/emulator/beam/erl_init.c:335 (erl_spawn_system_process) through
    // erl_process.c (erl_create_process, `so->flags & SPO_SYSTEM_PROC`), OTP-29.1.1.
    fn erl_spawn_system_process(
        &mut self,
        parent: Option<(Term, Term)>,
        module: &str,
        function: &str,
        args: &[Term],
        priority: crate::Priority,
        off_heap_msgq: bool,
    ) -> Pid {
        let arity = args.len();
        let module_atom = crate::atom_cache::put(module)
            .as_atom()
            .expect("builtin system module name");
        let function_atom = crate::atom_cache::put(function)
            .as_atom()
            .expect("builtin system function name");
        // erl_init.c:339-344 (erl_spawn_system_process) requires a loaded export before spawn.
        let mfa = crate::export::export_template((module_atom, function_atom, arity as u32));
        if crate::export::find_function(&mfa, crate::code_ix::erts_active_code_ix()).is_none() {
            arinsal_term::erts_exit(
                arinsal_term::ExitMode::Error,
                &format!("No function {module}:{function}/{arity}"),
            );
        }
        let literals = arinsal_term::copy_literal_areas();
        let min_heap = crate::erl_init::H_MIN_SIZE.load(Ordering::Relaxed) as usize;
        let flags = crate::erl_process::ERTS_DEFAULT_SPO_FLAGS.load(Ordering::Relaxed);
        let off_heap_msgq = off_heap_msgq || flags & crate::erl_process::SPO_OFF_HEAP_MSGQ != 0;
        // erl_system_process_otp: `so.scheduler = 0`; erl_create_process enqueues on the
        // creating (boot) scheduler's run queue, before the other schedulers exist.
        crate::erl_process::erts_scheduler()
            .spawn_priority_on_init(
                |block| {
                    // erl_create_process sizes the argument list only after alloc_process.
                    let arg_size = args
                        .iter()
                        .map(|&arg| arinsal_term::size_object_litopt(arg, &literals))
                        .sum::<usize>()
                        .saturating_add(2 * arity);
                    let heap_words = arinsal_term::spawned_heap_words(
                        arg_size.saturating_add(arinsal_term::s_reserved()),
                        min_heap,
                    );
                    crate::proc_create::raw::initialize_spawned(
                        block,
                        3,
                        heap_words,
                        min_heap,
                        crate::erl_init::BIN_VH_MIN_SIZE.load(Ordering::Relaxed) as u64,
                        off_heap_msgq,
                    );
                },
                |_, process| {
                    // erl_create_process: `parent_id = parent->common.id` and
                    // `group_leader = parent->group_leader`; without a parent (the first
                    // process) `ERTS_INVALID_PID`, so `am_undefined` and its own pid.
                    if let Some((parent_id, group_leader)) = parent {
                        process.heap_mut().abi.parent = parent_id;
                        process.heap_mut().abi.group_leader = group_leader;
                    } else {
                        process.heap_mut().abi.parent = Term::atom(arinsal_term::atoms::UNDEFINED);
                    }
                    // ERTS_SET_DEFAULT_SPAWN_OPTS: erts_max_gen_gcs and H_MAX_SIZE.
                    process.heap_mut().set_fullsweep_after(
                        crate::erl_init::ERTS_MAX_GEN_GCS.load(Ordering::Relaxed) as u16,
                    );
                    process.set_max_heap(crate::erl_gc::max_heap_size());
                    process.heap_mut().set_flag(
                        arinsal_term::pflags::F_ASYNC_DIST,
                        flags & crate::erl_process::SPO_ASYNC_DIST != 0,
                    );
                    let mut copied = Vec::with_capacity(arity);
                    for &arg in args {
                        let mut heap = arinsal_term::ProcessHeapHandle(process.heap_mut());
                        copied.push(arinsal_term::copy_term_litopt(arg, &mut heap, &literals));
                    }
                    let args =
                        arinsal_term::TermBuilder::new(process.heap_mut()).list_from_slice(&copied);
                    // erl_create_process starts every MFA at beam_run_process.
                    process.start_at_run_process(module_atom, function_atom, args, arity);
                },
                priority,
                0,
                // erl_system_process_otp: `so.flags |= SPO_SYSTEM_PROC`.
                crate::proc_create::ERTS_STC_FLG_SYSTEM_PROC,
                off_heap_msgq,
            )
            .unwrap_or_else(|| {
                // erl_init.c (erl_first_process_otp, erl_system_process_otp):
                // ASSERT(is_internal_pid(res)) after erl_create_process.
                arinsal_term::erts_exit(
                    arinsal_term::ExitMode::Error,
                    &format!(
                        "Failed to spawn system process {module}:{function}/{arity}: system_limit"
                    ),
                )
            })
    }

    /// Spawns `erl_init:start(Modname, Argv)` as the node's first process, before any
    /// scheduler thread runs; it gets the first pid (`erts_init_process_id`). It is a system
    /// process: when it terminates the node ends (erl_process.c:14186).
    // Port of erts/emulator/beam/erl_init.c:356 (erl_first_process_otp), OTP-29.1.1.
    pub(crate) fn erl_first_process_otp(&mut self, modname: Term, argv: Term) -> Pid {
        self.erl_spawn_system_process(
            None,
            "erl_init",
            "start",
            &[modname, argv],
            crate::Priority::Normal,
            false,
        )
    }

    /// The system processes that are always alive, spawned after the first process and before
    /// the scheduler threads start.
    // Port of erts/emulator/beam/erl_init.c:2544-2606 (erl_start: erl_system_process_otp for
    // erts_code_purger, erts_literal_area_collector, three erts_dirty_process_signal_handler
    // and erts_trace_cleaner), OTP-29.1.1.
    pub(crate) fn erl_system_processes_otp(&mut self) {
        use crate::Priority;
        // erl_system_process_otp(erts_init_process_id, name, off_heap_msgq, prio).
        // erl_system_process_otp: `parent = erts_pid2proc(NULL, 0, parent_pid,
        // ERTS_PROC_LOCK_MAIN)`; erl_create_process reads its id and group leader.
        let parent_id = arinsal_term::ptab::erts_init_process_id();
        let parent = {
            let init = crate::erl_process::erts_pid2proc(
                None,
                0,
                Pid::from_term(parent_id).expect("a local pid"),
                crate::process_lock::ERTS_PROC_LOCK_MAIN,
            )
            .expect("the first process is alive");
            let group_leader = init.heap.abi.group_leader;
            init.erts_proc_unlock(crate::process_lock::ERTS_PROC_LOCK_MAIN);
            Some((parent_id, group_leader))
        };
        let code_purger = self.erl_spawn_system_process(
            parent,
            "erts_code_purger",
            "start",
            &[],
            Priority::High,
            true,
        );
        crate::natives::code::ERTS_CODE_PURGER.set(
            // `erts_code_purger = erts_ptab_pix2intptr_ddrb(..)`, `erts_proc_inc_refc`.
            crate::erl_process::erts_proc_lookup_raw_inc_refc(code_purger)
                .expect("just spawned the purger"),
        );
        let literal_collector = self.erl_spawn_system_process(
            parent,
            "erts_literal_area_collector",
            "start",
            &[],
            Priority::High,
            true,
        );
        crate::natives::code::ERTS_LITERAL_AREA_COLLECTOR.set(
            crate::erl_process::erts_proc_lookup_raw_inc_refc(literal_collector)
                .expect("just spawned the collector"),
        );
        // Port of erts/emulator/beam/erl_init.c (erl_start), OTP-29.1.1.
        let mut spawn_handler = |priority| {
            let pid = self.erl_spawn_system_process(
                parent,
                "erts_dirty_process_signal_handler",
                "start",
                &[],
                priority,
                true,
            );
            crate::erl_process::erts_proc_lookup_raw_inc_refc(pid)
                .expect("just spawned the dirty signal handler")
        };
        crate::init_dirty_signal_handlers(
            spawn_handler(Priority::Normal),
            spawn_handler(Priority::High),
            spawn_handler(Priority::Max),
        );
        let cleaner = self.erl_spawn_system_process(
            parent,
            "erts_trace_cleaner",
            "start",
            &[],
            Priority::Normal,
            true,
        );
        let cleaner =
            crate::erl_process::erts_proc_lookup_raw_inc_refc(cleaner).expect("new trace cleaner");
        crate::natives::erl_bif_trace::ERTS_TRACE_CLEANER.set(cleaner);
    }
}

/// The node's runtime-system tables, built once by `erl_init` before the preloaded
/// modules load: ETS and the statistics state. The scheduler is installed by
/// [`erts_init_scheduling`].
// Port of erts/emulator/beam/erl_init.c:301 (erl_init: init_db), OTP-29.1.1.
pub(crate) fn erl_init_tables(schedulers: usize, db_spin_count: crate::db::ErtsDbSpinCount) {
    crate::db::init_db(schedulers, db_spin_count);
    // Port of erts/emulator/beam/erl_db.c:4817-4846 (init_db: the select/delete traps and
    // `ets_info_binary_trap`), erl_db_tree.c (db_initialize_tree).
    crate::natives::erl_db::init_trap_exports();
    crate::natives::ets::init_trap_exports();
}

/// Builds the run queues and scheduler data for `workers` normal schedulers without
/// starting a thread, and attaches the tables that free through thread progress.
// Port of erts/emulator/beam/erl_process.c:6090 (erts_init_scheduling), called from
// erl_init.c:248 (erl_init), OTP-29.1.1.
pub(crate) fn erts_init_scheduling(
    workers: usize,
    counts: (usize, usize, usize, usize),
) -> &'static Scheduler {
    let (online, dirty_cpu_schedulers, dirty_cpu_online, dirty_io_schedulers) = counts;
    use crate::erl_process as ep;
    let config = Config {
        workers,
        // Port of erl_process.c:9633-9638 (erts_schedule's selected context_reds),
        // OTP-29.1.1.
        reductions: crate::erl_init::modified_timing_context_reds().unwrap_or(4_000),
        dirty_cpu_schedulers,
        dirty_io_schedulers,
        compact_load: ep::ERTS_SCHED_COMPACT_LOAD.load(Ordering::Relaxed),
        utilization_balancing: ep::ERTS_SCHED_BALANCE_UTIL.load(Ordering::Relaxed),
        forced_wakeup_interval: Some(ep::ERTS_RUNQ_SUPERVISION_INTERVAL.load(Ordering::Relaxed))
            .filter(|interval| *interval != 0),
        port_parallelism: Some(crate::port::ERTS_PORT_PARALLELISM.load(Ordering::Relaxed)),
        scheduler_bind_type: None,
        sched_thread_stack_sizes: ep::erts_sched_suggested_stack_sizes(),
        max_processes: arinsal_term::ptab::ERTS_PROC.r_o().max(),
    };
    crate::unique::init_unique_scheduler_count(
        config.workers as u32,
        config.dirty_cpu_schedulers as u32,
        config.dirty_io_schedulers as u32,
    );
    let scheduler = Scheduler::init_scheduling(config, online, dirty_cpu_online);
    crate::drv::port_task::raw::init_busy_caller_table_alloc(workers);
    scheduler
}

/// Starts the scheduler threads once the first process and the system processes exist.
// Port of erts/emulator/beam/erl_process.c:8909 (erts_start_schedulers), OTP-29.1.1.
pub(crate) fn erts_start_schedulers() {
    crate::erl_process::erts_scheduler().erts_start_schedulers();
}
