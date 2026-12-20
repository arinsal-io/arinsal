//! Beyond erts: tier-2 region table, publication, and deferred freeing.
//!
//! Every installed region is kept in its function's [`Tier2Function`], with its module
//! instance; [`Tier2Regions`] inside `ErtsTier2` counts them and holds the deferred freeing. A
//! region is entered from the function's own prologue, the 8 bytes erts
//! patches to enable `i_breakpoint_trampoline` (`erts_asm_bp_enable`): while
//! `ERTS_ASM_BP_FLAG_TIER2` is the function's only flag, the prologue word
//! `EB 06 90 E8 <trampoline>` (`jmp short .next; nop; call trampoline`) is replaced by
//! `EB 01 90 E9 <region>` (`jmp short .enabled; nop; jmp region`), one aligned 8-byte store
//! through the writable alias (`erts_asm_bp_link_region` in the VM). A call then costs one
//! direct jump more than a call of the baseline body. Any other flag first restores the erts
//! word ([`InstalledRegion::prologue`]) and unlinks the region, so the shared trampoline
//! dispatches exactly as in erts. Region memory is allocated within branch reach of its
//! module (`RegionArea::alloc_within`).
//!
//! Publication waits for a code barrier after the region bytes were written (as
//! `commit_code_ix` waits for one after the loader wrote module code), so every scheduler has
//! serialized its instruction stream before any can jump into the region. Unlinking stores the
//! erts prologue word back and clears the flag; the
//! unlinked region memory is queued in a two-generation retired list and freed only after
//! `erts_schedule_thr_prgr_later_op` completes a full thread-progress round (or immediately
//! during `erts_tier2_purge`, after `check_process_code` and the purge code barrier).
// Anchors: erts/emulator/beam/jit/beam_asm.h (breakpoint flag comment, erts_asm_bp_enable,
// erts_asm_bp_disable, erts_asm_bp_set_flag), erts/emulator/beam/jit/x86/beam_asm_module.cpp
// (emit_i_breakpoint_trampoline), erts/emulator/beam/code_ix.c
// (erts_try_seize_code_mod_permission, erts_schedule_code_barrier, global_code_barrier_lop),
// erts/emulator/beam/erl_process.c (erts_schedule_thr_prgr_later_op), OTP-29.1.1.

use crate::{
    ModuleLiteral, PcMapEntry, RegionMemory, RegionResumePoint, Tier2Function, TrapCounters,
    TrapVerdict, TrapWindow,
};
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

/// Reason a compiled region was unlinked; discriminant matches [`crate::UNLINK_CAUSES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum UnlinkCause {
    /// Its module instance was purged.
    Purge = 0,
    /// A breakpoint, trace pattern, or `call_count` was set on the function.
    Breakpoint = 1,
    /// `erlang:load_nif/2` replaced the function.
    Nif = 2,
    /// Its traps exceeded the limit.
    ExitStorm = 3,
}

/// One region currently installed at a function's baseline entry prologue.
pub struct InstalledRegion {
    /// Executable address of the owning module instance's `BeamCodeHeader`.
    pub code_hdr: usize,
    /// Executable address of the function's `ErtsCodeInfo`.
    pub code_info: usize,
    /// Executable entry address of the compiled region.
    pub region_entry: usize,
    /// The erts prologue word (`EB 06 90 E8 <trampoline>`) the link replaces and the unlink
    /// stores back.
    pub prologue: u64,
    /// Owned executable memory of the region.
    pub memory: RegionMemory,
    /// Where processes scheduled out of the region resume in it.
    pub resume_points: Box<[RegionResumePoint]>,
    /// The counters its entry and trap exits bump.
    pub trap: TrapCounters,
    /// The start of its current trap decision window.
    pub window: TrapWindow,
    /// Whether the region uses guarded loop types or elides cons-recursion frames.
    /// An exit storm in a region built without speculation leaves the function in baseline code.
    pub speculative: bool,
}

