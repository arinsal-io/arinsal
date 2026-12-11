//! Process storage and construction.
//! Port of erts/emulator/beam/erl_process.c and erl_gc.c, OTP-29.1.1.

use super::*;
use std::sync::atomic::Ordering;

pub(crate) mod raw;

#[cfg(feature = "pf-mem-counters")]
static PF_SPAWN_CONSTRUCTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "pf-mem-counters")]
static PF_SPAWN_CONSTRUCT_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Number of X registers code may use (`MAX_REG`, erl_vm.h); the scheduler array holds three
/// more (`ERTS_X_REGS_ALLOCATED`).
pub const MAX_REG: usize = 1024;

/// `sizeof(p->def_arg_reg)/sizeof(p->def_arg_reg[0])` (erl_process.h:1079).
pub(crate) const DEF_ARG_REG: usize = 6;

impl Process {
    /// `c_p->arg_reg[0..c_p->arity]`: the saved argument registers of a switched-out process.
    /// Running code never reaches this file: it uses the scheduler's `reg`
    /// (`esdp->registers->x_reg_array`), which `copy_in_registers` fills from here at
    /// schedule-in and `copy_out_registers` saves back at schedule-out.
    #[inline]
    pub fn arg_reg(&self) -> &[Term] {
        raw::arg_reg(
            self.heap.abi.arity,
            self.heap.abi.max_arg_reg,
            self.heap.abi.arg_reg,
            &self.heap.abi.def_arg_reg,
        )
    }

    /// Read a saved `p->arg_reg` slot independently of the live-register count.
    // Port of erts/emulator/beam/erl_process.c (erts_continue_exit_process), OTP-29.1.1.
    pub(crate) fn saved_arg_reg(&self, index: usize) -> Term {
        raw::arg_reg_storage(
            self.heap.abi.max_arg_reg,
            self.heap.abi.arg_reg,
            &self.heap.abi.def_arg_reg,
        )[index]
    }

    /// `c_p->arity = arity` with room for `arity` saved registers: the `arity > max_arg_reg`
    /// growth of `copy_out_registers`, used where erts writes `p->arg_reg[i]` directly
    /// (erl_create_process, `erts_hibernate`).
    // Port of erts/emulator/beam/beam_common.c:306-328 (copy_out_registers), OTP-29.1.1.
    #[inline]
    pub fn set_arity_arg_reg(&mut self, arity: usize) {
        set_arity_arg_reg(&mut self.heap.abi, arity);
    }

    /// Load the `c_p->arity` saved registers into `reg`.
    // Port of erts/emulator/beam/beam_common.c:336-345 (copy_in_registers), OTP-29.1.1.
    #[inline]
    pub fn copy_in_registers(&self, reg: &mut [Term]) {
        let saved = self.arg_reg();
        reg[..saved.len()].copy_from_slice(saved);
    }

    /// Bytes `erts_process_memory` adds for the saved registers: `arity` words, only when
    /// `arg_reg` is not `def_arg_reg`.
    // Port of erts/emulator/beam/erl_process_dump.c:182-184 (erts_process_memory), OTP-29.1.1.
    #[inline]
    pub fn arg_reg_bytes(&self) -> usize {
        if usize::from(self.heap.abi.max_arg_reg) > DEF_ARG_REG {
            usize::from(self.heap.abi.arity) * std::mem::size_of::<Term>()
        } else {
            0
        }
    }

    /// `REDS_IN` (`c_p->def_arg_reg[5]`): FCALLS at the start of the running slice. The slot
    /// is free while the process runs, since `copy_in_registers` copied the saved registers
    /// to `reg`; `copy_out_registers` overwrites it when the arity reaches six.
    // Port of erts/emulator/beam/jit/x86/process_main.cpp and jit/arm/process_main.cpp
    // (`def_arg_reg[5] = REDS_IN = FCALLS` after copy_in_registers), OTP-29.1.1.
    #[inline]
    pub fn reds_in(&self) -> i32 {
        self.heap.abi.def_arg_reg[5].tagged_word() as i32
    }
}

