//! Beyond erts: an instruction a tier-2 region runs through its baseline emitter, and a light
//! BIF call a region makes with the baseline frame; the arm side of `x86/tier2_opaque.rs`.
//!
//! The region has written the instruction's baseline state (its X registers, Y slots and match
//! positions) to the baseline locations before it, so the instruction's own operands are valid
//! and its emitter runs unchanged: it collects with its own `Live` (`emit_gc_test`) and fails to
//! its baseline label. Every BEAM label it names is bound in the region to the baseline label,
//! so a failure continues in the baseline from the exact state the baseline instruction fails
//! from. Where the baseline raises (a body-context `bs_create_bin` calls
//! `bs_create_bin_error_shared`, which raises at its return address), the call goes through a
//! thunk of the instruction's own that makes the return address the instruction's baseline
//! address, as the light BIF call does: no region PC reaches `handle_error`.
//!
//! A light BIF call runs the head of `call_light_bif_shared` in the region with the state the
//! baseline instruction's `bl` sets up: its entry address in `ARG3` and its return address
//! (the instruction's end) in x30. Only a value returned without a wanted collection comes
//! back to the region; every other path branches to a locally emitted copy of the fragment's tail
//! (the traced or `save_calls` dispatch, the yield, the trap or raise of a non-value, the
//! collection after the call), so the process traps, yields, raises and collects exactly as
//! from the baseline instruction and then continues in the baseline.
// Anchors: erts/emulator/beam/jit/arm/beam_asm_module.cpp (BeamModuleAssembler::emit) and
// instr_bif.cpp (emit_call_light_bif, emit_call_light_bif_shared up to check_bif_return),
// OTP-29.1.1.

use std::ops::Range;

use arinsal_a64::buf::Label;
use arinsal_a64::enc::Gpr;
use arinsal_beamops::beam_opcodes::{op_call_light_bif_be, op_i_bs_create_bin_jItd};

use super::beam_asm_global::GlobalLabels;
use super::dispatch::{
    emit_call_light_bif_head, emit_call_light_bif_tail, emit_light_bif_result,
    new_call_light_bif_labels,
};
use super::module::BeamModuleAssembler;
use crate::common::args::{ArgExport, ArgLabel, ArgVal};
use crate::common::tier2::LightBifLabels;

impl BeamModuleAssembler {
    /// Emits `specific_op` with its baseline operands `args` from a region whose baseline
    /// registers hold the instruction's state. `baseline` is the instruction's code in the
    /// baseline. Returns the BEAM labels the instruction may branch to (its fail label), which
    /// the region binds to the baseline labels, and the error thunk of a body-context
    /// `bs_create_bin` with the address it raises at, which the caller emits out of line
    /// ([`Self::emit_tier2_baseline_error_thunk`]).
    pub fn emit_tier2_opaque(
        &mut self,
        specific_op: u16,
        args: &[ArgVal],
        baseline: Range<usize>,
        call_light_bif: &mut Option<LightBifLabels>,
    ) -> (Vec<ArgLabel>, Option<(Label, usize)>) {
        // The region's moves are not in the register cache: the emitter reads every operand
        // from its baseline location, and the region reloads from there after it.
        self.reg_cache.invalidate_all();
        let mut thunk = None;
        if specific_op == op_call_light_bif_be {
            let paths =
                *call_light_bif.get_or_insert_with(|| new_call_light_bif_labels(&mut self.code));
            self.emit_tier2_call_light_bif(args[0].val, args[1].r#as(), baseline, paths);
        } else if specific_op == op_i_bs_create_bin_jItd && args[0].as_label() == Some(0) {
            let error = self.ga(GlobalLabels::BsCreateBinErrorShared);
            let label = self.code.new_label();
            self.code.mark_beam_label(label);
            let module_thunk = self
                .dispatch_fragments
                .iter()
                .position(|&(target, _)| target == error)
                .map(|at| self.dispatch_fragments.remove(at));
            self.dispatch_fragments.push((error, label));
            self.emit(usize::from(specific_op), args);
            self.dispatch_fragments
                .retain(|&(target, _)| target != error);
            self.dispatch_fragments.extend(module_thunk);
            thunk = Some((label, baseline.start));
        } else {
            self.emit(usize::from(specific_op), args);
        }
        self.reg_cache.invalidate_all();
        let labels = args
            .iter()
            .filter_map(|a| a.as_label().filter(|&l| l != 0).map(ArgLabel::new))
            .collect();
        (labels, thunk)
    }

    /// The error thunk of an opaque body-context `bs_create_bin`: the return address its `bl`
    /// set becomes `at`, the instruction's address in the baseline, and
    /// `bs_create_bin_error_shared` raises there, as from the baseline instruction.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1002-1019
    // (emit_bs_create_bin_error_shared: the error address is x30), OTP-29.1.1.
    pub fn emit_tier2_baseline_error_thunk(&mut self, label: Label, at: usize) {
        self.code.bind(label);
        self.code.ldr_literal(Gpr::x(30), at as u64);
        let error = self.ga(GlobalLabels::BsCreateBinErrorShared);
        self.fragment_branch(error);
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
