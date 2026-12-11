//! The dirty shadow process: the `Process` a dirty scheduler runs a dirty BIF or NIF body on
//! while the real process's main lock is released.
//!
//! Port of erts/emulator/beam/erl_nfunc_sched.h (erts_make_dirty_shadow_proc,
//! erts_cache_dirty_shadow_proc, erts_flush_dirty_shadow_proc) and erl_process.c:6032
//! (init_scheduler_data: `esdp->dirty_shadow_process`), OTP-29.1.1.

use arinsal_term::ProcessHeap;

use crate::process::{CP, SchedulerData};
use crate::{EmptyProcess, Process};

use arinsal_term::ERTS_STC_FLG_SHADOW_PROC;
use std::sync::atomic::Ordering;

/// `p->next` of a dirty shadow process `p` (`p->static_flags & ERTS_STC_FLG_SHADOW_PROC`), or
/// `None` for a real process.
pub(crate) fn shadow_next(p: &Process) -> Option<crate::raw::dirty_shadow::ProcessLink> {
    crate::raw::dirty_shadow::ProcessLink::from_shadow(p)
}

/// A dirty scheduler's `dirty_shadow_process`.
///
/// Port of erts/emulator/beam/erl_process.c:6032-6040 (init_scheduler_data:
/// `erts_init_empty_process(shadow_proc)`, `static_flags = ERTS_STC_FLG_SHADOW_PROC`),
/// OTP-29.1.1.
pub(crate) fn erts_init_dirty_shadow_proc() -> EmptyProcess {
    let sproc = EmptyProcess::shadow(ProcessHeap::empty_dirty_shadow());
    sproc
        .heap
        .abi
        .state
        .init_nob(crate::psflg::ACTIVE | crate::psflg::DIRTY_RUNNING | crate::psflg::PROXY);
    sproc
}

/// Whether `p` is a dirty shadow process (`p->static_flags & ERTS_STC_FLG_SHADOW_PROC`).
pub(crate) fn is_dirty_shadow_proc(p: &Process) -> bool {
    p.heap.abi.static_flags.intersects(ERTS_STC_FLG_SHADOW_PROC)
}

/// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_make_dirty_shadow_proc), OTP-29.1.1:
/// takes the scheduler's shadow process, points it at `c_p` and caches `c_p`'s heap state in
/// it. The caller holds `c_p`'s main lock; [`erts_flush_dirty_shadow_proc`] gives it back.
pub(crate) fn erts_make_dirty_shadow_proc(esdp: &SchedulerData, c_p: &CP<'_>) -> EmptyProcess {
    let mut sproc = esdp
        .dirty_shadow_process
        .take()
        .expect("a dirty scheduler has its dirty shadow process");
    debug_assert!(is_dirty_shadow_proc(&sproc));
    sproc
        .heap
        .abi
        .next
        .store(Process::abi_ptr(c_p.as_ptr()), Ordering::Relaxed);
    crate::raw::dirty_shadow::erts_cache_dirty_shadow_proc(&mut sproc.c_p(), c_p);
    sproc
}

/// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_flush_dirty_shadow_proc), OTP-29.1.1:
/// what the dirty job built on the shadow becomes part of `c_p`'s heap (`c_p->htop` moves past
/// it, or its fragments join `c_p->mbuf` and its off-heap list joins `c_p->off_heap`), and the
/// shadow returns to the scheduler. `roots` are the terms outside the shadow heap that point
/// into it. The caller holds `c_p`'s main lock again.
pub(crate) fn erts_flush_dirty_shadow_proc(
    esdp: &SchedulerData,
    mut sproc: EmptyProcess,
    c_p: &mut CP<'_>,
) {
    debug_assert!(is_dirty_shadow_proc(&sproc));
    debug_assert!(shadow_next(&sproc).is_some_and(|next| next.as_ptr() == c_p.as_ptr()));
    crate::proc_create::raw::with_process_heap(c_p, |process_heap| {
        debug_assert_eq!(
            sproc
                .heap
                .abi
                .common
                .id
                .load(std::sync::atomic::Ordering::Relaxed),
            process_heap
                .abi
                .common
                .id
                .load(std::sync::atomic::Ordering::Relaxed)
        );
        process_heap.flush_dirty_shadow(&mut sproc.heap);
    });
    esdp.dirty_shadow_process.set(Some(sproc));
}
