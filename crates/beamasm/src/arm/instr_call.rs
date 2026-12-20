//! Local calls, export dispatch, and returns.
//! Port of erts/emulator/beam/jit/arm/instr_call.cpp, OTP-29.1.1.

use super::beam_asm::{C_P, E, FCALLS, SUPER_TMP, TMP1, XREGS};
use super::module::BeamModuleAssembler;
use crate::beam_asm_global::GlobalLabels;
use crate::common::args::{ArgLabel, ArgRegister, ArgVal, ArgWord, ArgYRegister};
use crate::common::process;
use arinsal_a64::enc::{Cond, Gpr};

impl BeamModuleAssembler {
    /// Pushes the BEAM continuation pointer onto the Erlang stack.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:429-431 (emit_enter_erlang_frame), OTP-29.1.1.
    pub fn emit_enter_frame(&mut self) {
        self.code.emit(|e| e.str_pre(Gpr::x(30), E, -8));
    }

    /// Pops the BEAM continuation pointer from the Erlang stack.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:429-433, OTP-29.1.1
    pub fn emit_leave_frame(&mut self) {
        self.code.emit(|e| e.ldr_post(Gpr::x(30), E, 8));
    }

    /// Emits a direct local call with an Erlang continuation on the stack.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:71-74, OTP-29.1.1
    pub fn call(&mut self, target: ArgLabel) {
        let target_label = self.resolve_beam_label(target);
        self.code.bl(target_label);
    }

    /// Emits a tail call after releasing the requested Y frame.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:77-80, OTP-29.1.1
    pub fn call_last(&mut self, target: ArgLabel, deallocate: u32) {
        self.deallocate(deallocate);
        self.call_only(target)
    }

    /// Moves a value and performs a local call.
    pub fn move_call(&mut self, src: ArgVal, dst: ArgVal, target: ArgLabel) {
        self.move_(src, dst);
        self.call(target)
    }

    /// Moves a value, deallocates the frame, and performs a local tail call.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:83-115 (emit_move_call_last), OTP-29.1.1
    pub fn move_call_last(
        &mut self,
        src: ArgYRegister,
        dst: ArgRegister,
        target: ArgLabel,
        deallocate: u32,
    ) {
        let src_index = src.get();
        let dst: ArgVal = dst.into();
        let bytes = u64::from(deallocate) * 8;
        if src_index == 0 && deallocate == 1 {
            let var = self.pair_destination(dst, TMP1);
            self.code.emit(|e| e.ldp_post(var.reg, Gpr::x(30), E, 16));
            self.flush_var(var);
            self.branch_to_label(target)
        } else if src_index == 0 && bytes < 256 {
            let var = self.pair_destination(dst, TMP1);
            self.code.emit(|e| e.ldr_post(var.reg, E, bytes as i16));
            self.flush_var(var);
            self.call_only(target)
        } else if src_index + 1 == deallocate {
            let var = self.pair_destination(dst, TMP1);
            self.safe_ldp(var.reg, Gpr::x(30), E, src_index * 8);
            self.flush_var(var);
            self.add(E, E, bytes + 8);
            self.branch_to_label(target)
        } else {
            self.move_(src.into(), dst);
            self.call_last(target, deallocate)
        }
    }

