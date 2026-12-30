//! What the tests do in the place of shipped code that is too much of the runtime to be walked.
//! Each entry is the shipped text; when it changes, the build of the tests fails until somebody has
//! looked at the copy, and has changed the copy and the entry.

pub struct Copy {
    /// Where the copy is, below `src/`.
    pub copy: &'static str,
    /// Path below `crates/`.
    pub file: &'static str,
    /// Has to occur exactly once, up to the white space.
    pub shipped: &'static str,
}

pub const COPIES: &[Copy] = &[
    Copy {
        copy: "nif/resources.rs, load_and_purge",
        file: "vm/src/natives/erl_nif.rs",
        shipped: "raw::prepare_opened_rt(&lib);
            let retired = erts_change_running_code(|change| {",
    },
    Copy {
        copy: "nif/resources.rs, load_and_purge",
        file: "vm/src/natives/erl_nif.rs",
        shipped: "retired }); retired.release_later(); }",
    },
    Copy {
        copy: "nif/resources.rs, load_and_purge",
        file: "vm/src/natives/erl_nif.rs",
        shipped: "lib.deref_dynlib(); lib.deref_nifmod();",
    },
    Copy {
        copy: "nif/resources.rs, load_and_purge",
        file: "vm/src/code_ix.rs",
        shipped: "crate::erl_process::erts_with_thr_progress_blocked(|| {
            let result = change(&CodeChange {",
    },
    Copy {
        copy: "nif/raw.rs, deref",
        file: "nif/src/raw.rs",
        shipped: "pub(crate) fn deref<'a, T>(p: *const T) -> &'a T {",
    },
    Copy {
        copy: "nif.rs, erts_schedule_thr_prgr_later_cleanup_op",
        file: "vm/src/erl_process/aux_work_raw.rs",
        shipped: "let later = super::enqueue_later_op(esdp, later_func, later_data, lop);
            esdp.aux_work_data
                .haw_thr_prgr_later_cleanup_op_wakeup(later, size);",
    },
    Copy {
        copy: "nif.rs, erts_schedule_thr_prgr_later_cleanup_op",
        file: "erts_process/src/aux_work.rs",
        shipped: "thr_progress::haw_thr_prgr_later_cleanup_op_wakeup(
            self.erts_thr_prgr_data(),
            thr_progress::raw::aux_work_later_mut(self.later_cell()),
            val,
            size,
        );",
    },
    Copy {
        copy: "scheduler.rs, ErtsSchedulerData::schedule",
        file: "vm/src/erl_process/scheduler.rs",
        shipped: "own_rq.set_executing(false); scheduler_wait(esdp, &mut fcalls, &mut rq);",
    },
    Copy {
        copy: "scheduler.rs, ErtsRunQueue::add2runq",
        file: "vm/src/erl_process/run_queue_ops.rs",
        shipped: "rq.enqueue_process(prio, sched_p); rq.erts_notify_inc_runq();",
    },
    Copy {
        copy: "scheduler.rs, ErtsRunQueue::add2runq",
        file: "vm/src/erl_process/run_queue.rs",
        shipped: "pub(crate) fn enqueue_process(&'static self, prio: usize, p: ProcPtr) {
            self.lock().enqueue_process(prio, p); }",
    },
    Copy {
        copy: "scheduler.rs, handle_aux_work",
        file: "vm/src/erl_process/aux_work.rs",
        shipped: "aux_work = esdp.handle_delayed_aux_work_wakeup(aux_work, waiting);",
    },
    Copy {
        copy: "scheduler.rs, handle_aux_work",
        file: "vm/src/erl_process/aux_work.rs",
        shipped: "let (state, progress) = aux_work_raw::handle_misc_aux_work(aux_work_data);
            aux_work = misc_aux_work_clean(",
    },
    Copy {
        copy: "scheduler.rs, handle_aux_work",
        file: "vm/src/erl_process/aux_work.rs",
        shipped: "thr_queue::CleanState::Dirty => {
            set_aux_work_flags_tid(tid, ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC);
            aux_work |= ssi_aux_work_flags::ERTS_SSI_AUX_WORK_MISC;",
    },
    Copy {
        copy: "scheduler.rs, handle_aux_work",
        file: "vm/src/erl_process/aux_work.rs",
        shipped: "thr_progress::LaterOpHandle::Waiting | thr_progress::LaterOpHandle::Empty => {
            aux_work &= !ssi_aux_work_flags::ERTS_SSI_AUX_WORK_THR_PRGR_LATER_OP;",
    },
    Copy {
        copy: "scheduler.rs, RqHold",
        file: "vm/src/erl_process/run_queue.rs",
        shipped: "if self.guard.is_none() { self.guard = Some(self.rq.lock()); }",
    },
    Copy {
        copy: "scheduler.rs, erts_check_io",
        file: "vm/src/drv/check_io.rs",
        shipped: "Err(Errno::AGAIN) => continue,
            Err(Errno::INTR | Errno::TIMEDOUT) => return false,",
    },
    Copy {
        copy: "poll.rs, raw::save_kernel_result",
        file: "erts_process/src/erl_poll/raw.rs",
        shipped: "super::cleanup_wakeup_pipe(wake_read.as_fd(), &control.wakeup_state);",
    },
];
