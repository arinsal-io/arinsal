//! Local closures, export funs, and dynamic calls.

#[cfg(target_arch = "aarch64")]
use crate::Process;
use crate::{EvalResult, Vm, VmError};
use arinsal_loader::Module;
use arinsal_term::Term;
#[cfg(target_arch = "aarch64")]
use arinsal_term::{TermBuilder, TermKind, global_atoms};
use std::sync::Arc;

pub(super) fn set_module_uniq(module: &mut Module, uniq: [u8; 16]) {
    for slot in &mut module.funs {
        if let Some(entry) = Arc::get_mut(&mut slot.entry) {
            entry.uniq = uniq;
        }
    }
}

/// Build the Erlang exception reason before the exception handler formats it.
#[cfg(target_arch = "aarch64")]
pub(super) fn call_error_reason(
    p: &mut Process,
    reg: &mut [Term],
    fun: Term,
    arity: usize,
    args: Term,
) -> Result<Term, VmError> {
    let is_fun = fun.classify() == TermKind::Fun;
    p.ensure_objv(6 + arity * 2, &mut reg[..arity + 1]);
    let fun = reg[arity];
    let mut builder = TermBuilder::new(&mut p.heap);
    let kind = global_atoms()
        .intern(if is_fun { "badarity" } else { "badfun" })
        .map_err(|_| VmError::Unsupported("exception atom".into()))?;
    if !is_fun {
        return builder
            .tuple(&[Term::atom(kind), fun])
            .map_err(|e| VmError::Unsupported(format!("exception allocation {e:?}")));
    }
    let args = if args == Term::NON_VALUE {
        let mut list = Term::NIL;
        for value in reg[..arity].iter().rev().copied() {
            list = builder
                .cons(value, list)
                .map_err(|e| VmError::Unsupported(format!("exception allocation {e:?}")))?;
        }
        list
    } else {
        args
    };
    let detail = builder
        .tuple(&[fun, args])
        .map_err(|e| VmError::Unsupported(format!("exception allocation {e:?}")))?;
    builder
        .tuple(&[Term::atom(kind), detail])
        .map_err(|e| VmError::Unsupported(format!("exception allocation {e:?}")))
}

impl Vm {
    /// `reg[..live]` of `esdp->registers`, the roots of a collection the scheduler does for the
    /// running process.
    // Port of erts/emulator/beam/erl_process.h (erts_proc_sched_data(c_p)->registers),
    // OTP-29.1.1.
    pub(crate) fn reg_prefix<'a>(&self, live: usize) -> Result<&'a mut [Term], VmError> {
        let registers = arinsal_sched::erts_get_scheduler_data::<crate::Process, _>(|esdp| {
            arinsal_sched::erts_sched_registers(esdp)
                .registers_addr
                .get()
        })
        .unwrap_or(0);
        crate::native_hooks::registers_at(registers as *mut arinsal_beamasm::SchedulerRegisters)
            .and_then(|registers| registers.x_reg_array.get_mut(..live))
            .ok_or_else(|| VmError::Unsupported("no scheduler registers".into()))
    }

    /// `reg`, the whole register array of `esdp->registers`.
    pub(crate) fn x_regs<'a>(&self) -> Result<&'a mut [Term], VmError> {
        self.reg_prefix(crate::proc_create::MAX_REG)
    }

    pub(super) fn eval_erlang_fun_builtin(
        &mut self,
        function: &str,
        args: &[Term],
    ) -> Option<Result<EvalResult, VmError>> {
        let arity = args.len();
        let result = match (function, arity) {
            // erts runs every call in a process: these BIFs read and write the scheduler's
            // `reg`, which only a scheduled process has.
            ("apply", 2 | 3) | ("make_fun", 3) | ("fun_info", 1 | 2) | ("fun_info_mfa", 1) => {
                self.eval_in_scheduled_process("erlang", function, args)
            }
            _ => return None,
        };
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn make_fun_keeps_arguments_live_under_gc_stress() {
        const CHILD: &str = "ARINSAL_MAKE_FUN_GC_STRESS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "funs::tests::make_fun_keeps_arguments_live_under_gc_stress",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("ARINSAL_GC_STRESS", "1")
                .env("ARINSAL_GC_VERIFY", "1")
                .status()
                .unwrap();
            assert!(status.success(), "GC stress child failed: {status}");
            return;
        }

        let reference = arinsal_difftest::RefErl::start()
            .expect("the regression test requires the reference erl");
        let beam = reference
            .compile_named(
                "vm_make_fun_gc_stress",
                "-module(vm_make_fun_gc_stress). -export([run/2]). run(A,B) -> F = fun() -> ok end, {A,B,F}.",
                &[],
            )
            .unwrap();
        let mut vm = crate::boot::test_node();
        vm.load_bytes(&beam).unwrap();
        let args = [Term::small(17).unwrap(), Term::small(29).unwrap()];
        let result = vm
            .eval_scheduled("vm_make_fun_gc_stress", "run", &args, 1)
            .unwrap();
        let arinsal_etf::OwnedTerm::Tuple(items) = &result.term else {
            panic!("expected {{17, 29, Fun}}, got {:?}", result.term);
        };
        assert_eq!(items[0], arinsal_etf::OwnedTerm::Int(17));
        assert_eq!(items[1], arinsal_etf::OwnedTerm::Int(29));
    }
}