/// One compiled region waiting to be installed under `CODE_MOD_PERMISSION`.
pub struct PendingInstall {
    /// Executable address of the function's `ErtsCodeInfo`.
    pub code_info: usize,
    /// Executable entry address of the compiled region.
    pub region_entry: usize,
    /// Baseline PC a region PC before the first map entry resolves to (`RegionPcSpan`).
    pub baseline_entry: usize,
    /// Byte length of the emitted region code inside `memory`.
    pub code_size: usize,
    /// Region-offset to baseline-offset PC map entries.
    pub pc_entries: Box<[PcMapEntry]>,
    /// Sealed executable memory owning the region.
    pub memory: RegionMemory,
    /// Where processes scheduled out of the region resume in it.
    pub resume_points: Box<[RegionResumePoint]>,
    /// The counters the region's code bumps.
    pub trap: TrapCounters,
    /// Compiled with speculation (see [`InstalledRegion::speculative`]).
    pub speculative: bool,
}

/// Compiler-thread request to snapshot an installed module's eligible function indices,
/// literals, imports, lambdas and catches on a normal scheduler.
pub struct SnapshotRequest {
    /// Pins the source of the load this snapshot must read.
    pub source: std::sync::Arc<crate::ImageSource>,
    /// Executable address of the module instance's `BeamCodeHeader`.
    pub code_hdr: usize,
    /// Tagged atom word of the module name (used to locate the instance without dereferencing
    /// `code_hdr` before verifying it is still loaded).
    pub module_atom: u64,
    /// The instance's tables to read.
    pub tables: TablesRequest,
    /// The function indices to compile.
    pub requested_functions: Vec<u32>,
    /// `ErtsCodeInfo` offset from `code_hdr` for each function in the module.
    pub func_code_infos: Vec<u32>,
}

/// Where the snapshot finds an instance's tables, from the replay layout.
pub struct TablesRequest {
    /// Every literal index of the module with its place in the module's literal area.
    pub literals: Vec<(i64, ModuleLiteral)>,
    /// Optional `(site_offset_from_code_hdr, val_offs)` of the module's string table.
    pub string_site: Option<(usize, usize)>,
    /// `(module_word, function_word, arity)` for each entry of `beam.imports`.
    pub imports_mfa: Vec<(u64, u64, u32)>,
    /// `(arity, index, uniq, old_uniq, old_index)` for each entry of `beam.lambdas`.
    pub lambdas_key: Vec<(u8, u32, [u8; 16], u32, u32)>,
    /// Expected number of catch entries in the module.
    pub expected_catches: usize,
}

/// Snapshot of a live installed module returned by the scheduler aux job to the compiler thread.
pub struct ModuleSnapshot {
    /// The tables the request asked for, when some function is eligible.
    pub tables: Option<InstanceTables>,
    /// Eligible function indices (no breakpoint/NIF flag, not a loaded NIF, not installed).
    pub eligible_functions: Vec<usize>,
}

/// The installed tables of a live module instance.
pub struct InstanceTables {
    /// `instance.code_length()`.
    pub code_length: usize,
    /// `(literal_index, moved_literal_eterm_word)`.
    pub literals: Vec<(i64, u64)>,
    /// Installed `.rodata("str")` address (0 when absent).
    pub string_table: usize,
    /// Installed `ExportEntry` addresses for every import.
    pub imports: Vec<usize>,
    /// Installed `FunEntry` addresses for every lambda.
    pub lambdas: Vec<usize>,
    /// Installed `(handler_pc, catch_term)` pairs in module emission order.
    pub catches: Vec<(usize, u32)>,
}

/// Batch of compiled regions sent by the compiler thread to a scheduler aux job for installation
/// under `CODE_MOD_PERMISSION`.
pub struct InstallBatch {
    /// Pins the load these regions were compiled against.
    pub source: std::sync::Arc<crate::ImageSource>,
    /// Executable address of the owning module instance's `BeamCodeHeader`.
    pub code_hdr: usize,
    /// Tagged atom word of the module name.
    pub module_atom: u64,
    /// Compiled regions ready to install.
    pub regions: Vec<PendingInstall>,
}

/// An unlinked region a scheduler may still execute until it makes thread progress: its code
/// and the trap counters its code bumps, retired as one unit.
pub enum Retired {
    /// A region without resume points.
    Region {
        /// The region's code.
        memory: RegionMemory,
        /// The counters its code bumps.
        trap: TrapCounters,
    },
    /// A region with resume points: freed only once no process's `c_p->i`
    /// lies in it, after the resume scan ([`Tier2Regions::queue_resume_scan`]).
    Resumable {
        /// The region's code.
        memory: RegionMemory,
        /// The counters its code bumps.
        trap: TrapCounters,
    },
    /// A region whose PC range has left the published region ranges: freed after the round,
    /// when no lookup that found the range before it ended still reads its PC map.
    Unpublished {
        /// The region's code and PC map.
        memory: RegionMemory,
    },
}

