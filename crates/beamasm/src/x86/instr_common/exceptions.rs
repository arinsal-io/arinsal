//! Raising and catching: `badmatch`, `case_end`, `if_end`, `badrecord`, `catch`, `try_*`, `raise`,
//! `build_stacktrace`, `raw_raise` and the global fragments `raise_shared` and `catch_end_shared`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

use crate::common::args::ArgVal;
use crate::x86::beam_asm::register::{ARG1, ARG2, ARG3, ARG4, C_P, E, HTOP, RET, RETD};
use crate::x86::beam_asm::{Disp, Imm, Update, get_x_ref_at, process, process_ref};
use crate::x86::beam_asm_global::{BeamGlobalAssembler, GlobalLabels};
use crate::x86::beam_asm_module::{BeamModuleAssembler, Patch, PatchCatch, arg_label};
use crate::x86::rt::{add_stacktrace, addr, build_stacktrace, erts_sanitize_freason, raw_raise};
use arinsal_term::{Term, atoms};
use arinsal_x64::enc::{CondCode, qword_ptr};

impl BeamGlobalAssembler {
    /// Attaches a stacktrace to an error reason: `ARG3` is the reason, `ARG2` the trace.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3138-3152 (emit_raise_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_raise_shared(&mut self) {
        let a = &mut self.asm;
        a.emit(|e| e.mov_mr(process_ref(process::FVALUE, 8), ARG3));
        a.emit(|e| e.mov_mr(process_ref(process::FTRACE, 8), ARG2));
        a.emit_enter_runtime(Update::NONE);
        a.emit(|e| e.mov_rr(ARG1, C_P));
        a.runtime_call(addr(erts_sanitize_freason as *const ()));
        a.emit_leave_runtime(Update::NONE);
        a.mov_imm(ARG4, 0);
        let label = self.label(GlobalLabels::RaiseException);
        self.asm.jmp(label);
    }

    /// The value of a `catch`: a thrown value as is, an error reason with its stacktrace,
    /// anything else as `{'EXIT', Reason}`; class in x3, value in x1, trace in x2, result in
    /// x0.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3021-3083 (emit_catch_end_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_catch_end_shared(&mut self) {
        let throw = Imm::from(Term::atom(atoms::THROW));
        let error = Imm::from(Term::atom(atoms::ERROR));
        let exit = Imm::from(Term::atom(atoms::EXIT_2));
        let garbage_collect = self.label(GlobalLabels::GarbageCollect);
        let a = &mut self.asm;
        let (not_throw, not_error, after_gc) = (a.new_label(), a.new_label(), a.new_label());
        a.emit_enter_frame();
        // Load thrown value / reason into ARG2 for add_stacktrace.
        a.emit(|e| e.mov_rm(ARG2, get_x_ref_at(1, 8)));
        a.emit(|e| e.cmp_mi(get_x_ref_at(3, 8), throw.get()));
        a.short_jcc(CondCode::NE, not_throw);
        // Thrown value, return it in x0.
        a.emit(|e| e.mov_mr(get_x_ref_at(0, 8), ARG2));
        a.emit_leave_frame();
        a.emit(|e| e.ret());

        a.bind(not_throw);
        a.emit(|e| e.cmp_mi(get_x_ref_at(3, 8), error.get()));
        a.jcc(CondCode::NE, not_error);
        // This is an error, attach a stacktrace to the reason.
        a.emit_enter_runtime(Update::HEAP_ALLOC);
        a.emit(|e| e.mov_rr(ARG1, C_P));
        a.emit(|e| e.mov_rm(ARG3, get_x_ref_at(2, 8)));
        a.runtime_call(addr(add_stacktrace as *const ()));
        a.emit_leave_runtime(Update::HEAP_ALLOC);
        // not_error assumes stacktrace/reason is in ARG2.
        a.emit(|e| e.mov_rr(ARG2, RET));

        a.bind(not_error);
        let bytes_needed = Disp::try_from((3 + arinsal_term::s_reserved()) * 8)
            .expect("catch tuple heap displacement");
        a.emit(|e| e.lea(ARG3, qword_ptr(HTOP, bytes_needed.get())));
        a.emit(|e| e.cmp_rr(ARG3, E));
        a.short_jcc(CondCode::BE, after_gc);
        // Preserve stacktrace / reason.
        a.emit(|e| e.mov_mr(get_x_ref_at(0, 8), ARG2));
        a.mov_imm(ARG4, 1);
        a.aligned_call_label(garbage_collect);
        a.emit(|e| e.mov_rm(ARG2, get_x_ref_at(0, 8)));
        a.bind(after_gc);
        // make_arityval(2).
        a.emit(|e| e.mov_mi(qword_ptr(HTOP, 0), 2 << 6));
        a.emit(|e| e.mov_mi(qword_ptr(HTOP, 8), exit.get()));
        a.emit(|e| e.mov_mr(qword_ptr(HTOP, 16), ARG2));
        a.emit(|e| e.lea(RET, qword_ptr(HTOP, 2)));
        a.emit(|e| e.add_ri(HTOP, 24));
        a.emit(|e| e.mov_mr(get_x_ref_at(0, 8), RET));
        a.emit_leave_frame();
        a.emit(|e| e.ret());
    }
}

