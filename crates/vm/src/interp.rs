//! VM interp implementation.

use super::*;

pub(crate) fn gc_stress_enabled() -> bool {
    static GC_STRESS: OnceLock<bool> = OnceLock::new();
    *GC_STRESS.get_or_init(|| {
        std::env::var_os("ARINSAL_GC_STRESS").as_deref() == Some(std::ffi::OsStr::new("1"))
    })
}

/// `ARINSAL_XREG_POISON=1` (debug builds only): at schedule-in, every X register above the
/// registers the process saved is filled with [`XREG_POISON`] instead of a stale or NIL value,
/// so code that reads a dead register faults or is caught by the root walk.
///
/// erts copies exactly `c_p->arity` registers into the scheduler array at schedule-in
/// (jit/arm/process_main.cpp, copy_in_registers) and leaves the rest of the array dirty.
#[inline]
pub(crate) fn xreg_poison_enabled() -> bool {
    crate::debug_env::slice::get() & crate::debug_env::slice::XREG_POISON != 0
}

/// A catch-tagged immediate with the largest index: no valid register value looks like it, a
/// dead register used as a list, tuple or `[]` takes the wrong branch, and the root walk can
/// recognize it.
pub(crate) const XREG_POISON: Term = Term::catch(u64::MAX >> 6);

#[cfg(feature = "pf-mem-counters")]
static PF_SPAWN_CONSTRUCTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "pf-mem-counters")]
static PF_SPAWN_CONSTRUCT_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) enum RunState {
    Done(Term),
    Yield,
    /// The slice ended with `ERTS_PSFLG_ACTIVE` cleared in `p->state`: the process waits. A
    /// receive timer, if any, was set during the slice (beam_jit_wait_timeout).
    Wait,
}

impl Vm {
    /// Execute one exported function in a fresh process, in the interpreter. The JIT flavor
    /// has no interpreter: it evaluates only BIFs and the `erlang` fun builtins here, and
    /// [`Vm::eval_exported`] runs the rest natively.
    pub fn eval(
        &mut self,
        module: &str,
        function: &str,
        args: &[Term],
    ) -> Result<EvalResult, VmError> {
        // ---- vm_funs ----
        if module == "erlang"
            && let Some(result) = self.eval_erlang_fun_builtin(function, args)
        {
            return result;
        }
        if args.len() > 1024 {
            return Err(VmError::Unsupported("more than 1024 arguments".into()));
        }
        let mut process = Process::new(
            crate::erl_init::erts_runtime().expect("erl_init built the runtime before eval"),
        );
        let frame = format!("{module}:{function}/{}", args.len());
        let bif_number = u8::try_from(args.len())
            .ok()
            .and_then(|arity| arinsal_spec::bif_lookup(module, function, arity))
            .map(|bif| i32::from(bif.index));
        let bif_body = bif_number.map_or(0, crate::bif_table::function);
        let atoms = arinsal_term::global_atoms();
        let active_bif_export = atoms
            .get(module)
            .zip(atoms.get(function))
            .and_then(|(module, function)| {
                crate::export::active_export_entry((module, function, args.len() as u32))
            })
            .filter(|export| export.bif_number() >= 0);
        let result = if let Some(export) = active_bif_export {
            if bif_body == 0 {
                return Err(VmError::Unsupported(format!("BIF {frame}")));
            }
            // A BIF reads its arguments from the scheduler's register file (`esdp->registers`,
            // cache-line aligned) and may write the scratch words beside the X registers.
            let mut registers = Box::<arinsal_beamasm::SchedulerRegisters>::default();
            registers.x_reg_array[..args.len()].copy_from_slice(args);
            process.heap.abi.current = std::ptr::from_ref(export.mfa()).cast();
            let reg_ptr = registers.x_reg_array.as_mut_ptr().cast::<u64>();
            if let Some(scheduler_registers) = crate::native_hooks::registers_at(
                arinsal_beamasm::SchedulerRegisters::from_reg(reg_ptr),
            ) {
                scheduler_registers.extra_tmp[1] = process.native_call_pc as u64;
            }
            let bif = crate::bif_table::bif_at(bif_body);
            let c_p = std::ptr::from_mut(&mut process).cast::<arinsal_beamasm::ProcessHeader>();
            let raw = crate::beam_jit_common::beam_jit_call_bif(c_p, reg_ptr, 0, bif, args.len());
            let result = if raw != arinsal_term::THE_NON_VALUE {
                Ok(crate::native_hooks::from_raw(raw))
            } else {
                let named =
                    crate::raw::beam_common_ffi::code_mfa(process.heap.abi.current as usize as u64)
                        .and_then(|(module, function, arity)| {
                            let atoms = arinsal_term::global_atoms();
                            Some((atoms.text(module)?, atoms.text(function)?, arity as usize))
                        });
                let (module, function, arity) = named.unwrap_or((module, function, args.len()));
                let freason = process.heap.abi.exc.freason;
                if freason != 0 && freason != arinsal_term::exc::TRAP {
                    Err(VmError::Freason(freason))
                } else {
                    match crate::bif_traps::take_export_trap(
                        &mut process,
                        &registers.x_reg_array[..],
                    ) {
                        Some(trap) => Err(VmError::TrapExport(trap)),
                        None => Err(VmError::Unsupported(format!(
                            "{module}:{function}/{arity}: BIF_TRAP from eval"
                        ))),
                    }
                }
            };
            Some(result?)
        } else {
            None
        };
        if let Some(term) = result {
            process.stats.heap_words = process.heap.capacity_words();
            return Ok(EvalResult {
                term,
                stats: process.stats.snapshot(),
                _process: process,
            });
        }
        if bif_number.is_some() {
            return Err(VmError::Unsupported(format!("BIF {frame}")));
        }
        Err(VmError::Unsupported(format!(
            "Vm::eval runs only BIFs and the erlang fun builtins, not {frame}; use Vm::eval_exported"
        )))
    }
    /// The function of the process's code address (`c_p->i`), for error texts.
    // Port of erts/emulator/beam/beam_ranges.c (erts_lookup_function_info), OTP-29.1.1.
    pub(crate) fn frame_name(&self, p: &Process) -> String {
        p.native_pc()
            .and_then(crate::beam_ranges::erts_find_function_from_pc)
            .map_or_else(
                || "?:?/0".to_owned(),
                |mfa| {
                    let (module, function, arity) = crate::native_bridge::mfa_names(mfa);
                    format!("{module}:{function}/{arity}")
                },
            )
    }

    /// Enters the native code at the process's code address (`c_p->i`), set by a spawn, an
    /// apply or a trap. A process without one is an error: the JIT flavor runs nothing else.
    // Port of erts/emulator/beam/jit/arm/process_main.cpp:235-317, OTP-29.1.1.
    pub(crate) fn enter_native_position(&mut self, p: &mut Process) -> Result<RunState, VmError> {
        p.heap.abi.i = std::ptr::null();
        if p.native_pc().is_none() {
            return Err(VmError::Unsupported(
                "process has no code address to continue at".into(),
            ));
        }
        p.native_transfer = true;
        Ok(RunState::Yield)
    }
}
