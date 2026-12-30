//! Beyond erts: the run-time state of the optimizing JIT tier (tier-2), the part the VM and
//! generated code reach at run time. The VM initializes these structures at boot.
//!
//! A region is code of one loaded module instance, entered only through its function's entry,
//! which the install patches and the unlink restores. Every exit rebuilds the exact baseline
//! (BeamAsm) state of its re-execution point, so after it nothing refers to the region. A
//! process that runs in a region, is scheduled out at one of its resume points or holds one of
//! its return addresses sees it as code of its instance: the region's PC ranges resolve to the
//! baseline functions. An unlinked region is freed after thread progress, and one with resume
//! points only once no process's `c_p->i` lies in it; a purge drops its instance's regions after
//! `check_process_code` and the code barrier, as erts frees module code.
// Anchors: erts/emulator/beam/erl_init.c (erl_init: one init call per subsystem, after
// beamasm_init) and erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1: the
// counters a test reads), OTP-29.1.1.

#![forbid(unsafe_code)]

// Snapshot destruction uses the runtime's literal-area and off-heap release functions.
#[cfg(test)]
use arinsal_vm as _;

mod hot;
mod install;
mod trap;
pub use arinsal_beamasm::{PcMapEntry, RegionArea, RegionMemory, RegionPcSpan, RegionResumePoint};
pub use arinsal_beamops::ModuleLiteral;
pub use hot::{
    CompileQueue, CompileRequest, HOT_THRESHOLD, ImageSource, SAMPLE_RING_SIZE, SampleRing,
    Tier2Function,
};
pub use install::{
    InstallBatch, InstalledRegion, InstanceTables, ModuleSnapshot, PendingInstall, Retired,
    ScanDone, ScanStep, SnapshotRequest, TablesRequest, Tier2Regions, UnlinkCause,
};
pub use trap::{Speculation, TRAP_RATIO, TRAP_WINDOW, TrapCounters, TrapVerdict, TrapWindow};

/// Why a region was unlinked, in counter order.
pub const UNLINK_CAUSES: [&str; 4] = [
    // Its module instance was purged.
    "purge",
    // A breakpoint or trace pattern on a function it contains or depends on.
    "breakpoint",
    // `erlang:load_nif/2` on its module.
    "nif",
    // Its exits to the baseline exceeded the trap limit.
    "exit_storm",
];

/// Why a function got no tier-2 region (baseline runs), in counter order.
pub const SKIP_REASONS: [&str; 9] = [
    "malformed_header",
    "unsupported_op",
    "too_many_regs",
    "foreign_label",
    "malformed_operand",
    "codegen_error",
    // The install rule: the region removes no work on a hot path, or costs more than baseline on
    // one.
    "removes_no_work",
    // A region that assumes nothing, the last recompile after exit storms, stormed again: the
    // function stays baseline.
    "exit_storm",
    // The region lies beyond the reach of the branch words that link it: the prologue word
    // to the region, or a resume point's patch back to the baseline.
    "out_of_reach",
];

/// Indexed skip reason matching [`SKIP_REASONS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum SkipReason {
    MalformedHeader = 0,
    UnsupportedOp = 1,
    TooManyRegs = 2,
    ForeignLabel = 3,
    MalformedOperand = 4,
    CodegenError = 5,
    RemovesNoWork = 6,
    ExitStorm = 7,
    OutOfReach = 8,
}

impl SkipReason {
    /// Atom name matching [`SKIP_REASONS`].
    pub const fn as_str(self) -> &'static str {
        SKIP_REASONS[self as usize]
    }
}