/// `erts_current_reductions(c_p, p)`: the reductions `c_p` used in its running slice that the
/// context switch has not folded into `p->reds` yet. Zero unless `p` is `c_p` executing
/// (`ERTS_PSFLG_RUNNING`): outside that, `REDS_IN` (`def_arg_reg[5]`) may hold a saved sixth
/// argument register.
// Port of erts/emulator/beam/beam_common.c:2394 (erts_current_reductions; BEAMASM, so no
// saved-calls branch), OTP-29.1.1.
pub(crate) fn erts_current_reductions(c_p: &Process, p: &Process) -> i64 {
    if !std::ptr::eq(c_p, p)
        || !c_p
            .proc_state()
            .read_nob()
            .intersects(crate::psflg::RUNNING)
    {
        return 0;
    }
    let reds_left = i64::from(c_p.heap.abi.fcalls);
    i64::from(c_p.reds_in()) - reds_left - i64::from(p.sched_virtual_reds())
}

/// `p->arg_reg[0..p->arity]`, mutably, of the process whose `c_p` prefix is `abi`.
#[inline]
pub(crate) fn arg_reg_mut(abi: &mut arinsal_term::NativeAbi) -> &mut [Term] {
    raw::arg_reg_mut(
        abi.arity,
        abi.max_arg_reg,
        &mut abi.arg_reg,
        &mut abi.def_arg_reg,
    )
}

/// `p->arity = arity` with room for `arity` saved registers in the `c_p` prefix `abi`.
// Port of erts/emulator/beam/beam_common.c:306-328 (copy_out_registers), OTP-29.1.1.
#[inline]
pub(crate) fn set_arity_arg_reg(abi: &mut arinsal_term::NativeAbi, arity: usize) {
    let arity = u8::try_from(arity).expect("arity fits c_p->arity");
    if arity > abi.max_arg_reg {
        raw::arg_reg_grow(
            &mut abi.max_arg_reg,
            &mut abi.arg_reg,
            &mut abi.def_arg_reg,
            arity,
        );
    }
    abi.arity = arity;
}

impl crate::EmptyProcess {
    /// A process that no process table entry holds, with the erts minimum heap size, set up
    /// in place by `erts_init_empty_process`.
    pub(crate) fn new() -> Self {
        Self::with_heap(Process::initial_heap(
            crate::erl_init::H_MIN_SIZE.load(Ordering::Relaxed) as usize,
        ))
    }
    /// [`Self::new`] with `heap` as the initial heap.
    // Port of erts/emulator/beam/erl_process.c:13205 (erts_init_empty_process), OTP-29.1.1.
    pub(crate) fn with_heap(heap: ProcessHeap) -> Self {
        Self::erts_init_empty_process(|slot| slot.write(Process::write_heap(heap)))
    }
    /// [`Self::with_heap`] keeping every field of `heap` as it is: the dirty shadow process
    /// takes its heap state from the process it runs for.
    // Port of erts/emulator/beam/erl_process.c:6032-6040 (init_scheduler_data:
    // erts_init_empty_process(shadow_proc)), OTP-29.1.1.
    pub(crate) fn shadow(heap: ProcessHeap) -> Self {
        Self::erts_init_empty_process(|slot| slot.write(Process::with_fields(heap)))
    }
}

/// One future schedulable process, with private registers and heap.
#[repr(C)]
pub struct Process {
    /// The first member of the process is the fixed native ABI prefix.
    pub heap: ProcessHeap,
}
const _: () = assert!(std::mem::offset_of!(Process, heap.abi) == 0);

impl Process {
    /// `p` as the `struct process` the layers below the VM name (`p->next`, `u.real_proc`).
    #[inline(always)]
    pub(crate) const fn abi_ptr(p: *mut Process) -> *mut arinsal_term::NativeAbi {
        p.cast()
    }