// Port of erts/emulator/beam/jit/x86/instr_common.cpp:82-106, 2966-3197, OTP-29.1.1.
impl BeamModuleAssembler {
    /// Emits the common raise path after setting `freason`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:82-86 (emit_error), OTP-29.1.1.
    fn emit_error(&mut self, reason: u64) {
        self.asm
            .emit(|e| e.mov_mi(process_ref(process::FREASON, 8), reason as i64));
        self.emit_raise_exception()
    }

    /// `badmatch(Src)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2966-2969 (emit_badmatch), OTP-29.1.1.
    pub fn emit_badmatch(&mut self, src: ArgVal) {
        self.mov_arg_to_mem(process_ref(process::FVALUE, 8), src, ARG1);
        self.emit_error(crate::exc::EXC_BADMATCH)
    }

    /// `case_end(Src)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2971-2974 (emit_case_end), OTP-29.1.1.
    pub fn emit_case_end(&mut self, src: ArgVal) {
        self.mov_arg_to_mem(process_ref(process::FVALUE, 8), src, ARG1);
        self.emit_error(crate::exc::EXC_CASE_CLAUSE)
    }

    /// Raises `system_limit`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2976-2978
    // (emit_system_limit_body), OTP-29.1.1.
    pub fn emit_system_limit_body(&mut self) {
        self.emit_error(crate::exc::EXC_SYSTEM_LIMIT)
    }

    /// Raises `if_clause`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2980-2982 (emit_if_end), OTP-29.1.1.
    pub fn emit_if_end(&mut self) {
        self.emit_error(crate::exc::EXC_IF_CLAUSE)
    }

    /// `badrecord(Src)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2984-2987 (emit_badrecord), OTP-29.1.1.
    pub fn emit_badrecord(&mut self, src: ArgVal) {
        self.mov_arg_to_mem(process_ref(process::FVALUE, 8), src, ARG1);
        self.emit_error(crate::exc::EXC_BADRECORD)
    }

    /// Registers a catch handler and leaves its tag for `patch_catches`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2989-3011 (emit_catch), OTP-29.1.1.
    pub fn emit_catch(&mut self, catch_tag: ArgVal, handler: ArgVal) {
        debug_assert!(catch_tag.is_y_register(), "catch tag must be a Y register");
        let handler = self.resolve_beam_label(arg_label(handler));
        self.asm.emit(|e| e.inc_m(process_ref(process::CATCHES, 8)));
        let patch_at = self.asm.new_label();
        self.asm.bind(patch_at);
        self.asm.emit(|e| e.mov_ri(RETD, i32::MAX as i64));
        self.mov_arg_from_reg(catch_tag, RET);
        self.catches.push(PatchCatch {
            patch: Patch {
                at: patch_at,
                ptr_offs: 1,
                val_offs: 0,
            },
            handler,
        });
    }

    /// Stores `Src` and raises with the `try_clause` reason.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3133-3135 (emit_try_case_end),
    // OTP-29.1.1.
    pub fn emit_try_case_end(&mut self, src: ArgVal) {
        self.mov_arg_to_mem(process_ref(process::FVALUE, 8), src, ARG1);
        self.emit_error(crate::exc::EXC_TRY_CLAUSE)
    }

