//! Beyond erts: AArch64 emitters of tier-2 trap counting, the arm side of
//! `x86/tier2_trap.rs`.
//!
//! A region's entry and its trap exit stubs bump a word of the region's `TrapCounters` with one
//! unlocked load, add and store through `TMP1`/`TMP2`, emitter scratch that is free between
//! instructions and at the start of an exit stub.
// Anchor: HotSpot `share/runtime/deoptimization.cpp` (trap counts kept in the method's
// profile, bumped from the trapping site).

use super::beam_asm::{TMP1, TMP2};
use super::module::BeamModuleAssembler;

/// The instructions of a trap counter bump: the counter's address (one `adr`/literal load),
/// `ldr`, `add`, `str`.
pub const TIER2_TRAP_COUNT_INSNS: u32 = 4;

impl BeamModuleAssembler {
    /// `*counter += 1`: one trap counter bump. Clobbers `TMP1` and `TMP2`. Returns the
    /// instructions emitted, [`TIER2_TRAP_COUNT_INSNS`].
    pub fn emit_tier2_trap_count(&mut self, counter: usize) -> u32 {
        self.code.ldr_literal(TMP1, counter as u64);
        self.code.emit(|e| {
            e.ldr_uoff(TMP2, TMP1, 0)?;
            e.add_imm(TMP2, TMP2, 1, false)?;
            e.str_uoff(TMP2, TMP1, 0)
        });
        TIER2_TRAP_COUNT_INSNS
    }
}