    /// The process whose `struct process` is `abi`: `abi_ptr` reversed, as the prefix sits at
    /// offset zero.
    #[inline(always)]
    pub(crate) const fn from_abi_ptr(abi: *mut arinsal_term::NativeAbi) -> *mut Process {
        abi.cast()
    }
}

pub use crate::monitor_link::{DistOrigin, MonitorInfo, OriginMonitor};

pub(crate) use crate::monitor_link::{LinkTree, MonitorTree, ProcessMonitor, TargetMonitorList};
pub(crate) type ProcessMonitorRef<'a> =
    crate::monitor_link::MonitorRef<'a, MonitorInfo, OriginMonitor>;
/// The allocation both halves of a monitor share (`ErtsMonitorData`).
pub type ProcessMonitorData = crate::monitor_link::MonitorData<MonitorInfo, OriginMonitor>;

/// A new link to `pid` (`erts_link_internal_create(ERTS_LNK_TYPE_PROC, ...)`); `priority` is
/// `ERTS_ML_FLG_PRIO_ML`.
pub(crate) fn process_link(pid: crate::Pid, priority: bool) -> crate::monitor_link::Link {
    let flags = if priority {
        crate::monitor_link::node_flag::PRIO_ML
    } else {
        0
    };
    crate::monitor_link::Link::create(crate::monitor_link::node_type::LINK_PROC, pid.into(), flags)
}

/// A port's link half to `pid` (`erts_link_internal_create(ERTS_LNK_TYPE_PORT, ...)`).
pub(crate) fn port_peer_link(pid: crate::Pid) -> crate::monitor_link::Link {
    crate::monitor_link::Link::create(crate::monitor_link::node_type::LINK_PORT, pid.into(), 0)
}

/// A new link to the internal port `port` (`erts_link_internal_create(ERTS_LNK_TYPE_PORT, ...)`).
pub(crate) fn port_link(port: arinsal_term::Term) -> crate::monitor_link::Link {
    debug_assert!(port.is_port());
    crate::monitor_link::Link::create(crate::monitor_link::node_type::LINK_PORT, port, 0)
}

/// `ERTS_STC_FLG_SYSTEM_PROC` (erl_process.h): a process spawned by `erl_spawn_system_process`
/// (`SPO_SYSTEM_PROC`); its termination brings the node down (erl_process.c:14186).
pub(crate) use arinsal_term::ERTS_STC_FLG_SYSTEM_PROC;

impl Process {
    /// Bind `def_arg_reg` and `arg_reg` to the erts prefix of this process block.
    // Port of erts/emulator/beam/erl_process.c (erl_create_process:
    // `p->arg_reg = p->def_arg_reg`), OTP-29.1.1.
    pub(crate) fn bind_erts_prefix(&mut self) {
        if usize::from(self.heap.abi.max_arg_reg) <= DEF_ARG_REG {
            self.heap.abi.arg_reg = (&raw mut self.heap.abi.def_arg_reg).cast();
        }
    }