    /// Handles an exception marker in X0 after clearing the active catch.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3089-3097 (emit_catch_end),
    // OTP-29.1.1.
    pub fn emit_catch_end(&mut self, catch_tag: ArgVal) {
        let next = self.asm.new_label();
        self.emit_try_end(catch_tag);
        self.asm
            .emit(|e| e.cmp_mi(get_x_ref_at(0, 8), arinsal_term::THE_NON_VALUE as i64));
        self.asm.short_jcc(CondCode::NE, next);
        let fragment = self.ga_get(GlobalLabels::CatchEndShared);
        self.asm.fragment_call_abs(fragment);
        self.asm.bind(next);
    }

    /// Decrements the catch count and clears its Y slot.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3100-3103 (emit_try_end), OTP-29.1.1.
    pub fn emit_try_end(&mut self, catch_tag: ArgVal) {
        self.asm.emit(|e| e.dec_m(process_ref(process::CATCHES, 8)));
        self.mov_arg_word(catch_tag, Term::NIL.word(), ARG1)
    }

    /// Decrements the catch count and deallocates its frame.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3105-3108
    // (emit_try_end_deallocate), OTP-29.1.1.
    pub fn emit_try_end_deallocate(&mut self, deallocate: ArgVal) {
        self.asm.emit(|e| e.dec_m(process_ref(process::CATCHES, 8)));
        self.emit_deallocate(deallocate)
    }

    /// Transfers the caught exception class from X3 to X0.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3110-3130 (emit_try_case), OTP-29.1.1.
    pub fn emit_try_case(&mut self, _catch_tag: ArgVal) {
        self.asm.emit(|e| e.dec_m(process_ref(process::CATCHES, 8)));
        self.asm.emit(|e| e.mov_rm(RET, get_x_ref_at(3, 8)));
        self.asm.emit(|e| e.mov_mr(get_x_ref_at(0, 8), RET));
    }

    /// Raises with the provided stacktrace and value through the shared fragment.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3154-3164 (emit_raise), OTP-29.1.1.
    pub fn emit_raise(&mut self, trace: ArgVal, value: ArgVal) {
        let fragment = self.ga_get(GlobalLabels::RaiseShared);
        self.mov_arg_to_reg(ARG3, value);
        self.mov_arg_to_reg(ARG2, trace);
        // `fragment_call(resolve_fragment(ga->get_raise_shared()))`: a call to the module's
        // thunk of the fragment.
        let thunk = self.resolve_fragment(fragment);
        self.asm.fragment_call(thunk);
        self.last_error_offset = self.asm.a.offset();
    }

    /// Builds the stacktrace for X0 through the runtime helper.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3166-3178
    // (emit_build_stacktrace), OTP-29.1.1.
    pub fn emit_build_stacktrace(&mut self) {
        self.mov_arg_to_reg(ARG2, ArgVal::xreg(0));
        self.asm.emit_enter_runtime(Update::HEAP_ALLOC);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.runtime_call(addr(build_stacktrace as *const ()));
        self.asm.emit_leave_runtime(Update::HEAP_ALLOC);
        self.asm.emit(|e| e.mov_mr(get_x_ref_at(0, 8), RET));
    }

    /// Re-raises X2's saved trace, X0's class, and X1's value.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3179-3197 (emit_raw_raise),
    // OTP-29.1.1.
    pub fn emit_raw_raise(&mut self) {
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, ArgVal::xreg(2));
        self.mov_arg_to_reg(ARG2, ArgVal::xreg(0));
        self.mov_arg_to_reg(ARG3, ArgVal::xreg(1));
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.emit(|e| e.mov_rr(ARG4, C_P));
        self.asm.runtime_call(addr(raw_raise as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.short_jcc(CondCode::NE, next);
        self.emit_raise_exception();
        self.asm.bind(next);
        self.mov_arg_to_mem(
            get_x_ref_at(0, 8),
            ArgVal::immed(Term::atom(atoms::BADARG).word()),
            ARG1,
        )
    }
}