struct RetiredRegions {
    /// Memory retired before the currently scheduled thread-progress later-op began.
    draining: Vec<Retired>,
    /// Memory retired while a later-op was already in flight; needs a fresh thread-progress
    /// round after the current one completes.
    pending: Vec<Retired>,
    /// True while `later_op` is queued with `erts_schedule_thr_prgr_later_op` (or in flight via
    /// misc aux work to a normal scheduler).
    scheduled: bool,
}

impl RetiredRegions {
    const fn new() -> Self {
        Self {
            draining: Vec::new(),
            pending: Vec::new(),
            scheduled: false,
        }
    }
}

/// Single outstanding scheduler request from the compiler thread.
pub struct Rendezvous<Req, Resp> {
    state: Mutex<RendezvousState<Req, Resp>>,
    done: Condvar,
}

struct RendezvousState<Req, Resp> {
    request: Option<Req>,
    response: Option<Resp>,
}

impl<Req, Resp> Rendezvous<Req, Resp> {
    const fn new() -> Self {
        Self {
            state: Mutex::new(RendezvousState {
                request: None,
                response: None,
            }),
            done: Condvar::new(),
        }
    }

    /// Publishes `request`, invokes `schedule` to dispatch the scheduler aux job, and waits for
    /// the aux job to deliver its response. Only the single compiler thread calls this.
    fn call(&self, request: Req, schedule: impl FnOnce()) -> Resp {
        self.request(request);
        schedule();
        self.wait()
    }

    /// Posts a request before the compiler schedules its auxiliary work.
    pub fn request(&self, request: Req) {
        let mut st = self.state.lock().expect("tier2 rendezvous");
        debug_assert!(st.request.is_none() && st.response.is_none());
        st.request = Some(request);
    }

    /// Waits for the scheduler running the request to reply.
    pub fn wait(&self) -> Resp {
        let mut st = self.state.lock().expect("tier2 bridge");
        loop {
            if let Some(resp) = st.response.take() {
                return resp;
            }
            st = self.done.wait(st).expect("tier2 bridge");
        }
    }

    /// Takes the pending request inside the scheduler aux job once `CODE_MOD_PERMISSION` is held.
    pub fn take_request(&self) -> Option<Req> {
        self.state.lock().expect("tier2 bridge").request.take()
    }

    /// Delivers the response and wakes the compiler thread.
    pub fn reply(&self, response: Resp) {
        let mut st = self.state.lock().expect("tier2 bridge");
        debug_assert!(st.response.is_none());
        st.response = Some(response);
        self.done.notify_one();
    }
}

impl<Req, Resp> Default for Rendezvous<Req, Resp> {
    fn default() -> Self {
        Self::new()
    }
}

/// The count of installed tier-2 regions (each kept in its function's [`Tier2Function`]),
/// their thread-progress deferred-free list and the compiler-thread rendezvous channels.
/// Owned by the VM's `ErtsTier2`.
pub struct Tier2Regions {
    /// Lock-free count of installed regions so `erts_asm_bp_set_flag` and `erts_tier2_unlink`
    /// pay one relaxed load when no region is installed.
    live_count: AtomicUsize,
    retired: Mutex<RetiredRegions>,
    /// Caller-owned later-op node for `erts_schedule_thr_prgr_later_op` (same single-node
    /// re-enqueue protocol as `code_ix.c` `global_code_barrier_lop`).
    later_op: ErtsThrPrgrLaterOp,
    snapshot_bridge: Rendezvous<SnapshotRequest, Option<ModuleSnapshot>>,
    install_bridge: Rendezvous<InstallBatch, usize>,
    /// Regions whose traps stormed, waiting for the unlink under `CODE_MOD_PERMISSION`.
    storms: Mutex<Storms>,
    /// Unlinked regions no process runs any more, waiting to have their PC ranges unpublished
    /// under `CODE_MOD_PERMISSION`.
    unpublish: Mutex<Unpublish>,
    /// Unlinked regions with resume points after their thread-progress round, and the scan
    /// that moves the processes scheduled out in them to the baseline.
    resume_scan: Mutex<ResumeScan>,
}