    /// `p->common.id`, the one copy of the process's own pid: the word native code reads at
    /// `ProcessHeader.self_pid`, set at creation (`init_in_place`). `None` before that.
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.id) and erl_process.c
    // (erl_create_process: `p->common.id` from erts_ptab_new_element), OTP-29.1.1.
    pub(crate) fn self_pid(&self) -> Option<crate::Pid> {
        crate::Pid::from_term(self.id())
    }

    /// Words of the Erlang stack as erts counts them, with the frames of a trapped call.
    pub(crate) fn observed_stack_words(&self) -> usize {
        self.heap.stack_words()
    }
    /// `c_p->flags & F_TRAP_EXIT`.
    #[inline(always)]
    pub(crate) fn trap_exit(&self) -> bool {
        self.heap.has_flag(arinsal_term::pflags::F_TRAP_EXIT)
    }
    /// `c_p->flags & F_HIBERNATE_SCHED`: schedule out after the hibernate operation; set
    /// until the process resumes.
    pub(crate) fn hibernate_sched(&self) -> bool {
        self.heap.has_flag(arinsal_term::pflags::F_HIBERNATE_SCHED)
    }
    /// The `Process *` address passed to native runtime functions.
    #[inline(always)]
    pub fn native_header(&mut self) -> *mut ProcessHeader {
        std::ptr::from_mut(self).cast()
    }

    /// Read the node-wide persistent-term table, as persistent-term BIFs do in erts.
    // Port of erts/emulator/beam/erl_bif_persistent.c (persistent_term_get_1), OTP-29.1.1.
    #[inline]
    pub(crate) fn persistent_terms(&self) -> &'static arinsal_pterm::Store {
        arinsal_pterm::global_store()
    }

    /// Clear the resume words (`c_p->i`, `arity`, `current`) at a native entry.
    pub(crate) fn clear_native_resume(&mut self) {
        self.heap.abi.i = arinsal_term::ErtsCodePtr::NULL;
        self.heap.abi.arity = 0;
        self.heap.abi.current = std::ptr::null();
    }

    /// Live X register count of a switched-out process (`c_p->arity`), bounded by the
    /// saved file.
    #[inline]
    pub(crate) fn saved_arity(&self) -> usize {
        usize::from(self.heap.abi.arity)
    }

    /// Words allocated by the process since its last collection, plus `adjustment`.
    // Port of erts/emulator/beam/beam_bp.c:989-992 (get_allocated_words), OTP-29.1.1.
    pub(crate) fn allocated_words(&self, adjustment: i64) -> i64 {
        let info = self.heap.gc_info_words();
        adjustment + self.heap.words_since_high_water() as i64 + info.mbuf_size as i64
    }

    /// The process's code address, erts `c_p->i`.
    // Port of erts/emulator/beam/erl_process.h (`Process.i`), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn native_pc(&self) -> Option<usize> {
        self.heap.abi.i.non_null_addr()
    }
    /// `p->u.initial` in the allocated process block.
    // Port of erts/emulator/beam/erl_process.h:1116 (struct process.u), OTP-29.1.1.
    pub(crate) fn initial_mfa(&self) -> arinsal_term::ErtsCodeMfa {
        raw::initial_mfa(self)
    }
    /// The middle signal queue.
    #[inline(always)]
    pub(crate) fn sig_cont(&self) -> crate::SigContRef<'_, crate::Event> {
        crate::SigContRef::new(&self.heap.abi.sig_qs)
    }
    /// The middle signal queue for change.
    #[inline(always)]
    pub(crate) fn sig_cont_mut(&mut self) -> crate::SigCont<'_, crate::Event> {
        crate::SigCont::new(&mut self.heap.abi.sig_qs)
    }
    /// The message queue (`c_p->sig_qs` first/last/save/mq_len).
    #[inline(always)]
    pub(crate) fn msgq(&mut self) -> process::MessageQueue<'_> {
        process::MessageQueue::new(&mut self.heap.abi.sig_qs)
    }
    /// The fields of a process with the default spawn options and no code to run
    /// yet, written into its allocated block (erl_create_process with `ERTS_SET_DEFAULT_SPAWN_OPTS`).
    #[cfg(test)]
    pub(crate) fn erl_create_process_fields(block: raw::ProcessBlock) {
        let min_heap = crate::erl_init::H_MIN_SIZE.load(Ordering::Relaxed) as usize;
        raw::initialize_spawned(
            block,
            0,
            arinsal_term::spawned_heap_words(arinsal_term::S_RESERVED, min_heap),
            min_heap,
            crate::erl_init::BIN_VH_MIN_SIZE.load(Ordering::Relaxed) as u64,
            false,
        );
    }
    /// A heap of `min_heap` words with the boot GC defaults; 64 builds the zero-word heap.
    fn initial_heap(min_heap: usize) -> ProcessHeap {
        let mut heap = if min_heap == 64 {
            ProcessHeap::with_words(0)
        } else {
            ProcessHeap::with_words(min_heap)
        };
        // Float-heavy BEAM code allocates short-lived boxes between tests.
        // Keeping a modest young generation avoids collecting every few instructions.
        heap.set_min_heap_size(min_heap);
        heap
    }
    /// The fields of an empty process around `heap`, with the node's default
    /// `min_vheap_size`, `fullsweep_after` and `max_heap_size`.
    pub(crate) fn write_heap(heap: ProcessHeap) -> Self {
        let mut heap = heap;
        heap.init_bin_vheap_size(crate::erl_init::BIN_VH_MIN_SIZE.load(Ordering::Relaxed) as u64);
        heap.set_fullsweep_after(crate::erl_init::ERTS_MAX_GEN_GCS.load(Ordering::Relaxed) as u16);
        // Port of erts/emulator/beam/erl_process.c (erl_create_process), OTP-29.1.1.
        heap.abi.max_heap_size = crate::erl_gc::max_heap_size().word();
        // `c_p->fcalls` starts at a full slice; there is no separate counter to refill it.
        heap.abi.fcalls = crate::process::CONTEXT_REDS;
        heap.abi.sig_qs.flags = arinsal_term::ErtsSignalPrivQueues::FS_ON_HEAP_MSGQ;
        Self::with_fields(heap)
    }
    /// The fields of a process around `heap`, before the prefix is set up in place.
    #[inline(always)]
    fn with_fields(heap: ProcessHeap) -> Self {
        let mut process = Self { heap };
        process.clear_native_resume();
        process
    }
}

