use super::*;

/// Turns a legacy interpreter exception into a trap, attaching the `undef` call arguments.
pub(crate) fn legacy_exception_trap(
    _process: &mut Process,
    reg: &[Term],
    reason: &str,
    frame: &str,
) -> Result<crate::exceptions::Trap, VmError> {
    let mut trap = crate::exceptions::from_legacy(reason)?;
    if reason == "undef"
        && let Some((mfa, arity)) = frame.rsplit_once('/')
        && let Some((module, function)) = mfa.split_once(':')
        && let Ok(arity) = arity.parse::<usize>()
        && arity <= reg.len()
    {
        trap.top = Some(crate::stacktrace::TopFrame::Bif {
            module: global_atoms()
                .intern(module)
                .map_err(|_| VmError::Unsupported("undef module atom".into()))?,
            function: global_atoms()
                .intern(function)
                .map_err(|_| VmError::Unsupported("undef function atom".into()))?,
            args: crate::stacktrace::BifArgs::from_terms(&reg[..arity])?,
            info: crate::stacktrace::BifErrorInfo::None,
        });
    }
    Ok(trap)
}

/// `BUMP_REDS` by the executor itself, between two native runs: FCALLS is the slice's one
/// counter, which the context switch reads.
// Port of erts/emulator/beam/bif.h (BUMP_REDS) and jit/arm/instr_msg.cpp (i_loop_rec_shared:
// `FCALLS -= erts_proc_sig_receive_helper(...)`), OTP-29.1.1.
pub(crate) fn bump_fcalls(process: &mut Process, reds: i32) {
    process.heap.abi.fcalls = process.heap.abi.fcalls.saturating_sub(reds.max(0)).max(0);
}

/// Whether an interpreted step yielded only to hand control to native code, which
/// erts does without a scheduling point. Native FCALLS stay within this slice's
/// quantum so that its reductions are charged to the scheduler.
pub(super) fn native_transfer_continues(process: &mut Process) -> bool {
    std::mem::take(&mut process.native_transfer) && process.heap.abi.fcalls > 0
}

#[inline]
pub(super) fn trace_boot_enabled() -> bool {
    crate::calls::trace_boot_enabled()
}

#[cfg(feature = "pf-mem-counters")]
static PF_MONITOR_DOWN: AtomicU64 = AtomicU64::new(0);

/// VM part of one scheduler's data: `esdp->registers` and the per-scheduler state erts keeps in
/// `ErtsSchedulerData` (`current_nif`, the allocator index). It
/// lives inline in [`arinsal_sched::ErtsSchedulerData`] and is
/// reached through `esdp` ([`arinsal_sched::erts_sched_registers`]) by the slice and the code it
/// calls, by shared reference only: no exclusive borrow of it is held across a call into
/// generated code.
///
/// Port of erts/emulator/beam/erl_process.h:687 (struct ErtsSchedulerData_: `registers`,
/// `no`) and erl_process.c:5994 (init_scheduler_data), OTP-29.1.1.
pub struct SchedulerData {
    /// `esdp->registers`: the scheduler's X and F register file, which `copy_in_registers`
    /// loads the scheduled process's live registers into.
    pub(super) registers: super::registers::RegisterBlock,
    /// `esdp->registers` as the running slice's native code and the C helpers it calls reach
    /// it: the address of the file the slice borrowed from [`Self::registers`], zero while no
    /// slice runs. An address derived from the slice's own borrow, as erts' `reg` is the
    /// pointer process_main hands down.
    pub(crate) registers_addr: std::cell::Cell<usize>,
    /// `esdp->current_nif`: the NIF call running on this scheduler (erts_pre_nif).
    pub(crate) current_nif: std::cell::Cell<Option<crate::natives::nif::CurrentNif>>,
    /// `esdp->dirty_shadow_process` of a dirty scheduler (`None` on a normal one, and while a
    /// dirty job runs on it).
    pub(crate) dirty_shadow_process: std::cell::Cell<Option<Box<crate::Process>>>,
    /// `esdp->u.ets_tables`: tables linked by the scheduler that created them.
    pub(crate) ets_tables: arinsal_ets::SchedulerTables,
    /// `esdp->aux_work_data.yield.ets_all`: yielded ETS listing work.
    pub(crate) ets_all: std::cell::RefCell<crate::natives::erl_db::EtsAllYieldData>,
}

impl Default for SchedulerData {
    /// The scheduler data of a normal scheduler. Port of erts/emulator/beam/erl_process.c:5994
    /// (init_scheduler_data, init_scheduler_registers), OTP-29.1.1: on x86 the register file
    /// is the one process_main allocates in its frame; elsewhere it is allocated here, before
    /// the scheduler runs any process.
    fn default() -> Self {
        Self::with_registers(super::registers::RegisterBlock::default())
    }
}

