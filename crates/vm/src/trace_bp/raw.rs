//! Raw access to the `GenericBp` chains that hang off `ErtsCodeInfo.gen_bp`.
//!
//! Port of erts/emulator/beam/beam_bp.c and beam_bp.h (`GenericBp`, `ErtsCodeInfo.u.gen_bp`),
//! OTP-29.1.1. Readers (the breakpoint fragments, through `erts_generic_breakpoint`) walk the
//! chain without a lock and read only the active slot of each `GenericBp`; the holder of the
//! code modification permission (`BpNode::lock`) is the only writer, changes only the staging
//! slot and relinks the chain across code barriers, exactly as `set_function_break`,
//! `erts_install_additional_session_bp`, `consolidate_bp_data` and `erts_free_breakpoints` do.

use super::{BpNode, FastHash, GenericBpData, TimemHash};
use crate::Pid;
use crate::module::ModuleInstance;
use arinsal_alloc::ethread::{ErtsMtx, EthrMutexGuard};
use arinsal_term::ErtsCodeInfo;
use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

/// Port of erts/emulator/beam/beam_bp.h:85-94 (GenericBp), OTP-29.1.1: one per trace session
/// and function. `runtime` tags the VM instance the function belongs to.
pub(super) struct GenericBp {
    pub(super) runtime: usize,
    pub(super) session: u64,
    /// `orig_instr`: the code a call continues with after the breakpoint (the function's code,
    /// or for an export the address its trampoline saved).
    orig_instr: AtomicUsize,
    data: [UnsafeCell<GenericBpData>; 2],
    next: AtomicPtr<GenericBp>,
    next_to_free: AtomicPtr<GenericBp>,
    to_insert: AtomicPtr<GenericBp>,
}

// SAFETY: `data[ix]` is read without a lock only for the active index and written only by the
// holder of the code modification permission for the staging index (beam_bp.h: the two indices
// differ; `consolidate_bp_data` copies after the code barrier), and the links are atomic.
unsafe impl Sync for GenericBp {}

fn info(ci: usize) -> &'static ErtsCodeInfo {
    // SAFETY: callers pass the address of the `ErtsCodeInfo` of a function of a loaded module or
    // of an `Export.info`; both stay allocated while a breakpoint chain hangs off them (the
    // module's breakpoints are cleared before its code is purged, exports are never freed).
    unsafe { &*(ci as *const ErtsCodeInfo) }
}

fn deref(chain: *mut GenericBp) -> Option<&'static GenericBp> {
    // SAFETY: a non-null link is a `Box::into_raw` of `insert_session` that stays allocated
    // until `erts_free_breakpoints` after the code barrier that follows its unlinking.
    unsafe { chain.as_ref() }
}

/// `ci_rw->gen_bp = value`: a function's code info is written through the module's writable
/// alias, an export's directly.
// Port of erts/emulator/beam/beam_bp.c (set_break, erts_install_additional_session_bp,
// consolidate_bp_data), OTP-29.1.1.
fn set_head(ci: usize, instance: Option<&ModuleInstance>, value: usize) {
    match instance {
        Some(mi) => mi.code().native().write_gen_bp(ci, value),
        None => info(ci).gen_bp.store(value, Ordering::Release),
    }
}

/// `ci->gen_bp`.
pub(super) fn head(ci: usize) -> Option<&'static GenericBp> {
    deref(info(ci).gen_bp.load(Ordering::Acquire) as *mut GenericBp)
}

/// `for (g = ci->gen_bp; g; g = g->next)`.
pub(super) fn chain(ci: usize) -> impl Iterator<Item = &'static GenericBp> {
    std::iter::successors(head(ci), |g| g.next())
}

/// The chain as the writer sees it, which starts at a not yet linked `to_insert` session.
// Port of erts/emulator/beam/beam_bp.c:2113-2135 (get_bp_session, is_staging), OTP-29.1.1.
fn staging_chain(ci: usize) -> impl Iterator<Item = &'static GenericBp> {
    let first = head(ci).map(|g| deref(g.to_insert.load(Ordering::Acquire)).unwrap_or(g));
    std::iter::successors(first, |g| g.next())
}

/// `get_staging_bp_session`: the staging session's `GenericBp` of this runtime.
pub(super) fn staging_session(
    ci: usize,
    runtime: usize,
    session: u64,
) -> Option<&'static GenericBp> {
    staging_chain(ci).find(|g| g.runtime == runtime && g.session == session)
}