impl crate::CP<'_> {
    /// Set or clear `F_DELAY_GC`.
    #[inline(always)]
    pub(crate) fn set_delay_gc(&mut self, on: bool) {
        self.heap_mut()
            .set_flag(arinsal_term::pflags::F_DELAY_GC, on);
    }
    /// Ensure with `objv` (the register array prefix the caller holds) as the roots, without
    /// a collection when the heap has room.
    ///
    /// Port of erts/emulator/beam/erl_bits.c:1769-1840 (`erts_bs_append_checked`), OTP-29.1.1.
    pub(crate) fn ensure_native_roots(&mut self, words: usize, objv: &mut [Term]) -> bool {
        let allocation_words = words + arinsal_term::S_RESERVED;
        if self.heap().free_words() >= allocation_words && !self.heap().bin_vheap_gc_due() {
            return false;
        }
        self.ensure_objv(words, objv);
        true
    }
    /// [`crate::CP::ensure_objv`] rooting `objv`, the register array prefix the caller holds
    /// (`erts_garbage_collect(p, need, reg, live)`).
    // Port of erts/emulator/beam/erl_gc.c (erts_garbage_collect), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    pub(crate) fn ensure_objv(&mut self, words: usize, objv: &mut [Term]) {
        let cost = self.ensure_objv_cost(words, objv);
        if cost != 0 {
            self.bump_gc_reds(cost);
        }
    }

    fn ensure_objv_cost(&mut self, words: usize, objv: &mut [Term]) -> i32 {
        let allocation_words = words + arinsal_term::S_RESERVED;
        // Port of erts/emulator/beam/erl_gc.h:132-139 (ERTS_IS_GC_DESIRED), OTP-29.1.1.
        if self.heap().free_words() >= allocation_words && !self.heap().bin_vheap_gc_due() {
            return 0;
        }
        // Port of erts/emulator/beam/jit/arm/instr_common.cpp:94-99, OTP-29.1.1:
        // the native heap check uses S_RESERVED, but GC receives the raw `need`.
        let gc = self.collect_heap_roots_objv(
            arinsal_term::raw::INVALID_HFRAG_PTR,
            objv,
            &mut [],
            words,
        );
        // erl_gc.c:961 (garbage_collect): `ASSERT(need <= HEAP_LIMIT(p) - HEAP_TOP(p))`; the
        // collection (or the delayed collection's fresh heap) always leaves room for `need`.
        debug_assert!(
            self.heap().free_words() >= words,
            "garbage_collect left less than need on the heap"
        );
        gc.reductions
    }
    /// Save the `c_p->arity` live registers of `reg` (the scheduler's `x_reg_array`) into
    /// `c_p->arg_reg`, growing it past `def_arg_reg` when needed.
    // Port of erts/emulator/beam/beam_common.c:306-334 (copy_out_registers), OTP-29.1.1.
    #[inline]
    pub fn copy_out_registers(&mut self, reg: &[Term]) {
        let abi = &mut self.heap_mut().abi;
        raw::save_arg_reg(
            abi.arity,
            &mut abi.max_arg_reg,
            &mut abi.arg_reg,
            &mut abi.def_arg_reg,
            reg,
        );
    }

    /// `erts_hibernate`'s memory saving: with `arity` registers fitting `def_arg_reg`, an
    /// `arg_reg` grown past it is freed and `def_arg_reg` is used again.
    // Port of erts/emulator/beam/beam_common.c:1572-1577 (erts_hibernate), OTP-29.1.1.
    #[inline]
    pub(crate) fn hibernate_shrink_arg_reg(&mut self, arity: usize) {
        if arity <= DEF_ARG_REG {
            let abi = &mut self.heap_mut().abi;
            raw::arg_reg_free(&mut abi.max_arg_reg, &mut abi.arg_reg, &mut abi.def_arg_reg);
        }
    }

    /// The middle signal queue for change (`c_p->sig_qs.cont`, under MAIN).
    #[inline(always)]
    pub(crate) fn sig_cont_mut(&mut self) -> crate::SigCont<'_, crate::Event> {
        crate::SigCont::new(&mut self.heap_mut().abi.sig_qs)
    }
    /// The message queue (`c_p->sig_qs` first/last/save/mq_len, under MAIN).
    #[inline(always)]
    pub(crate) fn msgq(&mut self) -> process::MessageQueue<'_> {
        process::MessageQueue::new(&mut self.heap_mut().abi.sig_qs)
    }
}