    // `a.b(resolve_beam_label(CallTarget, disp128MB)); mark_unreachable();` of
    // instr_call.cpp:95-96,108-109 (emit_move_call_last).
    fn branch_to_label(&mut self, target: ArgLabel) {
        let target = self.resolve_beam_label(target);
        self.code.b(target);
        self.code.mark_unreachable();
    }
    /// Dispatches through the address word of the `Export` of import `index`.
    ///
    /// Port of erts/emulator/beam/jit/arm/instr_call.cpp:150-164 (emit_i_call_ext,
    /// emit_i_call_ext_only), OTP-29.1.1: the export is loaded into ARG1 (`x0`), its address
    /// for the active code index is called or branched to, and nothing else is set up. The
    /// export trampoline and the other fragments between caller and callee take what they need
    /// from `x30`, which for a non-tail call is the return address (erts keeps it in the stack
    /// frame pushed by the trampoline) and for a tail call the caller's continuation.
    pub fn dispatch_import(&mut self, import: u32, tail: bool) {
        self.load_import(Gpr::x(0), import);
        if tail {
            self.emit_leave_frame();
        }
        self.code.emit(|e| {
            // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:388-403
            // (emit_setup_dispatchable_call), OTP-29.1.1.
            if tail {
                e.ldr_regoff(SUPER_TMP, Gpr::x(0), Gpr::x(24), 3)?;
                e.br(SUPER_TMP)
            } else {
                e.ldr_regoff(TMP1, Gpr::x(0), Gpr::x(24), 3)?;
                e.blr(TMP1)
            }
        });
        if tail {
            // instr_call.cpp:163 (emit_i_call_ext_only).
            self.code.mark_unreachable();
        }
    }
    /// Emits a local tail call without pushing another continuation.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:118-123, OTP-29.1.1
    pub fn call_only(&mut self, target: ArgLabel) {
        self.emit_leave_frame();
        let target = self.resolve_beam_label(target);
        self.code.b(target);
        self.code.mark_unreachable();
    }
    /// `emit_return_do(set_I)`: pops the continuation and returns through
    /// `emit_dispatch_return`; `set_I` also stores it in `c_p->i`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:63 (emit_return_do), OTP-29.1.1.
    pub fn emit_return_do(&mut self, set_i: bool) {
        self.emit_leave_frame();
        self.emit_dispatch_return(set_i);
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:38 (emit_dispatch_return), OTP-29.1.1.
    pub(super) fn emit_dispatch_return(&mut self, set_i: bool) {
        if set_i || arinsal_alloc::erts_alcu_enable_code_atags() {
            // See emit_i_test_yield.
            self.code
                .emit(|e| e.str_uoff(Gpr::x(30), C_P, process::I as u32));
        }
        // The reduction test stays in module code (a shared fragment cost dialyzer dearly).
        self.code.emit(|e| e.subs_imm(FCALLS, FCALLS, 1, false));
        self.fragment_branch_cond(Cond::Mi, self.ga(GlobalLabels::DispatchReturn));
        self.code.emit(|e| e.ret(Gpr::x(30)));
        self.code.mark_unreachable();
    }

    /// Returns through the continuation at the top of the Erlang stack.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:59 (emit_return), OTP-29.1.1.
    pub fn emit_return(&mut self) {
        self.emit_return_do(false);
    }

    /// Beyond erts (docs/runtime/maps-in-place-update.md): `set_uniq_map Map`, after the `new_map` of a marked update of the empty
    /// map: the fresh map is the process's map token.
    pub fn emit_set_uniq_map(&mut self, map: ArgRegister) {
        const UNIQ_MAP: u32 = std::mem::offset_of!(crate::ProcessHeader, uniq_map) as u32;
        let map = self.source_reg_into(map.into(), TMP1);
        self.code.emit(|e| e.str_uoff(map, C_P, UNIQ_MAP));
    }

    /// Beyond erts: `clear_uniq_map`, before an instruction through which a linear
    /// function's value escapes: the process's map token is cleared.
    pub fn emit_clear_uniq_map(&mut self) {
        const UNIQ_MAP: u32 = std::mem::offset_of!(crate::ProcessHeader, uniq_map) as u32;
        self.code.emit(|e| e.str_uoff(Gpr::xzr(), C_P, UNIQ_MAP));
    }

    /// Returns Y0 from a one-word frame while restoring its continuation.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:68 (emit_move_deallocate_return), OTP-29.1.1.
    pub fn emit_move_deallocate_return(&mut self) {
        self.code.emit(|e| e.ldp_post(XREGS[0], Gpr::x(30), E, 16));
        self.emit_dispatch_return(false);
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:73-75 (emit_i_call), OTP-29.1.1.
    pub fn emit_i_call(&mut self, call_target: ArgLabel) {
        self.call(call_target)
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:77-81 (emit_i_call_last), OTP-29.1.1.
    pub fn emit_i_call_last(&mut self, call_target: ArgLabel, deallocate: ArgWord) {
        let deallocate = u32::try_from(deallocate.get()).expect("stack size fits u32");
        self.call_last(call_target, deallocate)
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:117-121 (emit_i_call_only), OTP-29.1.1.
    pub fn emit_i_call_only(&mut self, call_target: ArgLabel) {
        self.call_only(call_target)
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:83-115 (emit_move_call_last), OTP-29.1.1.
    pub fn emit_move_call_last(
        &mut self,
        src: ArgYRegister,
        dst: ArgRegister,
        call_target: ArgLabel,
        deallocate: ArgWord,
    ) {
        let deallocate = u32::try_from(deallocate.get()).expect("stack size fits u32");
        self.move_call_last(src, dst, call_target, deallocate)
    }

    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:172-207 (emit_move_call_ext_last),
    // OTP-29.1.1.
    pub fn emit_move_call_ext_last(
        &mut self,
        src: ArgYRegister,
        dst: ArgRegister,
        exp: ArgVal,
        deallocate: ArgWord,
    ) {
        let import = exp.val as u32;
        let deallocate = u32::try_from(deallocate.get()).expect("stack size fits u32");
        let src_index = src.get();
        let dst: ArgVal = dst.into();
        let bytes = u64::from(deallocate) * 8;
        if src_index == 0 && deallocate == 1 {
            let var = self.pair_destination(dst, TMP1);
            self.load_import(Gpr::x(0), import);
            self.code.emit(|e| e.ldp_post(var.reg, Gpr::x(30), E, 16));
            self.flush_var(var);
            self.branch_dispatchable_arg1()
        } else if src_index == 0 && bytes < 256 {
            let var = self.pair_destination(dst, TMP1);
            self.code.emit(|e| e.ldr_post(var.reg, E, bytes as i16));
            self.flush_var(var);
            self.dispatch_import(import, true)
        } else if src_index + 1 == deallocate {
            let var = self.pair_destination(dst, TMP1);
            self.load_import(Gpr::x(0), import);
            self.safe_ldp(var.reg, Gpr::x(30), E, src_index * 8);
            self.flush_var(var);
            self.add(E, E, bytes + 8);
            self.branch_dispatchable_arg1()
        } else {
            self.move_(src.into(), dst);
            self.deallocate(deallocate);
            self.dispatch_import(import, true)
        }
    }

    /// `branch(emit_setup_dispatchable_call(ARG1)); mark_unreachable();`: tail-calls
    /// `Export.dispatch.addresses[active_code_ix]` of the export in ARG1.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:315-318,388-403 (branch,
    // emit_setup_dispatchable_call), OTP-29.1.1.
    fn branch_dispatchable_arg1(&mut self) {
        self.code.emit(|e| {
            e.ldr_regoff(SUPER_TMP, Gpr::x(0), Gpr::x(24), 3)?;
            e.br(SUPER_TMP)
        });
        self.code.mark_unreachable();
    }
}
