pub use crate::proc_ref::raw::with_task_main_lock;
mod ets;

// Port of erts/emulator/beam/erl_threads.h (erts_rwmtx_set_reader_group), OTP-29.1.1.
pub(super) fn erts_rwmtx_set_reader_group(group: usize) {
    let group = u16::try_from(group).expect("reader group fits the ethread index");
    // SAFETY: scheduler bind callbacks run between slices and hold no ethread rwmutex.
    unsafe { arinsal_alloc::ethread::ethr_rwmutex_set_reader_group(group) }
        .expect("scheduler reader group");
}

// Port of erts/emulator/beam/erl_threads.h (erts_thr_set_main_status), OTP-29.1.1.
pub(super) fn erts_thr_set_main_status(on: bool, no: usize) {
    let index = if on {
        u16::try_from(no).expect("scheduler number fits the ethread index")
    } else {
        0
    };
    // SAFETY: each normal scheduler owns its index. The lifecycle call sites hold no
    // ethread rwmutex while switching between the scheduler's private slot and slot zero.
    unsafe { arinsal_alloc::ethread::ethr_set_main_thread_status(on, index) }
        .expect("scheduler main-thread status");
}