/// Port of erts/emulator/beam/erl_db.c:2161-2330 (ets_insert_2_list_info), OTP-29.1.1: the state a
/// list insert keeps across traps.
pub(crate) enum EtsInsert {
    /// Objects of the list already seen by the check pass (`ets_insert_2_list_check`).
    Check { cursor: Term, count: usize },
    /// Objects copied into table form so far, before the table is locked.
    Copy {
        cursor: Term,
        prepared: Vec<crate::db::PreparedObject>,
    },
    /// The busy table holds the continuation and can finish it on behalf of this process.
    Global,
}

/// Port of erts/emulator/beam/erl_process.c:14160 (erts_continue_exit_process trap state),
/// OTP-29.1.1: the part of process exit that is resumed after a yield.
pub(crate) struct ExitCont {
    /// Literal-area release hold carried from exit cleanup to `delete_process`.
    pub(crate) block_rla_ref: u32,
    pub(crate) reason: arinsal_term::Term,
    /// `trap_state->yield_state`: the suspended step of the phase in progress.
    pub(crate) yield_state: ExitYieldState,
    /// The exit phase to resume after a reduction or distribution yield.
    pub(crate) phase: ExitPhase,
    /// `trap_state->dep`: the `DistEntry` a distribution process held, taken at FREE and
    /// used by the net exits after `CLEAN_SYS_TASKS_AFTER`.
    pub(crate) dep: Option<crate::node_tables::DistEntryRef>,
    /// `trap_state->links`, detached at FREE; walked by the LINKS phase.
    pub(crate) links: LinkTree,
    /// `trap_state->monitors`, detached at FREE; walked by the MONITORS phase.
    pub(crate) monitors: MonitorTree,
    /// `trap_state->lt_monitors`, detached at FREE; walked by the LT_MONITORS phase.
    pub(crate) lt_monitors: TargetMonitorList,
    /// `trap_state->pectxt`: what the exit handlers work with, assigned by
    /// `CLEAN_SYS_TASKS_AFTER` and not initialized before.
    pub(crate) pectxt: std::mem::MaybeUninit<ErtsProcExitContext>,
}

