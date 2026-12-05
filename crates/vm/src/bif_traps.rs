//! Resumable BIF calls and their private continuation exports.
// Port of erts/emulator/beam/bif.c (erts_init_trap_export and ERTS_BIF_YIELD), OTP-29.1.1.

use super::*;
use arinsal_term::{ExportEntry, global_atoms};
use std::sync::OnceLock;

/// The data of a trap context's magic binary: the C context struct (`ErtsAppendContext`,
/// `TTBContext`, ...) inline in the magic binary, mutated in place by the owning process as
/// erts does through ERTS_MAGIC_BIN_DATA. A local type so that every context gets its own named
/// destructor.
#[repr(transparent)]
pub(crate) struct TrapContext<T>(pub(crate) T);

impl<T> TrapContext<T> {
    pub(crate) fn new(context: T) -> Self {
        Self(context)
    }
}

impl<T> std::ops::Deref for TrapContext<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

// SAFETY: a trap context is created by the BIF that traps and reachable only through the trap
// term in that process's own registers (erts ERTS_MAGIC_BIN_DATA of a trap export's state); the
// process runs on one scheduler thread at a time, so no two accesses to the payload overlap.
unsafe impl<T> arinsal_term::ExclusiveMagicPayload for TrapContext<T> where
    TrapContext<T>: arinsal_term::MagicPayload
{
}

impl<T> std::ops::DerefMut for TrapContext<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

static DSEND_CONTINUE_EXPORT: OnceLock<ExportEntry> = OnceLock::new();

/// Initializes a module's hidden trap export the way `erts_init_trap_export` does.
// Port of erts/emulator/beam/bif.c:5504-5520 (erts_init_trap_export), OTP-29.1.1.
pub(crate) fn init_hidden_export(
    slot: &'static OnceLock<ExportEntry>,
    module: &str,
    function: &str,
    arity: u32,
    bif: usize,
) -> &'static ExportEntry {
    slot.get_or_init(|| {
        let atoms = global_atoms();
        let module = atoms.intern(module).expect("trap export module atom");
        let function = atoms.intern(function).expect("trap export function atom");
        init_trap_export(module, function, arity, bif)
    })
}

/// Initialize a hidden BIF export from its MFA atoms.
// Port of erts/emulator/beam/bif.c (erts_init_trap_export), OTP-29.1.1.
pub(crate) fn init_trap_export(
    module: arinsal_term::Atom,
    function: arinsal_term::Atom,
    arity: u32,
    bif: usize,
) -> ExportEntry {
    let export = ExportEntry::with_addresses(
        module,
        function,
        arity,
        crate::beam_jit_main::beam_export_trampoline(),
        crate::beam_jit_main::beam_save_calls_export(),
    );
    export.set_trampoline_op(arinsal_term::OP_CALL_BIF_W);
    export.set_trampoline_address(bif);
    export
}

/// The `Export *` installed by `erts_export_put` for a regular trap target.
// Port of erts/emulator/beam/export.c:204-226 (erts_export_put), OTP-29.1.1.
pub(crate) fn init_export_ref(
    slot: &OnceLock<&'static ExportEntry>,
    module: &str,
    function: &str,
    arity: u32,
) -> &'static ExportEntry {
    slot.get_or_init(|| {
        let atoms = global_atoms();
        let module = atoms.intern(module).expect("trap export module atom");
        let function = atoms.intern(function).expect("trap export function atom");
        crate::export::erts_export_get_or_make_stub(module, function, arity)
    })
}

/// `dsend_continue_trap_export`, initialized with the other `bif.c` exports.
pub(crate) fn init_bif_c_trap_exports() {
    init_hidden_export(
        &DSEND_CONTINUE_EXPORT,
        "erts_internal",
        "dsend_continue_trap",
        1,
        crate::bif_table::bif!(crate::natives::bif::dsend_continue_trap_1),
    );
}

pub(crate) fn dsend_continue_export() -> &'static ExportEntry {
    DSEND_CONTINUE_EXPORT
        .get()
        .expect("dsend_continue_trap_export initialized by erl_init")
}

/// `ERTS_VBUMP_ALL_REDS`: the rest of the slice is given up without being the process's own
/// work. The scheduler leaves the process at the next reduction check, and `virtual_reds`
/// keeps the given-up amount out of the process's reduction count.
pub(crate) fn vbump_all_reds(process: &mut Process) {
    crate::natives::raw::erts_vbump_all_reds(std::ptr::from_mut(process));
}

#[cfg(test)]
mod export_trap_tests {
    use super::*;
    use arinsal_etf::OwnedTerm;
    use arinsal_term::TermBuilder;

    /// A collection between the trap and its resume must keep the trapped arguments: they are
    /// live X registers (erts `reg[0..n]`), and the export is read back from `c_p->current`.
    #[test]
    fn export_trap_arguments_survive_a_collection_while_trapped() {
        let mut process = Process::new(crate::boot::test_runtime());
        arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
        let tuple = TermBuilder::new(&mut process.heap)
            .tuple(&[Term::small(7).unwrap(), Term::small(8).unwrap()])
            .unwrap();
        let false_atom = Term::atom(global_atoms().intern("false").unwrap());
        let true_atom = Term::atom(global_atoms().intern("true").unwrap());
        let trap = crate::ExportTrap::new(
            crate::signals::flush_monitor_messages_export(),
            vec![tuple, false_atom, true_atom],
        );
        let mut reg = vec![Term::NIL; 8];
        crate::natives::bif::erts_bif_prep_trap(&mut process, &mut reg, trap.entry, &trap.args);
        assert!(process.heap.gc_enabled(), "export traps keep GC enabled");

        // A collection while the process is scheduled out (copy_out_registers, then
        // copy_in_registers at the next schedule-in): the saved X registers are the roots.
        let live = usize::from(process.heap.abi.arity);
        similar_asserts::assert_eq!(live, trap.args.len());
        process.copy_out_registers(&reg);
        crate::proc_create::raw::collect_arg_reg(&mut process, live);
        reg.fill(Term::NIL);
        process.copy_in_registers(&mut reg);

        similar_asserts::assert_eq!(
            process.heap.abi.i as usize,
            crate::beam_jit_main::beam_bif_export_trap()
        );
        similar_asserts::assert_eq!(
            process.heap.abi.current,
            std::ptr::from_ref(&trap.entry.info.mfa).cast()
        );
        similar_asserts::assert_eq!(process.heap.abi.exc.freason, arinsal_term::exc::TRAP);
        similar_asserts::assert_eq!(
            arinsal_term::to_owned(reg[0]).unwrap(),
            OwnedTerm::Tuple(vec![OwnedTerm::Int(7), OwnedTerm::Int(8)])
        );
        similar_asserts::assert_eq!(reg[1], false_atom);
        similar_asserts::assert_eq!(reg[2], true_atom);
    }
}