impl SchedulerData {
    /// The scheduler data of a dirty scheduler: its register file is allocated here, as
    /// init_scheduler_registers does for every scheduler that is not ERTS_SCHED_NORMAL (a
    /// normal one's lives in its process_main frame).
    pub(crate) fn dirty() -> Self {
        #[cfg(target_arch = "x86_64")]
        let registers = super::registers::RegisterBlock::permanent();
        #[cfg(not(target_arch = "x86_64"))]
        let registers = super::registers::RegisterBlock::default();
        Self::with_registers(registers)
    }

    fn with_registers(registers: super::registers::RegisterBlock) -> Self {
        // The arm trace-return stub address is a per-scheduler constant (process_main sets it
        // once).
        #[cfg(target_arch = "aarch64")]
        registers.with(crate::beamasm_integration::set_trace_return_hook);
        Self {
            registers,
            registers_addr: std::cell::Cell::new(0),
            current_nif: std::cell::Cell::new(None),
            dirty_shadow_process: std::cell::Cell::new(None),
            ets_tables: arinsal_ets::SchedulerTables::default(),
            ets_all: std::cell::RefCell::default(),
        }
    }
}

/// `reg = esdp->registers->x_reg_array.d` of the dirty scheduler running this thread, for a
/// dirty call: the BIF gets it as its `reg`, and `BIF_TRAPn` (through
/// `erts_proc_sched_data(c_p)->registers`) writes the same array.
// Port of erts/emulator/beam/beam_common.c:215,282 (erts_dirty_process_main: `reg =
// esdp->registers->x_reg_array.d`, then `erts_call_dirty_bif(esdp, c_p, I, reg)`), OTP-29.1.1.
pub(crate) fn erts_dirty_sched_x_reg_array<R>(f: impl FnOnce(&mut [Term]) -> R) -> R {
    arinsal_sched::erts_get_scheduler_data::<crate::Process, _>(|esdp| {
        let data = arinsal_sched::erts_sched_registers(esdp);
        data.registers.with(|reg| {
            data.registers_addr
                .set(std::ptr::from_mut(&mut *reg) as usize);
            f(&mut reg.x_reg_array[..])
        })
    })
    .expect("a dirty call runs on a dirty scheduler")
}

/// How the entry loop goes on after a native call's exit was dispatched.
pub(super) enum Flow {
    /// Take the next iteration of the entry loop.
    Continue,
    /// Leave the entry loop with this result.
    Break(Result<RunState, VmError>),
}

/// Emit the trace event a return through a trace frame left for the scheduler.
pub(crate) fn trace_native_return_event(
    process: &mut Process,
    ctx: &mut RunCtx<'_, crate::Process>,
    event: crate::trace::NativeReturnEvent,
) -> Result<(), VmError> {
    match event {
        crate::trace::NativeReturnEvent::Return {
            function_pc,
            tracer,
            session,
            value,
        } => crate::trace::native_return_event(
            &mut Vm {},
            process,
            ctx,
            function_pc,
            tracer,
            session,
            value,
            false,
        ),
        crate::trace::NativeReturnEvent::ReturnTo { session, target } => {
            crate::trace::native_return_to_event(&mut Vm {}, process, ctx, session, target)
        }
    }
}

/// The outcome of a slice whose native code went to `context_switch*` / `do_schedule`, as
/// `schedule_out_process` reads it from `p->state`: a receive's wait cleared
/// ERTS_PSFLG_ACTIVE (beam_jit_wait_locked); dirty work set ERTS_PSFLG_DIRTY_*_PROC
/// (static_schedule_dirty_nif / enif_schedule_nif); anything else is a context switch.
// Port of erts/emulator/beam/erl_process.c:6695-6840 (schedule_out_process: `state & (ACTIVE
// | DIRTY_*)`), OTP-29.1.1.
pub(super) fn do_schedule_outcome(ctx: &RunCtx<'_, crate::Process>) -> Result<RunState, VmError> {
    let state = ctx.proc_state().load(std::sync::atomic::Ordering::Acquire);
    if state & arinsal_sched::psflg::ACTIVE == 0 {
        return Ok(RunState::Wait);
    }
    if !ctx.scheduler_type().is_dirty()
        && let Some(kind) = super::executor_run::dirty_proc_kind(ctx.proc_state())
    {
        return Err(VmError::Dirty(kind));
    }
    Ok(RunState::Yield)
}