/// A `GenericBp` of a session that has none on `ci` yet, with both data slots disabled.
// Port of erts/emulator/beam/beam_bp.c:2176-2215 (set_function_break: the `g == 0` branch),
// OTP-29.1.1: the first one becomes `ci->gen_bp`; an additional one is only prepared to be
// linked first (`to_insert`), which `install_additional_session` does after thread progress.
pub(super) fn insert_session(
    ci: usize,
    instance: Option<&ModuleInstance>,
    runtime: usize,
    session: u64,
    orig_instr: usize,
) -> &'static GenericBp {
    let g = Box::into_raw(Box::new(GenericBp {
        runtime,
        session,
        orig_instr: AtomicUsize::new(orig_instr),
        data: Default::default(),
        next: AtomicPtr::new(std::ptr::null_mut()),
        next_to_free: AtomicPtr::new(std::ptr::null_mut()),
        to_insert: AtomicPtr::new(std::ptr::null_mut()),
    }));
    let code_info = info(ci);
    let old = code_info.gen_bp.load(Ordering::Acquire) as *mut GenericBp;
    // SAFETY: `g` was just allocated, and `old` is a live chain head (see `deref`).
    unsafe {
        match old.as_ref() {
            None => set_head(ci, instance, g as usize),
            Some(first) => {
                (*g).next.store(old, Ordering::Release);
                first.to_insert.store(g, Ordering::Release);
                (*g).orig_instr.store(first.orig_instr(), Ordering::Relaxed);
            }
        }
        &*g
    }
}

/// Link the prepared additional session first, once every scheduler can see its data.
// Port of erts/emulator/beam/beam_bp.c:565-580 (erts_install_additional_session_bp),
// OTP-29.1.1.
pub(super) fn install_additional_session(
    ci: usize,
    instance: Option<&ModuleInstance>,
    orig_instr: Option<usize>,
) {
    let Some(first) = head(ci) else {
        return;
    };
    let to_insert = first.to_insert.load(Ordering::Acquire);
    if let Some(g) = deref(to_insert) {
        if let Some(orig_instr) = orig_instr {
            g.orig_instr.store(orig_instr, Ordering::Relaxed);
        }
        set_head(ci, instance, to_insert as usize);
        first
            .to_insert
            .store(std::ptr::null_mut(), Ordering::Release);
    } else if let Some(orig_instr) = orig_instr {
        first.orig_instr.store(orig_instr, Ordering::Relaxed);
    }
}

impl GenericBp {
    pub(super) fn next(&self) -> Option<&'static GenericBp> {
        deref(self.next.load(Ordering::Acquire))
    }

    /// `orig_instr`.
    pub(super) fn orig_instr(&self) -> usize {
        self.orig_instr.load(Ordering::Relaxed)
    }

    /// The data of slot `ix`; the readers of the breakpoint fragments pass the active index.
    pub(super) fn data(&self, ix: usize) -> &GenericBpData {
        // SAFETY: only the writer changes a slot and never the active one (see `Sync` above).
        unsafe { &*self.data[ix].get() }
    }

    /// Change the staging slot. `_permission` is the code modification permission.
    pub(super) fn with_data_mut<R>(
        &self,
        ix: usize,
        _permission: &MutexGuard<'_, ()>,
        change: impl FnOnce(&mut GenericBpData) -> R,
    ) -> R {
        // SAFETY: the permission serializes writers and `ix` is the staging index, which no
        // reader looks at (see `Sync` above).
        change(unsafe { &mut *self.data[ix].get() })
    }
}

/// Copy the active data to the staging area for every session of `runtime` and unlink the
/// sessions that are disabled in the active data into the node's free list.
// Port of erts/emulator/beam/beam_bp.c:443-560 (consolidate_bp_data, consolidate_bp_data_session),
// OTP-29.1.1.
pub(super) fn consolidate(
    ci: usize,
    instance: Option<&ModuleInstance>,
    node: &BpNode,
    runtime: usize,
    _permission: &MutexGuard<'_, ()>,
) {
    let (active, staging) = (node.active_bp_ix(), node.staging_bp_ix());
    let mut prev: Option<&'static GenericBp> = None;
    let mut cursor = head(ci);
    while let Some(g) = cursor {
        let next = g.next();
        if g.runtime == runtime {
            // SAFETY: the permission is held; the slots differ.
            unsafe {
                *g.data[staging].get() = (*g.data[active].get()).clone();
            }
            if g.data(active).flags == 0 {
                let link = next.map_or(std::ptr::null_mut(), |n| std::ptr::from_ref(n).cast_mut());
                match prev {
                    Some(p) => p.next.store(link, Ordering::Release),
                    None => set_head(ci, instance, link as usize),
                }
                let free = node
                    .breakpoint_free_list
                    .swap(std::ptr::from_ref(g).cast_mut(), Ordering::AcqRel);
                g.next_to_free.store(free, Ordering::Release);
                cursor = next;
                continue;
            }
        }
        prev = Some(g);
        cursor = next;
    }
}

