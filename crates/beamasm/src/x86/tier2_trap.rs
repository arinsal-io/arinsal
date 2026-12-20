//! Beyond erts: x86-64 emitters of tier-2 trap counting.
//!
//! A region's entry and its trap exit stubs bump a word of the region's `TrapCounters` with one
//! unlocked `inc qword [r10]`; `r10` (`TMP1`) is emitter scratch, free between instructions and
//! at the start of an exit stub.
// Anchor: HotSpot `share/runtime/deoptimization.cpp` (trap counts kept in the method's
// profile, bumped from the trapping site).

use arinsal_x64::enc::qword_ptr;

use super::beam_asm::register::TMP1;
use super::beam_asm_module::BeamModuleAssembler;

/// The instructions of a trap counter bump: `mov r10, imm64; inc qword [r10]`.
pub const TIER2_TRAP_COUNT_INSNS: u32 = 2;

impl BeamModuleAssembler {
    /// `inc qword [counter]`: one trap counter bump. Clobbers `TMP1` and the flags. Returns
    /// the instructions emitted, [`TIER2_TRAP_COUNT_INSNS`].
    pub fn emit_tier2_trap_count(&mut self, counter: usize) -> u32 {
        self.asm.mov_imm(TMP1, counter as u64);
        self.asm.emit(|e| e.inc_m(qword_ptr(TMP1, 0)));
        TIER2_TRAP_COUNT_INSNS
    }
}
