//! Resumable BIF calls and their private continuation exports.
// Port of erts/emulator/beam/bif.c (ERTS_BIF_YIELD), OTP-29.1.1.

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

/// `ERTS_VBUMP_ALL_REDS`: the rest of the slice is given up without being the process's own
/// work. The scheduler leaves the process at the next reduction check, and `virtual_reds`
/// keeps the given-up amount out of the process's reduction count.
pub(crate) fn vbump_all_reds(c_p: &mut crate::CP<'_>) {
    crate::natives::raw::erts_vbump_all_reds(c_p.as_ptr());
}

#[cfg(test)]
mod export_trap_tests {
    use arinsal_etf::OwnedTerm;
    use arinsal_term::Term;
    use arinsal_term::TermBuilder;
    use arinsal_term::global_atoms;

    /// A collection between the trap and its resume must keep the trapped arguments: they are
    /// live X registers (erts `reg[0..n]`), and the export is read back from `c_p->current`.
    #[test]
    fn export_trap_arguments_survive_a_collection_while_trapped() {
        let mut process = crate::boot::test_empty_process();
        let tuple = TermBuilder::new(&mut process.heap)
            .tuple(&[Term::small(7).unwrap(), Term::small(8).unwrap()])
            .unwrap();
        let false_atom = Term::atom(global_atoms().intern("false").unwrap());
        let true_atom = Term::atom(global_atoms().intern("true").unwrap());
        let entry = crate::signals::flush_monitor_messages_export();
        let args = [tuple, false_atom, true_atom];
        let mut reg = vec![Term::NIL; 8];
        crate::natives::bif::erts_bif_prep_trap(&mut process.c_p(), &mut reg, entry, &args);
        assert!(process.heap.gc_enabled(), "export traps keep GC enabled");

        // A collection while the process is scheduled out (copy_out_registers, then
        // copy_in_registers at the next schedule-in): the saved X registers are the roots.
        let live = usize::from(process.heap.abi.arity);
        similar_asserts::assert_eq!(live, args.len());
        process.c_p().copy_out_registers(&reg);
        crate::proc_create::raw::collect_arg_reg(&mut *process, live);
        reg.fill(Term::NIL);
        process.copy_in_registers(&mut reg);

        similar_asserts::assert_eq!(
            process.heap.abi.i,
            crate::beam_jit_main::beam_bif_export_trap()
        );
        similar_asserts::assert_eq!(
            process.heap.abi.current,
            std::ptr::from_ref(&entry.info.mfa).cast()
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
