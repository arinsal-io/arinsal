//! The dirty shadow process: the `Process` a dirty scheduler runs a dirty BIF or NIF body on
//! while the real process's main lock is released.
//!
//! Port of erts/emulator/beam/erl_nfunc_sched.h (erts_make_dirty_shadow_proc,
//! erts_cache_dirty_shadow_proc, erts_flush_dirty_shadow_proc) and erl_process.c:6032
//! (init_scheduler_data: `esdp->dirty_shadow_process`), OTP-29.1.1.

use arinsal_term::ProcessHeap;

use crate::Process;
use crate::process::SchedulerData;

const ERTS_STC_FLG_SHADOW_PROC: u8 = 1 << 1;

/// `p->next` of a dirty shadow process `p` (`p->static_flags & ERTS_STC_FLG_SHADOW_PROC`), or
/// `None` for a real process.
pub(crate) fn shadow_next(p: &Process) -> Option<crate::raw::dirty_shadow::ProcessLink> {
    p.cold.as_ref()?.next
}

/// A dirty scheduler's `dirty_shadow_process`.
///
/// Port of erts/emulator/beam/erl_process.c:6032-6040 (init_scheduler_data:
/// `erts_init_empty_process(shadow_proc)`, `static_flags = ERTS_STC_FLG_SHADOW_PROC`),
/// OTP-29.1.1.
pub(crate) fn erts_init_dirty_shadow_proc(
    runtime: &'static crate::process::Runtime,
) -> Box<Process> {
    let mut sproc = Box::new(Process::new(runtime));
    sproc.heap = ProcessHeap::empty_dirty_shadow();
    sproc.heap.abi.static_flags = ERTS_STC_FLG_SHADOW_PROC;
    sproc.cold_mut().next = None;
    sproc
}

/// Whether `p` is a dirty shadow process (`p->static_flags & ERTS_STC_FLG_SHADOW_PROC`).
pub(crate) fn is_dirty_shadow_proc(p: &Process) -> bool {
    p.heap.abi.static_flags & ERTS_STC_FLG_SHADOW_PROC != 0
}

/// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_make_dirty_shadow_proc), OTP-29.1.1:
/// takes the scheduler's shadow process, points it at `c_p` and caches `c_p`'s heap state in
/// it. The caller holds `c_p`'s main lock; [`erts_flush_dirty_shadow_proc`] gives it back.
pub(crate) fn erts_make_dirty_shadow_proc(esdp: &SchedulerData, c_p: &mut Process) -> Box<Process> {
    let mut sproc = esdp
        .dirty_shadow_process
        .take()
        .expect("a dirty scheduler has its dirty shadow process");
    debug_assert!(is_dirty_shadow_proc(&sproc));
    sproc.cold_mut().next = Some(crate::raw::dirty_shadow::ProcessLink::from_mut(c_p));
    sproc.runtime = c_p.runtime;
    erts_cache_dirty_shadow_proc(&mut sproc, c_p);
    sproc
}

/// erts points the shadow's heap cursors and backing blocks at `c_p`, with empty fragment and
/// off-heap lists.
// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_cache_dirty_shadow_proc), OTP-29.1.1.
fn erts_cache_dirty_shadow_proc(sproc: &mut Process, c_p: &Process) {
    let static_flags = sproc.heap.abi.static_flags;
    sproc.heap = c_p.heap.dirty_shadow_view();
    sproc.heap.abi.static_flags = static_flags;
}

/// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_flush_dirty_shadow_proc), OTP-29.1.1:
/// what the dirty job built on the shadow becomes part of `c_p`'s heap (`c_p->htop` moves past
/// it, or its fragments join `c_p->mbuf` and its off-heap list joins `c_p->off_heap`), and the
/// shadow returns to the scheduler. `roots` are the terms outside the shadow heap that point
/// into it. The caller holds `c_p`'s main lock again.
pub(crate) fn erts_flush_dirty_shadow_proc(
    esdp: &SchedulerData,
    mut sproc: Box<Process>,
    c_p: &mut Process,
) {
    debug_assert!(is_dirty_shadow_proc(&sproc));
    debug_assert!(
        shadow_next(&sproc).is_some_and(|next| { next.as_ptr() == std::ptr::from_mut(c_p) })
    );
    debug_assert_eq!(sproc.heap.abi.self_pid, c_p.heap.abi.self_pid);
    let static_flags = sproc.heap.abi.static_flags;
    let heap = std::mem::replace(&mut sproc.heap, ProcessHeap::empty_dirty_shadow());
    sproc.heap.abi.static_flags = static_flags;
    c_p.heap.flush_dirty_shadow(heap);
    esdp.dirty_shadow_process.set(Some(sproc));
}