/// The resume scan of unlinked regions with resume points: a walk over the process table in
/// the code purger's context, a reduction budget at a time (as `erts_ptab_list` walks it for
/// `processes/0`), that asks every process to move its own `c_p->i` out of the regions (as the
/// purger asks every process to check its own code, `ERTS_PSTT_CPC`). One scan at a time;
/// regions queued meanwhile wait for the next.
#[derive(Default)]
struct ResumeScan {
    /// Regions waiting for the next scan.
    queued: Vec<(RegionMemory, TrapCounters)>,
    /// A scan task is queued on the code purger or running.
    scheduled: bool,
    /// The scan in progress.
    job: Option<ScanJob>,
}

struct ScanJob {
    regions: Vec<(RegionMemory, TrapCounters)>,
    /// The process-table slot the walk goes on at; `None` once it has passed the last one.
    next_slot: Option<u32>,
    /// Processes asked to check themselves that have not done so yet.
    outstanding: usize,
}

/// Where a resume scan's walk goes on: the regions' code spans and the next process-table slot.
pub struct ScanStep {
    /// `[start, end)` of each region's code.
    pub spans: Vec<(usize, usize)>,
    /// The process-table slot to go on at.
    pub slot: u32,
}

/// A resume scan found no process left in its regions: their memory, for the unpublish job,
/// and whether regions were queued meanwhile, for which the caller schedules the next scan.
pub struct ScanDone {
    /// The regions' code.
    pub memories: Vec<RegionMemory>,
    /// Regions wait for the next scan.
    pub next: bool,
}

/// The regions whose ranges the unpublish job removes, and whether that job is in flight: one
/// job at a time, as [`Storms`].
#[derive(Default)]
struct Unpublish {
    queued: Vec<RegionMemory>,
    in_flight: bool,
}

/// The stormed regions, as `(code_info, region_entry)`, and whether the job that unlinks them
/// is in flight. One job at a time: a code-modification waiter is known by its aux function
/// and argument (`code_ix.c` `try_seize_code_permission`), so a second job with the same
/// identity would be taken for the first one's handover.
#[derive(Default)]
struct Storms {
    queued: Vec<(usize, usize)>,
    in_flight: bool,
}

impl Default for Tier2Regions {
    fn default() -> Self {
        Self::new()
    }
}

impl Tier2Regions {
    /// Creates the region runtime state at boot.
    pub fn new() -> Self {
        Self {
            live_count: AtomicUsize::new(0),
            retired: Mutex::new(RetiredRegions::new()),
            later_op: ErtsThrPrgrLaterOp::new(),
            snapshot_bridge: Rendezvous::new(),
            install_bridge: Rendezvous::new(),
            storms: Mutex::new(Storms::default()),
            unpublish: Mutex::new(Unpublish::default()),
            resume_scan: Mutex::new(ResumeScan::default()),
        }
    }

