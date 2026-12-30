//! Yielding and process exit: `i_test_yield`, `i_yield`, `normal_exit` and `continue_exit`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

use crate::common::args::ArgVal;
use crate::x86::beam_asm::register::{ARG1, ARG2, ARG3, C_P};
use crate::x86::beam_asm::{Update, get_x_ref_at, process, process_ref};
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::BeamModuleAssembler;
use crate::x86::rt::{addr, erts_continue_exit_process, erts_do_exit_process};
use arinsal_term::{Term, atoms};
use arinsal_x64::enc::{CondCode, Mem};

impl BeamModuleAssembler {
    /// `emit_i_test_yield()`: the reduction test of a function prologue, right after the
    /// breakpoint trampoline. `ARG3` is the return address `i_test_yield_shared` resumes at
    /// (`current_label + TEST_YIELD_RETURN_OFFSET`, the end of this instruction).
    ///
    /// Beyond erts: in a module that can load NIFs the test ends at `NIFABLE_BODY_OFFSET`. It
    /// branches to the body instead of the yield, so it runs as many instructions.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3217-3252 (emit_i_test_yield),
    // OTP-29.1.1.
    pub fn emit_i_test_yield(&mut self) {
        use super::beam_asm::register::FCALLS;
        use super::beam_asm_global::test_yield_return_offset;
        use crate::common::beam_asm_h::{BEAM_ASM_FUNC_PROLOGUE_SIZE, NIFABLE_BODY_OFFSET};
        let current = self
            .current_label()
            .expect("i_test_yield outside a function");
        debug_assert_eq!(
            self.current_label_offset(),
            Some(self.asm.a.offset() - BEAM_ASM_FUNC_PROLOGUE_SIZE)
        );
        let return_offset = if self.may_load_nif {
            NIFABLE_BODY_OFFSET as u32
        } else {
            test_yield_return_offset()
        };
        self.asm.emit_enter_frame();
        self.asm
            .a
            .emit_rip_label(current, |e| e.lea(ARG3, Mem::rip(return_offset as i32, 8)));
        if arinsal_alloc::erts_alcu_enable_code_atags() {
            self.asm
                .emit(|e| e.mov_mr(process_ref(process::I, 8), ARG3));
        }
        self.asm.emit(|e| e.dec_r(FCALLS));
        if self.may_load_nif {
            // The body starts behind the stub `load_nif` copies here (`NIFABLE_BODY_OFFSET`).
            let body = self.asm.new_label();
            self.asm.short_jcc(CondCode::G, body);
            let fragment = self.ga_get(GlobalLabels::ITestYieldNifableShared);
            let target = self.resolve_fragment(fragment);
            self.asm.jmp(target);
            let emitted = self.asm.a.offset() - self.current_label_offset().expect("entry");
            self.asm.embed_zeros(NIFABLE_BODY_OFFSET - emitted);
            self.asm.bind(body);
        } else {
            let fragment = self.ga_get(GlobalLabels::ITestYieldShared);
            let target = self.resolve_fragment(fragment);
            self.asm.a.jcc_near(CondCode::LE as u8, target);
            self.asm.align_code(4);
        }
        debug_assert_eq!(
            self.current_label_offset(),
            Some(self.asm.a.offset() - return_offset as usize)
        );
    }

    /// Returns `true` in X0 and calls the shared dispatch return fragment.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3254-3263 (emit_i_yield), OTP-29.1.1.
    pub fn emit_i_yield(&mut self) {
        let fragment = self.ga_get(GlobalLabels::DispatchReturn);
        self.mov_arg_to_mem(
            get_x_ref_at(0, 8),
            ArgVal::immed(Term::atom(atoms::TRUE).word()),
            ARG1,
        );
        // `fragment_call(resolve_fragment(ga->get_dispatch_return()))` (NATIVE_ERLANG_STACK).
        let thunk = self.resolve_fragment(fragment);
        self.asm.fragment_call(thunk)
    }
}

// Port of erts/emulator/beam/jit/x86/instr_common.cpp:268-300, OTP-29.1.1.
impl BeamModuleAssembler {
    /// Exits normally, then jumps to the global scheduler loop.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:268-285 (emit_normal_exit), OTP-29.1.1.
    pub fn emit_normal_exit(&mut self) {
        let do_schedule = self.ga_get(GlobalLabels::DoSchedule);
        let spec = Update::HEAP_ALLOC.union(Update::REDUCTIONS);
        self.asm.emit_enter_runtime(spec);
        // `EXC_NORMAL` is `EXC_EXIT` with the normal-exit index from `error.h`.
        self.asm.emit(|e| {
            e.mov_mi(
                process_ref(process::FREASON, 8),
                (crate::exc::EXC_EXIT | (1 << crate::exc::EXC_OFFSET)) as i64,
            )
        });
        self.asm
            .emit(|e| e.mov_mi(process_ref(process::ARITY, 1), 0));
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.mov_imm(ARG2, Term::atom(atoms::NORMAL).word());
        self.asm
            .runtime_call(addr(erts_do_exit_process as *const ()));
        self.asm.emit_leave_runtime(spec);
        let schedule = self.resolve_fragment(do_schedule);
        self.asm.jmp(schedule);
    }

    /// Continues an exit already in progress, then jumps to the scheduler loop.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:287-300 (emit_continue_exit),
    // OTP-29.1.1.
    pub fn emit_continue_exit(&mut self) {
        let do_schedule = self.ga_get(GlobalLabels::DoSchedule);
        let spec = Update::HEAP_ALLOC.union(Update::REDUCTIONS);
        self.asm.emit_enter_runtime(spec);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm
            .runtime_call(addr(erts_continue_exit_process as *const ()));
        self.asm.emit_leave_runtime(spec);
        let schedule = self.resolve_fragment(do_schedule);
        self.asm.jmp(schedule);
    }
}
