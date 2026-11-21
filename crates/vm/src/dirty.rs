//! Dirty jobs executed without the process's task cell (the erts main process lock), so
//! the dirty signal handler processes can handle the process's signals meanwhile.
//!
//! Port of erts/emulator/beam/erl_nif.c:426 (erts_call_dirty_nif) and bif.c:5760
//! (erts_call_dirty_bif), OTP-29.1.1.

use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arinsal_sched::{DirtyJob, DirtyKind};
use arinsal_term::Term;

use crate::Process;

/// What a dirty job hands back to its process.
pub(crate) enum DirtyDone {
    Nif(crate::natives::nif::DirtyNifResult),
    Bif(crate::natives::bif::DirtyBifDone),
}

/// A dirty job body: it runs on the scheduler's dirty shadow process, made for the job's
/// process by `erts_make_dirty_shadow_proc`.
pub(crate) type ShadowJob = Box<dyn FnOnce(&mut Process) -> DirtyDone>;

thread_local! {
    /// Exit flag of the process whose dirty job runs on this thread.
    static JOB_EXIT_FLAG: std::cell::RefCell<Option<Arc<AtomicBool>>> =
        const { std::cell::RefCell::new(None) };
}

/// Whether the process whose dirty job runs on this thread is exiting; NIF hook for
/// `enif_is_current_process_alive`. Outside dirty jobs the caller holds its process and
/// it is not exiting.
pub(crate) fn current_process_exiting() -> bool {
    JOB_EXIT_FLAG.with(|flag| {
        flag.borrow()
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    })
}

/// Run `job` with `flag` as this thread's current dirty process exit flag.
fn with_exit_flag(flag: Arc<AtomicBool>, job: DirtyJob) -> DirtyJob {
    Box::new(move || {
        let previous = JOB_EXIT_FLAG.with(|slot| slot.replace(Some(flag)));
        let result = job();
        JOB_EXIT_FLAG.with(|slot| *slot.borrow_mut() = previous);
        result
    })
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
        Some(with_exit_flag(self.dirty_exit_flag(), job))
    }

    fn next_dirty_job(&mut self) -> Option<ShadowJob> {
        if self.dirty_exiting() {
            return None;
        }
        self.verify_dirty_gc_roots(crate::process::switched_out_live(self), "dirty job entry");
        // Port of erts/emulator/beam/beam_common.c (erts_dirty_process_main:
        // `BeamIsOpCode(*c_p->i, op_call_nif_WWW)` -> erts_call_dirty_nif), OTP-29.1.1.
        if crate::erl_nfunc_sched::i_is_call_nif(self) {
            let job = crate::natives::nif::DirtyNifJob::new(self)?;
            let runtime = self.runtime;
            let pid = self.self_pid();
            let mfa = crate::erl_nfunc_sched::trampoline_mfa(self);
            return Some(Box::new(move |sproc: &mut Process| {
                if let (Some(runtime), Some(pid), Some((module, function, arity))) =
                    (&runtime, pid, mfa)
                {
                    let _ = crate::natives::nif::with_dirty_trace_emission(|| {
                        crate::trace::emit_dirty_running(
                            runtime, pid, "in", module, function, arity,
                        );
                    });
                }
                let result = job.run(&mut sproc.heap);
                if let (Some(runtime), Some(pid)) = (&runtime, pid) {
                    let finalizer = match &result {
                        crate::natives::nif::DirtyNifResult::Value(_) => {
                            Some("dirty_nif_finalizer")
                        }
                        crate::natives::nif::DirtyNifResult::Exception(_)
                        | crate::natives::nif::DirtyNifResult::BadReturn => {
                            Some("dirty_nif_exception")
                        }
                        crate::natives::nif::DirtyNifResult::Rescheduled { .. } => None,
                    };
                    if let Some(function) = finalizer {
                        let _ = crate::natives::nif::with_dirty_trace_emission(|| {
                            crate::trace::emit_dirty_running(
                                runtime,
                                pid,
                                "out",
                                "erts_internal",
                                function,
                                1,
                            );
                        });
                    }
                }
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
        let mut nif = None;
        let mut bif = None;
        match done {
            DirtyDone::Nif(result) => nif = Some(result),
            DirtyDone::Bif(done) => bif = Some(done),
        }
        {
            let mut roots: Vec<&mut Term> = Vec::new();
            if let Some(done) = bif.as_mut() {
                roots.extend(done.roots_mut());
            }
            match nif.as_mut() {
                Some(
                    crate::natives::nif::DirtyNifResult::Value(term)
                    | crate::natives::nif::DirtyNifResult::Exception(term),
                ) => roots.push(term),
                Some(crate::natives::nif::DirtyNifResult::Rescheduled { reg, .. }) => {
                    roots.extend(reg.iter_mut())
                }
                _ => {}
            }
            crate::erl_nfunc_sched::erts_flush_dirty_shadow_proc(esdp, sproc, self, &mut roots);
        }
        if let Some(result) = nif {
            crate::natives::nif::erts_call_dirty_nif_finish(self, result);
        }
        if let Some(done) = bif {
            crate::natives::bif::erts_call_dirty_bif_finish(self, done);
        }
    }

    /// Flag a dirty job observes to see that its process is exiting.
    ///
    /// Port of erts/emulator/beam/erl_process.h (`ERTS_PROC_IS_EXITING` on the real
    /// process of a dirty shadow process), OTP-29.1.1.
    pub(crate) fn dirty_exit_flag(&mut self) -> Arc<AtomicBool> {
        let exited = self.dirty_exiting();
        Arc::clone(
            self.cold_mut()
                .dirty_exit_flag
                .get_or_insert_with(|| Arc::new(AtomicBool::new(exited))),
        )
    }

    /// Record that this process exited while executing a dirty job. Call it before the
    /// exit releases the cold state, so the running job's flag is seen.
    pub(crate) fn set_dirty_exited(&mut self) {
        self.slice_mut().dirty_exited = true;
        let cold = self.cold_mut();
        if let Some(flag) = cold.dirty_exit_flag.as_ref() {
            flag.store(true, Ordering::Release);
        }
    }
}
