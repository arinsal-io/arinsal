//! Beyond erts: a light BIF call a tier-2 region makes with the baseline frame.
//!
//! A light BIF call runs the head of `call_light_bif_shared` in the region with the frame the
//! baseline instruction builds: its entry address in `ARG3` and its return address pushed as
//! the CP. Only a value returned without a wanted collection comes back to the region; every
//! other path jumps to a locally emitted copy of the fragment's tail (the traced or `save_calls`
//! dispatch, the yield, the trap or raise of a non-value, the collection after the call), so
//! the process traps, yields, raises and collects exactly as from the baseline instruction and
//! then continues in the baseline.
// Port of erts/emulator/beam/jit/x86/instr_bif.cpp
// (emit_call_light_bif, emit_call_light_bif_shared up to check_bif_return),
// OTP-29.1.1.

use super::beam_asm::register::{ARG1, ARG3, ARG4, RET};
use super::beam_asm_global::GlobalLabels;
use super::beam_asm_module::BeamModuleAssembler;
use crate::common::args::{ArgExport, ArgVal};
use crate::common::tier2::LightBifLabels;
use arinsal_x64::enc::CondCode;
use std::ops::Range;

impl BeamModuleAssembler {
    /// Emits the baseline light BIF call from the region's materialized state.
    pub fn emit_tier2_light_bif(
        &mut self,
        args: &[ArgVal],
        baseline: Range<usize>,
        call_light_bif: &mut Option<LightBifLabels>,
    ) {
        self.reg_cache.invalidate_all();
        let paths = *call_light_bif.get_or_insert_with(|| self.asm.new_call_light_bif_labels());
        self.emit_tier2_call_light_bif(args[0].val, args[1].r#as(), baseline, paths);
        self.reg_cache.invalidate_all();
    }

    /// `call_light_bif Bif Export` from a region. `baseline` is the baseline instruction's
    /// code: its entry (after `align_erlang_cp`) and the return address its `fragment_call`
    /// pushes (the instruction's end, 4-aligned by `aligned_call`).
    // Port of erts/emulator/beam/jit/x86/instr_bif.cpp:673-689, OTP-29.1.1.
    fn emit_tier2_call_light_bif(
        &mut self,
        bif: u64,
        export: ArgExport,
        baseline: Range<usize>,
        paths: LightBifLabels,
    ) {
        let entry = baseline.start.next_multiple_of(4);
        // `emit_call_light_bif`.
        self.mov_arg_to_reg(ARG4, export.into());
        self.asm.mov_imm(RET, bif);
        self.asm.mov_imm(ARG3, entry as u64);
        // `fragment_call(call_light_bif_shared)` from the baseline instruction.
        self.asm.mov_imm(ARG1, baseline.end as u64);
        self.asm.emit(|e| e.push_r(ARG1));
        let a = &mut self.asm;
        a.emit_call_light_bif_head(paths);
        a.emit_test_the_non_value(RET);
        a.jcc(CondCode::E, paths.non_value);
        a.emit_light_bif_result();
        a.emit_unwind_frame();
    }

    /// Emits the region's out-of-line light BIF paths with the baseline continuation.
    pub fn emit_tier2_light_bif_tail(&mut self, paths: LightBifLabels) {
        let context_switch = self.ga_get(GlobalLabels::ContextSwitchSimplified);
        let raise_exception = self.ga_get(GlobalLabels::RaiseExceptionShared);
        let context_switch = self.resolve_fragment(context_switch);
        let raise_exception = self.resolve_fragment(raise_exception);
        self.asm
            .emit_call_light_bif_tail(paths, context_switch, raise_exception);
    }
}
