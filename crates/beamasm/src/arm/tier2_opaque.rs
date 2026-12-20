//! Beyond erts: a light BIF call a tier-2 region makes with the baseline frame.
//!
//! A light BIF call runs the head of `call_light_bif_shared` in the region with the state the
//! baseline instruction's `bl` sets up: its entry address in `ARG3` and its return address
//! (the instruction's end) in x30. Only a value returned without a wanted collection comes
//! back to the region; every other path branches to a locally emitted copy of the fragment's tail
//! (the traced or `save_calls` dispatch, the yield, the trap or raise of a non-value, the
//! collection after the call), so the process traps, yields, raises and collects exactly as
//! from the baseline instruction and then continues in the baseline.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp
// (emit_call_light_bif, emit_call_light_bif_shared up to check_bif_return),
// OTP-29.1.1.

use std::ops::Range;

use arinsal_a64::enc::Gpr;

use super::beam_asm_global::GlobalLabels;
use super::dispatch::{
    emit_call_light_bif_head, emit_call_light_bif_tail, emit_light_bif_result,
    new_call_light_bif_labels,
};
use super::module::BeamModuleAssembler;
use crate::common::args::{ArgExport, ArgVal};
use crate::common::tier2::LightBifLabels;

impl BeamModuleAssembler {
    /// Emits the baseline light BIF call from the region's materialized state.
    pub fn emit_tier2_light_bif(
        &mut self,
        args: &[ArgVal],
        baseline: Range<usize>,
        call_light_bif: &mut Option<LightBifLabels>,
    ) {
        self.reg_cache.invalidate_all();
        let paths =
            *call_light_bif.get_or_insert_with(|| new_call_light_bif_labels(&mut self.code));
        self.emit_tier2_call_light_bif(args[0].val, args[1].r#as(), baseline, paths);
        self.reg_cache.invalidate_all();
    }

    /// `call_light_bif Bif Export` from a region. `baseline` is the baseline instruction's
    /// code: the call site `light_bif_call` emits is its last words (`ldr ARG4, export`,
    /// `ldr ARG8, bif` unless the BIF is zero, `adr ARG3, entry`, `bl`; a stub island flushed
    /// at the instruction's start lies before them), so its entry is that many words before
    /// the instruction's end, the return address its `bl` sets.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp (emit_call_light_bif), OTP-29.1.1.
    fn emit_tier2_call_light_bif(
        &mut self,
        bif: u64,
        export: ArgExport,
        baseline: Range<usize>,
        paths: LightBifLabels,
    ) {
        let site_bytes = if bif != 0 { 16 } else { 12 };
        debug_assert!(baseline.len() >= site_bytes);
        let entry = baseline.end - site_bytes;
        // `emit_call_light_bif`: ARG4 = export, ARG8 = BIF, ARG3 = entry.
        self.load_import(Gpr::x(3), export.get() as u32);
        if bif != 0 {
            self.code.ldr_literal(Gpr::x(7), bif);
        }
        self.code.emit(|e| {
            e.mov_const(Gpr::x(2), entry as u64)?;
            // `fragment_call(call_light_bif_shared)` from the baseline instruction.
            e.mov_const(Gpr::x(30), baseline.end as u64)
        });
        // `emit_call_light_bif_shared` up to `check_bif_return`.
        emit_call_light_bif_head(&mut self.code, paths);
        self.code.cbz(Gpr::x(0), paths.non_value);
        emit_light_bif_result(&mut self.code);
    }

    /// Emits the region's out-of-line light BIF paths with the baseline continuation.
    pub fn emit_tier2_light_bif_tail(&mut self, paths: LightBifLabels) {
        let context_switch = self.fragment_label(self.ga(GlobalLabels::ContextSwitchSimplified));
        let raise_exception = self.fragment_label(self.ga(GlobalLabels::RaiseExceptionShared));
        emit_call_light_bif_tail(&mut self.code, context_switch, raise_exception, paths);
    }
}