/// Exact live X register count of a switched-out process, erts `c_p->arity`. Every
/// producer of a saved register file stores it in `header.arity`: the native yield
/// sites and trap continuations directly, an interpreted switch-out through the
/// executor epilogue, a spawn or hibernate when it fills the file.
pub(crate) fn switched_out_live(process: &Process) -> usize {
    process.saved_arity()
}

pub(super) fn resume_after_native_return(process: &mut Process) -> bool {
    // Only an arm64 bridge CP repeats the loop.
    #[cfg_attr(not(target_arch = "aarch64"), allow(clippy::never_loop))]
    loop {
        let Some(word) = process.heap.stack_get(0) else {
            return false;
        };
        // SAFETY: A live stack slot contains a tagged term or a raw native CP.
        let raw = unsafe { word.raw_bits() } as usize;
        #[cfg(target_arch = "aarch64")]
        if raw == arinsal_beamasm::rt::arinsal_enter_native_return as *const () as usize {
            process.heap.release_stack(1);
            continue;
        }
        if crate::native_bridge::is_native_continuation(raw) {
            process.heap.release_stack(1);
            process.native_continuation_resume = true;
            process.set_native_resume_arity(1);
            process.set_native_pc(Some(raw));
            return true;
        }
        return false;
    }
}

// g_proc_sched. `erlang:apply/3` is the continuation erts installs after
// `erts_hibernate` and the body of `erts_internal:spawn_init/1`.
/// Process-table slot of a local pid; `erlang:processes/0` lists pids in slot order.
///
/// Port of erts/emulator/beam/erl_node_container_utils.h:128 (internal_pid_index), OTP-29.1.1.
pub(crate) fn pid_table_index(pid: Pid) -> u32 {
    arinsal_term::ptab::process_table_layout().pixdata2pix(pid.pixdata())
}

impl Process {
    /// `p->i = beam_run_process; p->arity = 3`: the process starts like any switched-out one,
    /// resuming at its code address with three live registers.
    // Port of erts/emulator/beam/erl_process.c:12616 (erl_create_process), OTP-29.1.1.
    pub(crate) fn set_run_process_entry(&mut self) -> Result<(), VmError> {
        #[cfg(target_arch = "aarch64")]
        {
            self.set_native_pc(Some(crate::beam_jit_main::beam_run_process()));
            self.native_continuation_resume = true;
            self.set_native_resume_arity(3);
        }
        #[cfg(target_arch = "x86_64")]
        {
            self.heap.abi.i = crate::beam_jit_main::beam_run_process() as *const _;
            self.heap.abi.arity = 3;
        }
        Ok(())
    }

    /// Start the process at beam_run_process: X0..X2 hold the module, the function and the
    /// argument list, and `p->u.initial` names the MFA (`process_info(initial_call)`).
    // Port of erts/emulator/beam/erl_process.c:12610-12616 (erl_create_process: `p->u.initial`,
    // `p->current = &p->u.initial`, `p->i = beam_run_process`, `p->arity = 3`), OTP-29.1.1.
    pub(crate) fn start_at_run_process(
        &mut self,
        module: arinsal_term::Atom,
        function: arinsal_term::Atom,
        args: Term,
        arity: usize,
    ) -> Result<(), VmError> {
        self.set_arity_arg_reg(3);
        let arg_reg = self.arg_reg_mut();
        arg_reg[0] = Term::atom(module);
        arg_reg[1] = Term::atom(function);
        arg_reg[2] = args;
        self.gc_live = 3;
        self.initial = arinsal_term::ErtsCodeMfa {
            module: Term::atom(module).tagged_word(),
            function: Term::atom(function).tagged_word(),
            arity,
        };
        self.heap.abi.current = std::ptr::from_ref(&self.initial).cast();
        self.erl_create_process_stack()?;
        self.set_run_process_entry()
    }

    /// The stack of a new process: `p->stop[0] = make_cp(beam_normal_exit)`, the return
    /// address of its first function (ERTS_FRAME_LAYOUT_RA).
    // Port of erts/emulator/beam/erl_process.c:12598-12620 (erl_create_process), OTP-29.1.1.
    // arm's Rust process_main still gives the first call the exit bridge as LR instead.
    pub(crate) fn erl_create_process_stack(&mut self) -> Result<(), VmError> {
        #[cfg(target_arch = "x86_64")]
        {
            debug_assert_eq!(
                self.heap.stack_words(),
                0,
                "a new process has an empty stack"
            );
            if !self.heap.reserve_stack(1)
                || !self.heap.stack_set(
                    0,
                    crate::proc_create::native_continuation_term(
                        crate::beam_jit_main::beam_normal_exit(),
                    ),
                )
            {
                return Err(VmError::Unsupported("new process stack".into()));
            }
        }
        Ok(())
    }
}
