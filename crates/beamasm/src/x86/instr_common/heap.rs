//! Heap and stack frames: `gc_test`, `gc_test_preserve`, `test_heap`, `allocate`, `allocate_heap`,
//! `deallocate` and `i_trim`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

use crate::common::args::{ArgVal, ArgWord};
use crate::x86::beam_asm::get_x_ref_at;
use crate::x86::beam_asm::register::{ARG3, ARG4, E, HTOP};
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::{BeamModuleAssembler, arg_word};
use arinsal_x64::enc;
use arinsal_x64::enc::{CondCode, qword_ptr};

impl BeamModuleAssembler {
    /// `i_trim Words`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:650-652 (emit_i_trim), OTP-29.1.1.
    pub fn emit_i_trim(&mut self, words: ArgWord) {
        self.trim_preserve_cache(words)
    }

    /// `emit_gc_test_preserve(Need, Live, Preserve, preserve_reg)`: a heap test whose garbage
    /// collection keeps `preserve` (held in `preserve_reg`) alive.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:109-152 (emit_gc_test_preserve),
    // OTP-29.1.1.
    pub fn emit_gc_test_preserve(
        &mut self,
        need: u64,
        live: u64,
        preserve: ArgVal,
        preserve_reg: enc::Gp,
    ) {
        let bytes_needed = ((need + arinsal_term::s_reserved() as u64) * 8) as i32;
        let after_gc_check = self.asm.new_label();
        assert_ne!(preserve_reg, ARG3);
        self.asm
            .emit(|e| e.lea(ARG3, qword_ptr(HTOP, bytes_needed)));
        self.asm.emit(|e| e.cmp_rr(ARG3, E));
        self.asm.short_jcc(CondCode::BE, after_gc_check);
        let garbage_collect = self.ga_get(GlobalLabels::GarbageCollect);
        // The preserved term need not be stashed when it is currently live.
        if !(preserve.is_x_register() && preserve.reg().is_some_and(|x| u64::from(x) >= live)) {
            self.asm.mov_imm(ARG4, live);
            self.asm.fragment_call_abs(garbage_collect);
            self.mov_arg_to_reg(preserve_reg, preserve);
        } else {
            let slot = get_x_ref_at(live as u32, 8);
            self.asm.emit(|e| e.mov_mr(slot, preserve_reg));
            self.asm.mov_imm(ARG4, live + 1);
            self.asm.fragment_call_abs(garbage_collect);
            self.asm.emit(|e| e.mov_rm(preserve_reg, slot));
        }
        self.asm.bind(after_gc_check);
    }

    /// `emit_gc_test(Ns, Nh, Live)`: collects garbage unless `ns` stack and `nh` heap words
    /// are free.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:154-175 (emit_gc_test), OTP-29.1.1.
    pub fn emit_gc_test(&mut self, ns: u64, nh: u64, live: u64) {
        let bytes_needed = ((ns + nh + arinsal_term::s_reserved() as u64) * 8) as i32;
        let after_gc_check = self.asm.new_label();
        self.asm
            .emit(|e| e.lea(ARG3, qword_ptr(HTOP, bytes_needed)));
        self.asm.emit(|e| e.cmp_rr(ARG3, E));
        self.asm.short_jcc(CondCode::BE, after_gc_check);
        self.asm.mov_imm(ARG4, live);
        let garbage_collect = self.ga_get(GlobalLabels::GarbageCollect);
        self.asm.fragment_call_abs(garbage_collect);
        self.asm.bind(after_gc_check);
    }
}

// Port of erts/emulator/beam/jit/x86/instr_common.cpp:219-266, 926-1089, OTP-29.1.1.
impl BeamModuleAssembler {
    /// `allocate_heap(NeedStack, NeedHeap, Live)` on erts' native Erlang stack.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:219-238 (emit_allocate_heap),
    // OTP-29.1.1.
    pub fn emit_allocate_heap(&mut self, need_stack: ArgVal, need_heap: ArgVal, live: ArgVal) {
        let stack_words = arg_word(need_stack);
        debug_assert!(stack_words <= 1024);
        self.emit_gc_test(stack_words, arg_word(need_heap), arg_word(live));
        if stack_words > 0 {
            self.asm.emit(|e| e.sub_ri(E, (stack_words * 8) as i64));
        }
    }

    /// `allocate(NeedStack, Live)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:240-243 (emit_allocate), OTP-29.1.1.
    pub fn emit_allocate(&mut self, need_stack: ArgVal, live: ArgVal) {
        self.emit_allocate_heap(need_stack, ArgVal::word(0), live)
    }

    /// Deallocates a frame on erts' native Erlang stack (`RA` adjusts `E`; `FP_RA` leaves it
    /// to `emit_leave_frame`).
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:245-261 (emit_deallocate), OTP-29.1.1.
    pub fn emit_deallocate(&mut self, deallocate: ArgVal) {
        let words = arg_word(deallocate);
        debug_assert!(words <= 1023);
        if super::beam_asm::erts_frame_layout() == super::beam_asm::FrameLayout::Ra && words > 0 {
            self.asm.emit(|e| e.add_ri(E, (words * 8) as i64));
        }
    }

    /// `test_heap(Nh, Live)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:263-266 (emit_test_heap), OTP-29.1.1.
    pub fn emit_test_heap(&mut self, need_heap: ArgVal, live: ArgVal) {
        self.emit_gc_test(0, arg_word(need_heap), arg_word(live))
    }
}
