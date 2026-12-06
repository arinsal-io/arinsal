use super::*;

/// `BUMP_REDS` by the executor itself, between two native runs: FCALLS is the slice's one
/// counter, which the context switch reads.
// Port of erts/emulator/beam/bif.h (BUMP_REDS) and jit/arm/instr_msg.cpp (i_loop_rec_shared:
// `FCALLS -= erts_proc_sig_receive_helper(...)`), OTP-29.1.1.
pub(crate) fn bump_fcalls(fcalls: &mut i32, reds: i32) {
    *fcalls = fcalls.saturating_sub(reds.max(0)).max(0);
}

#[cfg(feature = "pf-mem-counters")]
static PF_MONITOR_DOWN: AtomicU64 = AtomicU64::new(0);

/// VM part of one scheduler's data: `esdp->registers` and the per-scheduler state erts keeps in
/// `ErtsSchedulerData` (`current_nif`, the allocator index). It
/// lives inline in [`crate::ErtsSchedulerData`] and is
/// reached through `esdp` ([`crate::erts_sched_registers`]) by the slice and the code it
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
    pub(crate) dirty_shadow_process: std::cell::Cell<Option<crate::EmptyProcess>>,
    /// `esdp->u.ets_tables`: tables linked by the scheduler that created them.
    pub(crate) ets_tables: crate::db::SchedulerTables,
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
        Self::with_registers(super::registers::RegisterBlock::permanent())
    }

    fn with_registers(registers: super::registers::RegisterBlock) -> Self {
        Self {
            registers,
            registers_addr: std::cell::Cell::new(0),
            current_nif: std::cell::Cell::new(None),
            dirty_shadow_process: std::cell::Cell::new(None),
            ets_tables: crate::db::SchedulerTables::default(),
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
    crate::erts_get_scheduler_data(|esdp| {
        let data = crate::erts_sched_registers(esdp);
        data.registers.with(|reg| {
            data.registers_addr
                .set(std::ptr::from_mut(&mut *reg) as usize);
            f(&mut reg.x_reg_array[..])
        })
    })
    .expect("a dirty call runs on a dirty scheduler")
}

/// Exact live X register count of a switched-out process, erts `c_p->arity`. Every
/// producer of a saved register file stores it in `header.arity`: the native yield
/// sites and trap continuations directly, an interpreted switch-out through the
/// executor epilogue, a spawn or hibernate when it fills the file.
pub(crate) fn switched_out_live(process: &Process) -> usize {
    process.saved_arity()
}

// g_proc_sched. `erlang:apply/3` is the continuation erts installs after
// `erts_hibernate` and the body of `erts_internal:spawn_init/1`.
impl crate::CP<'_> {
    /// `p->i = beam_run_process; p->arity = 3`: the process starts like any switched-out one,
    /// resuming at its code address with three live registers.
    // Port of erts/emulator/beam/erl_process.c:12616 (erl_create_process), OTP-29.1.1.
    pub(crate) fn set_run_process_entry(&mut self) -> Result<(), VmError> {
        let abi = &mut self.heap_mut().abi;
        abi.i = crate::beam_jit_main::beam_run_process();
        abi.arity = 3;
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
        crate::proc_create::set_arity_arg_reg(&mut self.heap_mut().abi, 3);
        let arg_reg = crate::proc_create::arg_reg_mut(&mut self.heap_mut().abi);
        arg_reg[0] = Term::atom(module);
        arg_reg[1] = Term::atom(function);
        arg_reg[2] = args;
        self.set_initial_mfa(module, function, arity);
        self.erl_create_process_stack()?;
        self.set_run_process_entry()
    }

    /// Initialize `p->u.initial` in place and use it as the process's first `current`.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process), OTP-29.1.1.
    pub(crate) fn set_initial_mfa(
        &mut self,
        module: arinsal_term::Atom,
        function: arinsal_term::Atom,
        arity: usize,
    ) {
        let abi = &mut self.heap_mut().abi;
        abi.u.get_mut().initial = arinsal_term::ErtsCodeMfa {
            module: Term::atom(module).tagged_word(),
            function: Term::atom(function).tagged_word(),
            arity,
        };
        abi.current = abi.u.get().cast();
    }

    /// The stack of a new process: `beam_normal_exit` as the return address of its first
    /// function (and `NULL` frame pointer + `FRAME_POINTER(p) = stop` under `FP_RA`).
    // Port of erts/emulator/beam/erl_process.c:12618-12628 (erl_create_process), OTP-29.1.1.
    pub(crate) fn erl_create_process_stack(&mut self) -> Result<(), VmError> {
        let heap = self.heap_mut();
        debug_assert_eq!(heap.stack_words(), 0, "a new process has an empty stack");
        let exit_cp = arinsal_term::make_cp(crate::beam_jit_main::beam_normal_exit());
        match arinsal_term::erts_frame_layout() {
            arinsal_term::ErtsFrameLayout::Ra => {
                if !heap.reserve_stack(1) || !heap.stack_set(0, exit_cp) {
                    return Err(VmError::Unsupported("new process stack".into()));
                }
            }
            arinsal_term::ErtsFrameLayout::FpRa => {
                if !heap.reserve_stack(2)
                    || !heap.stack_set(0, arinsal_term::make_cp(arinsal_term::ErtsCodePtr::NULL))
                    || !heap.stack_set(1, exit_cp)
                {
                    return Err(VmError::Unsupported("new process stack".into()));
                }
                heap.abi.frame_pointer = heap.abi.stop;
            }
        }
        Ok(())
    }
}