/// Free the unlinked `GenericBp`s; every scheduler passed a code barrier since the unlinking.
// Port of erts/emulator/beam/beam_bp.c:430-441 (erts_free_breakpoints), OTP-29.1.1.
pub(super) fn free_breakpoints(node: &BpNode, _permission: &MutexGuard<'_, ()>) {
    let mut free = node
        .breakpoint_free_list
        .swap(std::ptr::null_mut(), Ordering::AcqRel);
    while !free.is_null() {
        // SAFETY: every entry is a `Box::into_raw` of `insert_session`, unlinked from its chain
        // and listed once.
        let g = unsafe { Box::from_raw(free) };
        free = g.next_to_free.load(Ordering::Acquire);
    }
}

/// The per-scheduler hash slot of the running thread: its normal scheduler's own, or the dirty
/// one with `erts_dirty_bp_ix_mtx` held. Only `acquire_bp_sched_ix` creates one, and it stays
/// on the thread that acquired it.
pub(super) struct BpSchedIx<'a> {
    /// `None` is the dirty hash, the last of `TimemThreads`.
    normal: Option<usize>,
    _dirty: Option<EthrMutexGuard<'a>>,
    _not_send: PhantomData<*const ()>,
}

/// `acquire_bp_sched_ix`: a normal scheduler uses its own hash without a lock, a dirty
/// scheduler takes `erts_dirty_bp_ix_mtx`. Dropping the result is `release_bp_sched_ix`.
// Port of erts/emulator/beam/beam_bp.c (acquire_bp_sched_ix, release_bp_sched_ix), OTP-29.1.1.
pub(super) fn acquire_bp_sched_ix(node: &BpNode) -> BpSchedIx<'_> {
    match arinsal_erts_process::current_normal_scheduler() {
        Some(ix) => BpSchedIx {
            normal: Some(ix),
            _dirty: None,
            _not_send: PhantomData,
        },
        None => acquire_dirty_bp_ix(node),
    }
}

/// `&erts_dirty_bp_ix_mtx`.
fn dirty_bp_ix_mtx(node: &BpNode) -> Pin<&ErtsMtx> {
    // SAFETY: `BpNode` lives in an `Arc` and is never moved after creation; structural pinning.
    unsafe { Pin::new_unchecked(&node.dirty_bp_ix_mtx) }
}

/// `erts_mtx_lock(&erts_dirty_bp_ix_mtx)` and the dirty hash slot.
pub(super) fn acquire_dirty_bp_ix(node: &BpNode) -> BpSchedIx<'_> {
    BpSchedIx {
        normal: None,
        _dirty: Some(dirty_bp_ix_mtx(node).lock()),
        _not_send: PhantomData,
    }
}

/// Port of erts/emulator/beam/beam_bp.h (`BpTimemTrace::threads`), OTP-29.1.1: one bucket hash
/// per normal scheduler and a last one for the dirty schedulers, each allocated on first use.
pub(super) struct TimemThreads {
    threads: Box<[UnsafeCell<Option<Box<TimemHash>>>]>,
}

// SAFETY: hash `i < len - 1` is touched only by the thread of normal scheduler `i`, the last
// only with `erts_dirty_bp_ix_mtx` held (both through a `BpSchedIx`); `merge_into` reads every
// hash only behind the thread progress barrier after which no scheduler accumulates, as
// `collect_timem_info` does.
unsafe impl Sync for TimemThreads {}

impl TimemThreads {
    pub(super) fn new(count: usize) -> Self {
        Self {
            threads: (0..count).map(|_| UnsafeCell::new(None)).collect(),
        }
    }

    /// `bp_hash_accum(&bdt->threads[six], &sitem)`.
    // Port of erts/emulator/beam/beam_bp.c (bp_hash_accum), OTP-29.1.1.
    pub(super) fn accum(&self, six: &BpSchedIx<'_>, pid: Pid, count: i64, accumulator: i64) {
        let cell = &self.threads[six.normal.unwrap_or(self.threads.len() - 1)];
        // SAFETY: `six` proves the calling thread owns this hash (see the `Sync` impl), and no
        // reference into it outlives this call.
        let hash = unsafe { &mut *cell.get() };
        hash.get_or_insert_with(|| Box::new(TimemHash::new(32)))
            .accum(pid, count, accumulator);
    }

    pub(super) fn merge_into(&self, merged: &mut HashMap<Pid, (i64, i64), FastHash>) {
        for cell in &self.threads {
            // SAFETY: see the `Sync` impl: behind the barrier nothing writes the hashes.
            if let Some(hash) = unsafe { &*cell.get() } {
                hash.merge_into(merged);
            }
        }
    }
}
