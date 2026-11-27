//! Port of erts/emulator/beam/jit/arm/: the AArch64 BeamAsm emitters, global fragments,
//! module emission and native entry/return, selected at build time like erts selects
//! jit/arm versus jit/x86.

pub mod arith;
pub(crate) mod beam_asm;
pub mod beam_asm_global;
pub mod bif;
pub mod bs_construct;
pub(crate) mod bs_fast;
pub mod bs_match;
pub mod bs_segments;
pub mod catch;
pub(crate) mod compare;
pub mod construct;
pub mod dispatch;
pub(crate) mod dump;
pub mod float;
pub mod fun;
pub mod guard;
pub mod instr_common;
pub mod instr_trace;
pub mod map;
pub mod misc;
pub mod module;
pub mod raise_frag;
pub mod receive;
pub mod receive_frag;
pub mod records;
pub(crate) mod regcache;
#[allow(unsafe_code)]
pub mod rt;
pub mod select;

pub use beam_asm::*;
pub use dump::{DumpError, write_global_note};

#[cfg(any(test, feature = "test-runtime-stubs"))]
#[allow(unsafe_code)]
pub mod test_sched;

/// Runs finalized generated code at `entry` for a byte test, through the test scheduler's
/// generated `process_main` (see [`test_sched`]).
#[cfg(any(test, feature = "test-runtime-stubs"))]
pub fn enter_native(
    header: &mut crate::ProcessHeader,
    regs: &mut crate::SchedulerRegisters,
    entry: &NativeEntry<'_>,
) -> crate::ExitReason {
    test_sched::enter(header, regs, entry.address())
}

/// A native function whose executable mapping is kept alive by this borrow.
pub struct NativeEntry<'a> {
    pub(crate) memory: &'a arinsal_a64::exec::CodeMemory,
    pub(crate) offset: usize,
}

impl NativeEntry<'_> {
    /// The executable address of the function, alive as long as this borrow.
    pub fn address(&self) -> usize {
        self.memory.ptr_at(self.offset) as usize
    }
}