    /// True when no tier-2 region is currently installed (one relaxed atomic load).
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.live_count.load(Ordering::Relaxed) == 0
    }

    /// Number of currently installed regions.
    pub fn len(&self) -> usize {
        self.live_count.load(Ordering::Relaxed)
    }

    /// Whether `function` has an installed region.
    pub fn contains(&self, function: &Tier2Function) -> bool {
        !self.is_empty() && function.region.lock().expect("tier2 function").is_some()
    }

    /// The installed region of `function`: `(region_entry, prologue)`.
    pub fn get(&self, function: &Tier2Function) -> Option<(usize, u64)> {
        function
            .region
            .lock()
            .expect("tier2 function")
            .as_ref()
            .map(|entry| (entry.region_entry, entry.prologue))
    }

    /// Installs `entry` as the region of `function`, which has none. Caller holds
    /// `CODE_MOD_PERMISSION`.
    pub fn insert(&self, function: &Tier2Function, entry: InstalledRegion) {
        let previous = function
            .region
            .lock()
            .expect("tier2 function")
            .replace(Box::new(entry));
        debug_assert!(previous.is_none());
        self.live_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Removes the installed region of `function` and its queued work. The caller holds
    /// `CODE_MOD_PERMISSION`, which also serializes the storm job's dequeue and code reads.
    // Port of erts/emulator/beam/erl_nif.c (erts_unload_nif, release_beam_stubs), OTP-29.1.1.
    pub fn remove(&self, function: &Tier2Function) -> Option<Box<InstalledRegion>> {
        if self.is_empty() {
            return None;
        }
        // Taking the region under its lock closes the source of new queue items. Work
        // already queued must go before purge can free its ErtsCodeInfo.
        let removed = function.region.lock().expect("tier2 function").take()?;
        self.storms
            .lock()
            .expect("storms")
            .queued
            .retain(|&storm| storm != (removed.code_info, removed.region_entry));
        self.live_count.fetch_sub(1, Ordering::Relaxed);
        Some(removed)
    }

    /// Reads the trap counters of the region installed for `function`, whose `ErtsCodeInfo` is at
    /// `code_info`, against its window. A storm queues the region for [`Self::take_storms`] (once
    /// per region) and returns `true` when no unlink job is in flight: the caller schedules one.
    pub fn check_traps(&self, function: &Tier2Function, code_info: usize) -> bool {
        if self.is_empty() {
            return false;
        }
        let mut region = function.region.lock().expect("tier2 function");
        let Some(region) = region.as_mut() else {
            return false;
        };
        if region.window.check(&region.trap) != TrapVerdict::Storm {
            return false;
        }
        let entry = region.region_entry;
        let mut storms = self.storms.lock().expect("storms");
        storms.queued.push((code_info, entry));
        !std::mem::replace(&mut storms.in_flight, true)
    }

    /// The unlink job: the stormed regions queued so far, as `(code_info, region_entry)`.
    pub fn take_storms(&self) -> Vec<(usize, usize)> {
        std::mem::take(&mut self.storms.lock().expect("storms").queued)
    }

    /// The unlink job released the permission: `true` when regions stormed meanwhile, and the
    /// caller schedules the next job.
    pub fn storms_done(&self) -> bool {
        let mut storms = self.storms.lock().expect("storms");
        storms.in_flight = !storms.queued.is_empty();
        storms.in_flight
    }

    /// Queues unlinked regions whose PC ranges must leave the published region ranges before their
    /// memory is freed. Returns `true` when no unpublish job is in flight: the caller runs one.
    pub fn queue_unpublish(&self, memories: impl IntoIterator<Item = RegionMemory>) -> bool {
        let mut unpublish = self.unpublish.lock().expect("unpublish");
        unpublish.queued.extend(memories);
        !unpublish.queued.is_empty() && !std::mem::replace(&mut unpublish.in_flight, true)
    }

    /// The unpublish job: the regions queued so far.
    pub fn take_unpublish(&self) -> Vec<RegionMemory> {
        std::mem::take(&mut self.unpublish.lock().expect("unpublish").queued)
    }

    /// The unpublish job released the permission: `true` when regions were queued meanwhile,
    /// and the caller runs the next job.
    pub fn unpublish_done(&self) -> bool {
        let mut unpublish = self.unpublish.lock().expect("unpublish");
        unpublish.in_flight = !unpublish.queued.is_empty();
        unpublish.in_flight
    }

    /// Queues an unlinked region with resume points after its thread-progress round for the
    /// resume scan. Returns `true` when no scan task is queued or running: the caller queues
    /// one on the code purger.
    pub fn queue_resume_scan(&self, memory: RegionMemory, trap: TrapCounters) -> bool {
        let mut scan = self.resume_scan.lock().expect("resume scan");
        scan.queued.push((memory, trap));
        !std::mem::replace(&mut scan.scheduled, true)
    }

    /// The scan task's step: the regions of the scan in progress, starting one with the queued
    /// regions; `None` when its walk is over (only processes it asked remain).
    pub fn resume_scan_step(&self) -> Option<ScanStep> {
        let mut guard = self.resume_scan.lock().expect("resume scan");
        let scan = &mut *guard;
        let job = scan.job.get_or_insert_with(|| ScanJob {
            regions: std::mem::take(&mut scan.queued),
            next_slot: Some(0),
            outstanding: 0,
        });
        Some(ScanStep {
            spans: region_spans(&job.regions),
            slot: job.next_slot?,
        })
    }

    /// The scan task asks a process to check itself: counted before the task is queued, as the
    /// process may run it at once. A task that could not be queued counts as checked
    /// ([`Self::resume_scan_checked`]).
    pub fn resume_scan_ask(&self) {
        let mut scan = self.resume_scan.lock().expect("resume scan");
        scan.job
            .as_mut()
            .expect("a resume scan in progress")
            .outstanding += 1;
    }

    /// The scan task walked up to `next_slot` (`None`: past the last slot). [`ScanDone`] when
    /// the walk is over and every process asked has checked itself.
    pub fn resume_scan_walked(&self, next_slot: Option<u32>) -> Option<ScanDone> {
        let mut scan = self.resume_scan.lock().expect("resume scan");
        scan.job
            .as_mut()
            .expect("a resume scan in progress")
            .next_slot = next_slot;
        Self::resume_scan_done(&mut scan)
    }

    /// The `[start, end)` code spans of the scan in progress, for a process checking itself.
    pub fn resume_scan_spans(&self) -> Vec<(usize, usize)> {
        let scan = self.resume_scan.lock().expect("resume scan");
        region_spans(
            &scan
                .job
                .as_ref()
                .expect("a resume scan in progress")
                .regions,
        )
    }

    /// A process the scan asked has checked itself, or exited. [`ScanDone`] when it was the
    /// last one and the walk is over.
    pub fn resume_scan_checked(&self) -> Option<ScanDone> {
        let mut scan = self.resume_scan.lock().expect("resume scan");
        let job = scan.job.as_mut().expect("a resume scan in progress");
        job.outstanding -= 1;
        Self::resume_scan_done(&mut scan)
    }

    fn resume_scan_done(scan: &mut ResumeScan) -> Option<ScanDone> {
        let job = scan.job.as_ref().expect("a resume scan in progress");
        if job.next_slot.is_some() || job.outstanding != 0 {
            return None;
        }
        let job = scan.job.take().expect("a resume scan in progress");
        scan.scheduled = !scan.queued.is_empty();
        // The trap counters go with the regions' code: no process runs it any more.
        Some(ScanDone {
            memories: job.regions.into_iter().map(|(memory, _)| memory).collect(),
            next: scan.scheduled,
        })
    }

    /// Whether the region installed for `function` is the one at `region_entry`, and if so
    /// whether its compile speculated. The caller holds `CODE_MOD_PERMISSION`, which keeps the
    /// instance and its region alive.
    pub fn installed_speculative(
        &self,
        function: &Tier2Function,
        region_entry: usize,
    ) -> Option<bool> {
        let region = function.region.lock().expect("tier2 function");
        let region = region.as_ref()?;
        (region.region_entry == region_entry).then_some(region.speculative)
    }

    /// Removes the installed regions of the purged module instance's functions.
    /// The caller must retire their PC spans before dropping the returned memories.
    pub fn remove_module(&self, functions: &[Tier2Function]) -> Vec<Box<InstalledRegion>> {
        functions
            .iter()
            .filter_map(|function| self.remove(function))
            .collect()
    }

    /// Queues `memory` to be freed after thread progress. Returns `true` when the caller must
    /// schedule [`Self::later_op_node`] via `erts_schedule_thr_prgr_later_op`.
    pub fn retire(&self, memory: Retired) -> bool {
        let mut retired = self.retired.lock().expect("retired regions");
        if retired.scheduled {
            retired.pending.push(memory);
            false
        } else {
            retired.draining.push(memory);
            retired.scheduled = true;
            true
        }
    }

    /// Completes one thread-progress round inside the `later_op` callback: returns the regions
    /// that are now safe to drop (outside the lock) and whether the caller must re-schedule
    /// [`Self::later_op_node`] for regions retired while this round was in flight.
    pub fn complete_retire_round(&self) -> (Vec<Retired>, bool) {
        let mut guard = self.retired.lock().expect("retired regions");
        let retired = &mut *guard;
        let to_drop = std::mem::take(&mut retired.draining);
        if retired.pending.is_empty() {
            retired.scheduled = false;
            (to_drop, false)
        } else {
            std::mem::swap(&mut retired.draining, &mut retired.pending);
            (to_drop, true)
        }
    }

    /// Pointer to the embedded `ErtsThrPrgrLaterOp` node (valid for the lifetime of `ErtsTier2`).
    pub fn later_op_node(&self) -> *mut ErtsThrPrgrLaterOp {
        self.later_op.as_list_node()
    }

    /// Total retired regions awaiting thread progress (draining + pending), for diagnostics.
    pub fn retired_len(&self) -> usize {
        let retired = self.retired.lock().expect("retired regions");
        retired.draining.len() + retired.pending.len()
    }

    /// Compiler-thread side of the module snapshot handoff.
    pub fn call_snapshot(
        &self,
        request: SnapshotRequest,
        schedule: impl FnOnce(),
    ) -> Option<ModuleSnapshot> {
        self.snapshot_bridge.call(request, schedule)
    }

    /// Scheduler-aux side: takes the pending snapshot request under `CODE_MOD_PERMISSION`.
    pub fn take_snapshot_request(&self) -> Option<SnapshotRequest> {
        self.snapshot_bridge.take_request()
    }

    /// Scheduler-aux side: returns the snapshot to the waiting compiler thread.
    pub fn reply_snapshot(&self, response: Option<ModuleSnapshot>) {
        self.snapshot_bridge.reply(response);
    }

    /// Compiler-thread side of the region installation handoff.
    pub fn call_install(&self, batch: InstallBatch, schedule: impl FnOnce()) -> usize {
        self.install_bridge.call(batch, schedule)
    }

    /// Scheduler-aux side: takes the pending install batch under `CODE_MOD_PERMISSION`.
    pub fn take_install_batch(&self) -> Option<InstallBatch> {
        self.install_bridge.take_request()
    }

    /// Scheduler-aux side: returns the count of installed regions to the compiler thread.
    pub fn reply_install(&self, installed: usize) {
        self.install_bridge.reply(installed);
    }
}

