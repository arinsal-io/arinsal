//! Beyond erts: an instruction a tier-2 region runs through its baseline emitter, and a light BIF
//! call a region makes with the baseline frame.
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
//! A light BIF call runs the head of `call_light_bif_shared` in the region with the frame the
//! baseline instruction builds: its entry address in `ARG3` and its return address pushed as
//! the CP. Only a value returned without a wanted collection comes back to the region; every
//! other path jumps to a locally emitted copy of the fragment's tail (the traced or `save_calls`
//! dispatch, the yield, the trap or raise of a non-value, the collection after the call), so
//! the process traps, yields, raises and collects exactly as from the baseline instruction and
//! then continues in the baseline.
// Port of erts/emulator/beam/jit/x86/beam_asm_module.cpp (BeamModuleAssembler::emit) and
// instr_bif.cpp (emit_call_light_bif, emit_call_light_bif_shared up to check_bif_return),
// OTP-29.1.1.

use super::beam_asm::register::{ARG1, ARG2, ARG3, ARG4, RET};
use super::beam_asm_global::GlobalLabels;
use super::beam_asm_module::BeamModuleAssembler;
use crate::common::args::{ArgExport, ArgLabel, ArgVal};
use crate::common::tier2::LightBifLabels;
use arinsal_beamops::beam_opcodes::{op_call_light_bif_be, op_i_bs_create_bin_jItd};
use arinsal_x64::buf::Label;
use arinsal_x64::enc::{CondCode, RSP, qword_ptr};
use std::ops::Range;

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
            let paths = *call_light_bif.get_or_insert_with(|| self.asm.new_call_light_bif_labels());
            self.emit_tier2_call_light_bif(args[0].val, args[1].r#as(), baseline, paths);
        } else if specific_op == op_i_bs_create_bin_jItd && args[0].as_label() == Some(0) {
            // `bs_create_bin_error_shared` aligns its return address down to 8 bytes: an
            // aligned address inside the instruction resolves to its line.
            let at = baseline.start.next_multiple_of(8);
            debug_assert!(at < baseline.end);
            let error = self.ga_get(GlobalLabels::BsCreateBinErrorShared);
            let label = self.asm.new_label();
            let module_thunk = self.dispatch_table.insert(error, label);
            self.emit(usize::from(specific_op), args);
            match module_thunk {
                Some(module_thunk) => self.dispatch_table.insert(error, module_thunk),
                None => self.dispatch_table.remove(&error),
            };
            thunk = Some((label, at));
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

    /// The error thunk of an opaque body-context `bs_create_bin`: the return address its call
    /// pushed becomes `at`, the instruction's address in the baseline, and
    /// `bs_create_bin_error_shared` raises there, as from the baseline instruction.
    // Port of erts/emulator/beam/jit/x86/instr_bs.cpp:1080-1112
    // (emit_bs_create_bin_error_shared: the error address is the return address), OTP-29.1.1.
    pub fn emit_tier2_baseline_error_thunk(&mut self, label: Label, at: usize) {
        self.asm.bind(label);
        self.asm.mov_imm(ARG2, at as u64);
        self.asm.emit(|e| e.mov_mr(qword_ptr(RSP, 0), ARG2));
        let error = self.ga_get(GlobalLabels::BsCreateBinErrorShared);
        let module_thunk = self.resolve_fragment(error);
        self.asm.jmp(module_thunk);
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
