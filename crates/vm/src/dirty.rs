//! Dirty jobs executed without the process's task cell (the erts main process lock), so
//! the dirty signal handler processes can handle the process's signals meanwhile.
//!
//! Port of erts/emulator/beam/erl_nif.c:426 (erts_call_dirty_nif) and bif.c:5760
//! (erts_call_dirty_bif), OTP-29.1.1.

use arinsal_sched::{DirtyJob, DirtyKind};
use std::any::Any;

use crate::Process;

/// What a dirty job hands back to its process.
pub(crate) enum DirtyDone {
    Nif(crate::natives::nif::DirtyNifResult),
    Bif(crate::natives::bif::DirtyBifDone),
}

/// A dirty job body: it runs on the scheduler's dirty shadow process, made for the job's
/// process by `erts_make_dirty_shadow_proc`.
pub(crate) type ShadowJob = Box<dyn FnOnce(&mut Process) -> DirtyDone>;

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
        _kind: DirtyKind,
        esdp: &crate::process::SchedulerData,
    ) -> Option<DirtyJob> {
        let job = self.next_dirty_job()?;
        let mut sproc = crate::erl_nfunc_sched::erts_make_dirty_shadow_proc(esdp, self);
        let job: DirtyJob = Box::new(move || {
            let done = job(&mut sproc);
            Box::new((done, sproc)) as Box<dyn Any>
        });
        Some(job)
    }

    fn next_dirty_job(&mut self) -> Option<ShadowJob> {
        if self.dirty_exiting() {
            return None;
        }
        self.verify_dirty_gc_roots(crate::process::switched_out_live(self), "dirty job entry");
        // Port of erts/emulator/beam/beam_common.c:271-274 (erts_dirty_process_main:
        // `c_p->current = erts_code_to_codemfa(I)` before the dirty call), OTP-29.1.1.
        if let Some(codemfa) = crate::erl_nfunc_sched::trampoline_codemfa(self) {
            self.heap.abi.current = codemfa.cast();
        }
        // Port of erts/emulator/beam/beam_common.c (erts_dirty_process_main:
        // `BeamIsOpCode(*c_p->i, op_call_nif_WWW)` -> erts_call_dirty_nif), OTP-29.1.1.
        if crate::erl_nfunc_sched::i_is_call_nif(self) {
            let job = crate::natives::nif::DirtyNifJob::new(self);
            return Some(Box::new(move |sproc: &mut Process| {
                let result =
                    crate::process::erts_dirty_sched_x_reg_array(|reg| job.run(sproc, reg));
                DirtyDone::Nif(result)
            }));
        }
        // Port of erts/emulator/beam/beam_common.c (erts_dirty_process_main:
        // `BeamIsOpCode(*c_p->i, op_call_bif_W)` -> erts_call_dirty_bif), OTP-29.1.1.
        if crate::erl_nfunc_sched::i_is_call_bif(self) {
            return Some(crate::natives::bif::erts_call_dirty_bif(self));
        }
        None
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
        let Ok(done) = result.downcast::<(DirtyDone, Box<Process>)>() else {
            return;
        };
        let (done, sproc) = *done;
        match done {
            DirtyDone::Nif(result) => {
                crate::process::erts_dirty_sched_x_reg_array(|reg| {
                    crate::natives::nif::erts_call_dirty_nif_finish(self, result, reg)
                });
            }
            DirtyDone::Bif(done) => {
                crate::process::erts_dirty_sched_x_reg_array(|reg| {
                    crate::natives::bif::erts_call_dirty_bif_finish(self, done, reg)
                });
            }
        }
        crate::erl_nfunc_sched::erts_flush_dirty_shadow_proc(esdp, sproc, self);
        // Port of erts/emulator/beam/erl_process.c (erts_dirty_process_main: the process
        // returns to a normal run queue) and jit/arm/process_main.cpp:235-317 (schedule-in:
        // `br c_p->i`), OTP-29.1.1: the finish halves wrote the continuation into `c_p->i`
        // and `c_p->arity`; the arm Rust process_main enters it the same way.
        #[cfg(target_arch = "aarch64")]
        if !self.dirty_exiting() {
            crate::native_bridge::resume_at_i(self);
        }
    }

    /// Record that this process exited while executing a dirty job. Call it before the
    /// exit releases the cold state, so the running job's flag is seen.
    pub(crate) fn set_dirty_exited(&mut self) {
        self.slice_mut().dirty_exited = true;
    }
}
