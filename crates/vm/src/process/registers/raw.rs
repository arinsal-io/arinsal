//! Raw storage of `esdp->registers`.

use arinsal_beamasm::SchedulerRegisters;

/// The register file of one scheduler. A normal scheduler's lives on its own C stack, in the
/// frame of the generated `process_main`, which stores its address here before running any
/// process; a dirty scheduler's is allocated for good with its scheduler data
/// ([`RegisterBlock::permanent`]).
// Port of erts/emulator/beam/erl_process.c:5972 (init_scheduler_registers: no allocation for
// a normal scheduler under BEAMASM, `erts_alloc_permanent_cache_aligned` for a dirty one) and
// jit/x86/process_main.cpp:64-77 and jit/arm/process_main.cpp:56-70, OTP-29.1.1.
pub(crate) struct RegisterBlock(std::cell::Cell<*mut SchedulerRegisters>);

impl Default for RegisterBlock {
    fn default() -> Self {
        Self(std::cell::Cell::new(std::ptr::null_mut()))
    }
}

impl RegisterBlock {
    /// `esdp->registers->x_reg_array.d` and its length (`ERTS_X_REGS_ALLOCATED`).
    #[inline(always)]
    pub(crate) fn x_reg_array_ptr(&self) -> (*mut arinsal_term::Term, usize) {
        let block = self.0.get();
        debug_assert!(
            !block.is_null(),
            "esdp->registers is set by process_main or init_scheduler_registers"
        );
        let reg = arinsal_beamasm::SchedulerRegisters::reg_ptr(block);
        (reg.cast(), arinsal_beamasm::ERTS_X_REGS_ALLOCATED)
    }

    /// The environment of the NIF native code is running on this scheduler, or null: its
    /// `proc` is set for the call only.
    // Beyond erts (docs/runtime/nif-call.md).
    pub(crate) fn running_nif_env(&self) -> *const arinsal_nif::ErlNifEnv {
        use arinsal_beamasm::nif_env;
        let block = self.0.get();
        if block.is_null() {
            return std::ptr::null();
        }
        // SAFETY: `block` is this scheduler's live register file, zeroed at rest by process_main;
        // the words are read in place, as the running NIF holds pointers to them.
        unsafe {
            let env = (&raw const (*block).nif_env).cast::<u64>();
            if env.add(nif_env::PROC / 8).read() == 0 {
                return std::ptr::null();
            }
            env.cast()
        }
    }

    /// Runs `f` with the register file. Callers are the scheduler's Rust steps in
    /// `crate::process` (erts_schedule's schedule-in, a dirty job): none of them nests in
    /// another; native code reaches the file through `Vm::esdp_registers`.
    #[inline(always)]
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut SchedulerRegisters) -> R) -> R {
        let block = self.0.get();
        debug_assert!(
            !block.is_null(),
            "esdp->registers is set by process_main or init_scheduler_registers"
        );
        // SAFETY: `block` is this scheduler's register file (its process_main frame, which
        // outlives every slice, or the permanent allocation of `permanent`); the scheduler
        // data is `!Sync`, and the callers never nest, so this is the one live `&mut` during
        // `f`.
        f(unsafe { &mut *block })
    }

    /// The register file of a dirty scheduler, allocated once with its scheduler data and
    /// never freed.
    // Port of erts/emulator/beam/erl_process.c:5972 (init_scheduler_registers:
    // `erts_alloc_permanent_cache_aligned(ERTS_ALC_T_BEAM_REGISTER, ...)` for a scheduler that
    // is not ERTS_SCHED_NORMAL), OTP-29.1.1.
    pub(crate) fn permanent() -> Self {
        use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_permanent_cache_aligned};
        let block = erts_alloc_permanent_cache_aligned(
            ErtsAlcType::BEAM_REGISTER,
            std::mem::size_of::<SchedulerRegisters>(),
        )
        .cast::<SchedulerRegisters>();
        // SAFETY: the allocator returned exclusive, writable storage of the size and
        // alignment of SchedulerRegisters. It is not published until initialization completes.
        unsafe { block.as_ptr().write(SchedulerRegisters::default()) };
        Self(std::cell::Cell::new(block.as_ptr()))
    }

    /// `process_main(esdp)` of the normal scheduler owning this block: the generated loop
    /// allocates the file on this thread's stack and stores its address here.
    pub(crate) fn process_main(&self) -> ! {
        type PmainType = extern "C" fn(*mut *mut SchedulerRegisters) -> !;
        // Port of erts/emulator/beam/jit/beam_jit_main.cpp:413-418 (process_main: `pmain =
        // bga->get_process_main(); pmain(esdp)`), OTP-29.1.1.
        let pmain = crate::beam_jit_main::process_main_ptr();
        // SAFETY: `pmain` is the emitted `process_main` fragment (C ABI, `ARG1` =
        // `&esdp->registers`), alive for the emulator's life (erts never releases global
        // code). It is called once, from the scheduler thread's outermost frame
        // (sched_thread_func), with the scheduler data (and so this cell) alive for the
        // thread's life.
        let pmain = unsafe { core::mem::transmute::<usize, PmainType>(pmain) };
        pmain(self.0.as_ptr())
    }
}
