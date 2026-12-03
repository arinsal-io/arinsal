//! Dirty jobs executed without the process's task cell (the erts main process lock), so
//! the dirty signal handler processes can handle the process's signals meanwhile.
//!
//! Port of erts/emulator/beam/erl_nif.c:426 (erts_call_dirty_nif) and bif.c:5760
//! (erts_call_dirty_bif), OTP-29.1.1.

use std::any::Any;
use std::sync::atomic::Ordering;

use crate::Process;

/// What a dirty job hands back to its process.
pub(crate) enum DirtyDone {
    Nif(arinsal_term::Term, arinsal_nif::ErlNifEnv, *mut Process),
    Bif(crate::natives::bif::DirtyBifDone, Box<Process>),
}

/// Whether the process whose NIF is running is exiting.
///
/// The dirty NIF environment points to a shadow process whose `next` links to the real
/// process, where erts reads `c_p->state` directly.
pub(crate) fn current_process_exiting() -> bool {
    crate::natives::nif::current_process_exiting()
}

impl Process {
    /// Take back a finished dirty job: what its shadow process built moves onto the process
    /// heap when it fits, and stays in heap fragments otherwise; the shadow process returns to
    /// the scheduler.
    ///
    /// Port of erts/emulator/beam/erl_nif.c:551 (full_flush_env), bif.c:5847
    /// (erts_call_dirty_bif) and erl_nfunc_sched.h (erts_flush_dirty_shadow_proc), OTP-29.1.1.
    pub(crate) fn finish_dirty_job(
        c_p: &mut crate::process::CP<'_>,
        result: Box<dyn Any>,
        esdp: &crate::process::SchedulerData,
    ) {
        let done = result
            .downcast::<DirtyDone>()
            .expect("dirty call returns its result and shadow");
        // erl_nif.c:529 and bif.c:5815: a shadow still flushes when its real process is
        // EXITING, but leaves the exit PC and registers belonging to the normal scheduler.
        let exiting = |c_p: &crate::process::CP<'_>| {
            c_p.state().load(Ordering::Acquire) & arinsal_sched::psflg::EXITING != 0
        };
        let (sproc, env) = match *done {
            DirtyDone::Nif(result, mut env, shadow) => {
                crate::natives::nif::clear_dirty_nif(esdp, c_p, shadow);
                if !exiting(c_p) {
                    crate::process::erts_dirty_sched_x_reg_array(|reg| {
                        crate::natives::nif::erts_call_dirty_nif_finish(
                            c_p, shadow, &mut env, result, reg,
                        )
                    });
                }
                env.flush_env();
                (
                    crate::raw::dirty_shadow::reclaim_dirty_nif_shadow(shadow),
                    Some(env),
                )
            }
            DirtyDone::Bif(done, shadow) => {
                if !exiting(c_p) {
                    crate::process::erts_dirty_sched_x_reg_array(|reg| {
                        crate::natives::bif::erts_call_dirty_bif_finish(c_p, done, reg)
                    });
                }
                (shadow, None)
            }
        };
        // Port of erts/emulator/beam/erl_process.c (erts_dirty_process_main: the process
        // returns to a normal run queue), OTP-29.1.1: the finish halves wrote the
        // continuation into `c_p->i` and `c_p->arity`, which process_main jumps to.
        crate::erl_nfunc_sched::erts_flush_dirty_shadow_proc(esdp, sproc, c_p);
        drop(env);
    }
}