/// The argument of the exit handlers of links and monitors.
// Port of erts/emulator/beam/erl_process.h (ErtsProcExitContext), OTP-29.1.1.
pub(crate) struct ErtsProcExitContext {
    /// The exiting process, whose MAIN lock the user of the context holds.
    pub(crate) c_p: *mut Process,
    /// The reason the handlers send. From `CLEAN_SYS_TASKS_AFTER` on GC is disabled, so the
    /// term stays where it is.
    pub(crate) reason: arinsal_term::Term,
    /// The dist links the LINKS phase left for `DIST_LINKS` (a non-immediate reason is sent
    /// from process context).
    pub(crate) dist_links: LinkTree,
    /// The dist target monitors left for `DIST_MONITORS`.
    pub(crate) dist_monitors: MonitorTree,
    /// The pending-spawn origin monitors the MONITORS phase moved aside.
    pub(crate) pend_spawn_monitors: MonitorTree,
    /// The monitor whose spawn reply the suspended exit waits for.
    pub(crate) wait_pend_spawn_monitor: Option<ProcessMonitor>,
    /// The magic reference of a send continued in `DIST_SEND`, or NIL. The process heap
    /// holds it.
    pub(crate) dist_state: arinsal_term::Term,
    /// `yield`: a dist exit handler forced the exit to yield.
    pub(crate) yield_: bool,
}

impl ErtsProcExitContext {
    /// `{c_p, reason, NULL, NULL, NULL, NULL, NIL, 0}`.
    pub(crate) fn new(c_p: *mut Process, reason: arinsal_term::Term) -> Self {
        Self {
            c_p,
            reason,
            dist_links: Default::default(),
            dist_monitors: Default::default(),
            pend_spawn_monitors: Default::default(),
            wait_pend_spawn_monitor: None,
            dist_state: arinsal_term::Term::NIL,
            yield_: false,
        }
    }
}

/// `void *yield_state` of `struct continue_exit_state`: the one slot the timer cancel, the
/// ETS cleanup and the tree and list walks of an exit take turns in.
// Port of erts/emulator/beam/erl_process.c (struct continue_exit_state: yield_state),
// OTP-29.1.1.
pub(crate) enum ExitYieldState {
    Null,
    /// `ErtsBifTimerYieldState` of `erts_cancel_bif_timers`.
    BifTimers(crate::BifTimerYieldState),
    /// `CleanupState` of `erts_db_process_exiting`.
    DbCleanup(raw::DbCleanupState),
    /// `ErtsMonLnkYieldState` of a link tree walk.
    LinkTree(crate::monitor_link::MonLnkTreeYieldState<crate::monitor_link::Link>),
    /// `ErtsMonLnkYieldState` of a monitor tree walk.
    MonitorTree(crate::monitor_link::MonLnkTreeYieldState<ProcessMonitor>),
    /// The next node of the `lt_monitors` walk.
    MonitorList(crate::monitor_link::MonLnkListYieldState),
}

/// The state one operation keeps in [`ExitYieldState`].
pub(crate) trait ExitYield: Sized {
    fn from_slot(slot: ExitYieldState) -> Option<Self>;
    fn into_slot(self) -> ExitYieldState;
}

macro_rules! exit_yield {
    ($variant:ident, $state:ty) => {
        impl ExitYield for $state {
            fn from_slot(slot: ExitYieldState) -> Option<Self> {
                match slot {
                    ExitYieldState::$variant(state) => Some(state),
                    ExitYieldState::Null => None,
                    _ => unreachable!("yield_state of another exit operation"),
                }
            }
            fn into_slot(self) -> ExitYieldState {
                ExitYieldState::$variant(self)
            }
        }
    };
}
exit_yield!(BifTimers, crate::BifTimerYieldState);
exit_yield!(DbCleanup, raw::DbCleanupState);
exit_yield!(
    LinkTree,
    crate::monitor_link::MonLnkTreeYieldState<crate::monitor_link::Link>
);
exit_yield!(
    MonitorTree,
    crate::monitor_link::MonLnkTreeYieldState<ProcessMonitor>
);

