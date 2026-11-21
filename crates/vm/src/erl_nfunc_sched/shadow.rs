//! The dirty shadow process: the `Process` a dirty scheduler runs a dirty BIF or NIF body on
//! while the real process's main lock is released.
//!
//! Port of erts/emulator/beam/erl_nfunc_sched.h (erts_make_dirty_shadow_proc,
//! erts_cache_dirty_shadow_proc, erts_flush_dirty_shadow_proc) and erl_process.c:6032
//! (init_scheduler_data: `esdp->dirty_shadow_process`), OTP-29.1.1.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use arinsal_term::{ProcessHeap, Term};

use crate::Process;
use crate::process::SchedulerData;

/// `sproc->static_flags & ERTS_STC_FLG_SHADOW_PROC` with `sproc->next`: the process a dirty
/// shadow process stands for while a dirty job runs on it.
#[derive(Default, Clone)]
pub(crate) struct ShadowNext {
    /// `sproc->common.id`, the real process's id.
    pub(crate) id: Option<arinsal_sched::Pid>,
    /// `ERTS_PROC_IS_EXITING(sproc->next)`: the exit flag the real process sets when it exits
    /// while the job runs without its main lock.
    pub(crate) exiting: Option<Arc<AtomicBool>>,
    /// `ERTS_PROC_GET_NFUNC_TRAP_WRAPPER(sproc->next)`: the real process's wrapper, which
    /// `erts_schedule_bif` on the shadow writes with the real process's main lock.
    pub(crate) nep: Option<super::NfuncPtr>,
}

impl ShadowNext {
    /// `ERTS_PROC_IS_EXITING(sproc->next)`.
    pub(crate) fn exiting(&self) -> bool {
        self.exiting
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
    }
}

/// `p->next` of a dirty shadow process `p` (`p->static_flags & ERTS_STC_FLG_SHADOW_PROC`), or
/// `None` for a real process.
pub(crate) fn shadow_next(p: &Process) -> Option<ShadowNext> {
    p.cold.as_ref()?.dirty_shadow.clone()
}

// erts shadow processes allocate in heap fragments; this is the first fragment's size.
const SHADOW_HEAP_WORDS: usize = 256;

fn shadow_heap() -> ProcessHeap {
    ProcessHeap::with_words_for_type(
        SHADOW_HEAP_WORDS,
        arinsal_alloc::typed::ErtsAlcType::HEAP_FRAG,
    )
}

/// A dirty scheduler's `dirty_shadow_process`.
///
/// Port of erts/emulator/beam/erl_process.c:6032-6040 (init_scheduler_data:
/// `erts_init_empty_process(shadow_proc)`, `static_flags = ERTS_STC_FLG_SHADOW_PROC`),
/// OTP-29.1.1.
pub(crate) fn erts_init_dirty_shadow_proc() -> Box<Process> {
    let mut sproc = Box::new(Process::default());
    sproc.cold_mut().dirty_shadow = Some(ShadowNext::default());
    sproc
}

/// Whether `p` is a dirty shadow process (`p->static_flags & ERTS_STC_FLG_SHADOW_PROC`).
pub(crate) fn is_dirty_shadow_proc(p: &Process) -> bool {
    p.cold
        .as_ref()
        .is_some_and(|cold| cold.dirty_shadow.is_some())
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
    let exiting = c_p.dirty_exit_flag();
    let nep = super::get_nfunc_trap_wrapper(c_p).map(|nep| super::NfuncPtr(nep.as_ptr()));
    let next = sproc
        .cold_mut()
        .dirty_shadow
        .as_mut()
        .expect("ERTS_STC_FLG_SHADOW_PROC");
    // sproc->next = c_p; sproc->common.id = c_p->common.id.
    next.id = c_p.self_pid();
    next.exiting = Some(exiting);
    next.nep = nep;
    sproc.heap.abi.self_pid = c_p.heap.abi.self_pid;
    sproc.runtime = c_p.runtime;
    erts_cache_dirty_shadow_proc(&mut sproc);
    sproc
}

/// Port of erts/emulator/beam/erl_nfunc_sched.h (erts_cache_dirty_shadow_proc), OTP-29.1.1.
///
/// erts points the shadow's `htop`/`stop` at the free words of `c_p`'s heap and starts it with
/// no `mbuf` and an empty off-heap list. The shadow here starts on an empty heap fragment
/// block: [`erts_flush_dirty_shadow_proc`] moves it to `c_p->htop` when it fits there.
fn erts_cache_dirty_shadow_proc(sproc: &mut Process) {
    sproc.heap = shadow_heap();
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
    roots: &mut [&mut Term],
) {
    debug_assert_eq!(
        sproc
            .cold
            .as_ref()
            .and_then(|cold| cold.dirty_shadow.as_ref())
            .and_then(|next| next.id),
        c_p.self_pid()
    );
    let heap = std::mem::take(&mut sproc.heap);
    if c_p.heap.flush_dirty_shadow(heap, roots).is_err() {
        // A shadow heap never has a stack or an old generation.
        unreachable!("dirty shadow heap is standalone");
    }
    if let Some(next) = sproc
        .cold
        .as_deref_mut()
        .and_then(|cold| cold.dirty_shadow.as_mut())
    {
        *next = ShadowNext::default();
    }
    esdp.dirty_shadow_process.set(Some(sproc));
}
