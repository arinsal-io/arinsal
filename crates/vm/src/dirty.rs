//! Dirty jobs executed without the process's task cell (the erts main process lock), so
//! the dirty signal handler processes can handle the process's signals meanwhile.
//!
//! Port of erts/emulator/beam/erl_nif.c:426 (erts_call_dirty_nif) and bif.c:5760
//! (erts_call_dirty_bif), OTP-29.1.1.

use arinsal_sched::{DirtyJob, DirtyKind};
use std::any::Any;
use std::sync::atomic::AtomicU32;

use crate::Process;

/// What a dirty job hands back to its process.
pub(crate) enum DirtyDone {
    Nif(arinsal_term::Term, arinsal_nif::ErlNifEnv),
    Bif(crate::natives::bif::DirtyBifDone),
}

/// Whether the process whose NIF is running is exiting.
///
/// The dirty NIF environment points to a shadow process whose `next` links to the real
/// process, where erts reads `c_p->state` directly.
pub(crate) fn current_process_exiting() -> bool {
    crate::natives::nif::current_process_exiting()
}

impl Process {
    /// The dirty job this process executes next on a dirty scheduler of `kind`, on that
    /// scheduler's dirty shadow process.
    ///
    /// Port of erts/emulator/beam/bif.c:5792 and erl_nif.c:453 (erts_call_dirty_bif and
    /// erts_call_dirty_nif call `erts_make_dirty_shadow_proc(esdp, c_p)` with the main lock
    /// held, then release it around the call), OTP-29.1.1.
    pub(crate) fn take_dirty_job(
        &mut self,
        state: &AtomicU32,
        _kind: DirtyKind,
        esdp: &crate::process::SchedulerData,
    ) -> DirtyJob {
        let live = crate::process::switched_out_live(self);
        crate::proc_create::raw::verify_dirty_gc_roots(self, live, "dirty job entry");
        // Port of erts/emulator/beam/beam_common.c:271-274 (erts_dirty_process_main:
        // `c_p->current = erts_code_to_codemfa(I)` before the dirty call), OTP-29.1.1.
        let codemfa = crate::erl_nfunc_sched::trampoline_codemfa(self)
            .expect("dirty execution starts at its native trampoline");
        self.heap.abi.current = codemfa.cast();
        // Port of erts/emulator/beam/beam_common.c (erts_dirty_process_main:
        // `BeamIsOpCode(*c_p->i, op_call_nif_WWW)` -> erts_call_dirty_nif), OTP-29.1.1.
        // beam_common.c:279-285: the only alternatives are a dirty BIF or a dirty NIF.
        if crate::erl_nfunc_sched::i_is_call_bif(&self.psd, self.heap.abi.i as usize) {
            crate::natives::bif::erts_call_dirty_bif(self, state, esdp)
        } else {
            assert!(crate::erl_nfunc_sched::i_is_call_nif(
                &self.psd,
                self.heap.abi.i as usize
            ));
            crate::natives::nif::DirtyNifJob::new(self).prepare(self, state, esdp)
        }
    }

    /// Take back a finished dirty job: what its shadow process built moves onto the process
    /// heap when it fits, and stays in heap fragments otherwise; the shadow process returns to
    /// the scheduler.
    ///
    /// Port of erts/emulator/beam/erl_nif.c:551 (full_flush_env), bif.c:5847
    /// (erts_call_dirty_bif) and erl_nfunc_sched.h (erts_flush_dirty_shadow_proc), OTP-29.1.1.
    pub(crate) fn finish_dirty_job(
        &mut self,
        result: Box<dyn Any>,
        esdp: &crate::process::SchedulerData,
    ) {
        let done = result
            .downcast::<(DirtyDone, Box<Process>)>()
            .expect("dirty call returns its result and shadow");
        let (done, sproc) = *done;
        // erl_nif.c:529 and bif.c:5815: a shadow still flushes when its real process is
        // EXITING, but leaves the exit PC and registers belonging to the normal scheduler.
        let exiting = crate::raw::dirty_shadow::process_is_exiting(self);
        let env = match done {
            DirtyDone::Nif(result, mut env) => {
                assert!(esdp.current_nif.take().is_some());
                if !exiting {
                    crate::process::erts_dirty_sched_x_reg_array(|reg| {
                        crate::natives::nif::erts_call_dirty_nif_finish(self, &env, result, reg)
                    });
                }
                env.flush_env();
                Some(env)
            }
            DirtyDone::Bif(done) => {
                if !exiting {
                    crate::process::erts_dirty_sched_x_reg_array(|reg| {
                        crate::natives::bif::erts_call_dirty_bif_finish(self, done, reg)
                    });
                }
                None
            }
        };
        // Port of erts/emulator/beam/erl_process.c (erts_dirty_process_main: the process
        // returns to a normal run queue), OTP-29.1.1: the finish halves wrote the
        // continuation into `c_p->i` and `c_p->arity`, which process_main jumps to.
        crate::erl_nfunc_sched::erts_flush_dirty_shadow_proc(esdp, sproc, self);
        drop(env);
    }
}