impl ExitYieldState {
    /// `&trap_state->yield_state` as the `void **` of the operation `f` runs.
    #[inline]
    pub(crate) fn with<S: ExitYield, R>(&mut self, f: impl FnOnce(&mut Option<S>) -> R) -> R {
        let mut yspp = match self {
            Self::Null => None,
            _ => S::from_slot(std::mem::replace(self, Self::Null)),
        };
        let result = f(&mut yspp);
        if let Some(state) = yspp {
            *self = state.into_slot();
        }
        result
    }

    /// [`Self::with`] for a list walk, whose state is the next node itself.
    #[inline]
    pub(crate) fn with_list<R>(
        &mut self,
        f: impl FnOnce(&mut crate::monitor_link::MonLnkListYieldState) -> R,
    ) -> R {
        let mut yspp = match std::mem::replace(self, Self::Null) {
            Self::MonitorList(yspp) => yspp,
            Self::Null => Default::default(),
            _ => unreachable!("yield_state of another exit operation"),
        };
        let result = f(&mut yspp);
        if !yspp.is_null() {
            *self = Self::MonitorList(yspp);
        }
        result
    }
}

/// `CleanupState` of `erts_db_process_exiting`: `op`, and `tb` while it is being freed.
// Port of erts/emulator/beam/erl_db.c (erts_db_process_exiting), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) enum DbCleanup {
    GetOwnedTable,
    FreeOwnedTable(crate::db::DbTablePtr),
    UnfixTables,
}

// Port of erts/emulator/beam/erl_process.c:14233 (ErtsContinueExitPhase), OTP-29.1.1.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ExitPhase {
    Timers,
    BlockedMultiScheduling,
    BlockedNormalMultiScheduling,
    UsingDb,
    CleanSysTasks,
    Free,
    CleanSysTasksAfter,
    Links,
    Monitors,
    LtMonitors,
    HandleProcSig,
    DistSend,
    DistLinks,
    DistMonitors,
    DistPendSpawnMonitors,
}

#[cfg(test)]
mod saved_register_tests {
    use super::*;
    use arinsal_term::TermBuilder;
    use similar_asserts::assert_eq;

    #[test]
    fn exit_arity_leaves_saved_arg_reg_slot_available() {
        let mut process = crate::boot::test_empty_process();
        let saved = Term::small(42).unwrap();
        for live in [1, DEF_ARG_REG + 1] {
            process.set_arity_arg_reg(live);
            process.c_p().copy_out_registers(&[saved; DEF_ARG_REG + 1]);
            process.heap.abi.arity = 0;
            assert!(process.arg_reg().is_empty());
            assert_eq!(process.saved_arg_reg(0), saved);
        }
    }

    #[test]
    fn garbage_collection_rewrites_inline_and_grown_saved_registers() {
        let mut process = crate::boot::test_empty_process();
        for live in [DEF_ARG_REG, DEF_ARG_REG + 1, 1] {
            let values: Vec<_> = (0..live)
                .map(|index| {
                    let value = Term::small(index as i64).unwrap();
                    TermBuilder::new(&mut process.heap).tuple2(value, value)
                })
                .collect();
            process.set_arity_arg_reg(live);
            process.c_p().copy_out_registers(&values);
            process.heap.request_full_sweep();
            let stats = raw::collect_arg_reg(&mut *process, live);
            assert_eq!(stats.major_collections, 1);
            let roots = process.arg_reg();
            for (index, (&root, &previous)) in roots.iter().zip(&values).enumerate() {
                assert!(root.tagged_word() != previous.tagged_word());
                let expected = Term::small(index as i64).unwrap();
                assert_eq!(
                    arinsal_term::erl_term::tuple_pair(root),
                    Some((expected, expected))
                );
            }
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod proc_layout_test;