/// The `[start, end)` code span of each region.
fn region_spans(regions: &[(RegionMemory, TrapCounters)]) -> Vec<(usize, usize)> {
    regions
        .iter()
        .map(|(memory, _)| (memory.rx_addr(), memory.rx_addr() + memory.len()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RegionArea;
    use std::sync::Once;

    fn ensure_jit_allocator() {
        static INIT: Once = Once::new();
        INIT.call_once(|| {
            let dual = !cfg!(all(target_os = "macos", target_arch = "aarch64"));
            let alloc = arinsal_asmjit::JitAllocator::new(dual).expect("jit allocator");
            arinsal_asmjit::init_allocator(alloc);
        });
    }

    #[test]
    fn region_table_insert_remove_purge_and_two_generation_retire() {
        ensure_jit_allocator();
        static AREA: RegionArea = RegionArea::new();
        let table = Tier2Regions::new();
        assert!(table.is_empty());

        let mk = |code_hdr: usize, code_info: usize| {
            let mem = AREA.alloc(64).expect("alloc");
            let region_entry = code_info + 0x120;
            InstalledRegion {
                code_hdr,
                code_info,
                region_entry,
                prologue: 0x1122_3344_E890_06EB,
                memory: mem,
                resume_points: Box::new([]),
                trap: crate::TrapCounters::new(0),
                window: crate::TrapWindow::default(),
                speculative: true,
            }
        };

        // Two functions of the instance at 0x1000, one of the instance at 0x2000.
        let first: [Tier2Function; 2] = Default::default();
        let second: [Tier2Function; 1] = Default::default();
        table.insert(&first[0], mk(0x1000, 0x1100));
        table.insert(&first[1], mk(0x1000, 0x1200));
        table.insert(&second[0], mk(0x2000, 0x2100));
        assert_eq!(table.len(), 3);
        assert_eq!(AREA.allocations(), 3);
        assert!(table.contains(&first[0]));
        assert_eq!(table.get(&first[0]), Some((0x1220, 0x1122_3344_E890_06EB)));
        assert_eq!(table.installed_speculative(&first[0], 0x1220), Some(true));
        assert_eq!(table.installed_speculative(&first[0], 0x1320), None);
        table.storms.lock().unwrap().queued = vec![(0x1100, 0x1220), (0x2100, 0x2220)];

        // Unlink 0x1100 and retire its memory: first retire requests scheduling.
        let r1 = table.remove(&first[0]).expect("present");
        similar_asserts::assert_eq!(table.storms.lock().unwrap().queued, [(0x2100, 0x2220)]);
        assert_eq!(table.len(), 2);
        assert_eq!(table.get(&first[0]), None);
        assert!(table.remove(&first[0]).is_none());
        assert!(table.retire(Retired::Region {
            memory: r1.memory,
            trap: r1.trap,
        }));
        assert_eq!(table.retired_len(), 1);
        assert_eq!(AREA.allocations(), 3);

        // Second retire while scheduled queues into `pending` (no double schedule).
        let r2 = table.remove(&first[1]).expect("present");
        assert!(!table.retire(Retired::Region {
            memory: r2.memory,
            trap: r2.trap,
        }));
        assert_eq!(table.retired_len(), 2);
        assert_eq!(AREA.allocations(), 3);

        // The first retire round completes: drops `r1`, requests another round for `r2`.
        let (drop1, reschedule) = table.complete_retire_round();
        assert_eq!(drop1.len(), 1);
        assert!(reschedule);
        drop(drop1);
        assert_eq!(AREA.allocations(), 2);
        assert_eq!(table.retired_len(), 1);

        // The second round completes: drops `r2`, no reschedule needed.
        let (drop2, reschedule) = table.complete_retire_round();
        assert_eq!(drop2.len(), 1);
        assert!(!reschedule);
        drop(drop2);
        assert_eq!(AREA.allocations(), 1);
        assert_eq!(table.retired_len(), 0);

        // Purge the instance at 0x2000 removes and drops its remaining region.
        let purged = table.remove_module(&second);
        similar_asserts::assert_eq!(purged.len(), 1);
        assert!(table.take_storms().is_empty());
        drop(purged);
        assert!(table.is_empty());
        assert_eq!(AREA.allocations(), 0);
    }

    /// The resume scan walks the table in steps, waits for every process it asked, and only
    /// then hands its regions on; regions queued meanwhile wait for the next scan.
    #[test]
    fn resume_scan_hands_regions_on_after_the_walk_and_every_check() {
        ensure_jit_allocator();
        static AREA: RegionArea = RegionArea::new();
        let table = Tier2Regions::new();
        let region = || (AREA.alloc(64).expect("alloc"), TrapCounters::new(0));
        let span = |memory: &RegionMemory| (memory.rx_addr(), memory.rx_addr() + memory.len());

        let (first, trap) = region();
        let first_span = span(&first);
        assert!(
            table.queue_resume_scan(first, trap),
            "the first region schedules a scan"
        );
        let (second, trap) = region();
        let second_span = span(&second);
        assert!(!table.queue_resume_scan(second, trap), "one scan at a time");

        let step = table.resume_scan_step().expect("the walk starts");
        assert_eq!(step.slot, 0);
        assert_eq!(step.spans, [first_span, second_span]);
        table.resume_scan_ask();
        assert!(table.resume_scan_walked(Some(100)).is_none());
        assert_eq!(
            table.resume_scan_step().expect("the walk goes on").slot,
            100
        );
        table.resume_scan_ask();
        assert_eq!(table.resume_scan_spans(), [first_span, second_span]);
        assert!(
            table.resume_scan_walked(None).is_none(),
            "two checks outstanding"
        );
        assert!(table.resume_scan_step().is_none(), "the walk is over");

        let (third, trap) = region();
        let third_span = span(&third);
        assert!(
            !table.queue_resume_scan(third, trap),
            "a scan is in progress"
        );
        assert!(
            table.resume_scan_checked().is_none(),
            "one check outstanding"
        );
        let done = table
            .resume_scan_checked()
            .expect("the last check ends the scan");
        assert_eq!(done.memories.len(), 2);
        assert!(done.next, "the third region waits for the next scan");
        assert_eq!(AREA.allocations(), 3);
        drop(done);
        assert_eq!(AREA.allocations(), 1);

        let step = table.resume_scan_step().expect("the next scan starts");
        assert_eq!((step.slot, step.spans), (0, vec![third_span]));
        let done = table
            .resume_scan_walked(None)
            .expect("no process asked: the walk ends the scan");
        assert!(!done.next);
        drop(done);
        assert_eq!(AREA.allocations(), 0);

        let (fourth, trap) = region();
        assert!(
            table.queue_resume_scan(fourth, trap),
            "no scan queued or running"
        );
    }
}
