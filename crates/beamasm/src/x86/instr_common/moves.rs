//! Register moves: `i_move`, `move_two_words`, `swap`, `init_yregs` and `self`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

use crate::common::args::{
    ArgRegister, ArgSource, ArgVal, ArgWord, ArgYRegister, Relation, memory_relation,
};
use crate::x86::beam_asm::register::{ARG1, ARG2};
use crate::x86::beam_asm::{get_y_ref, process, process_ref};
use crate::x86::beam_asm_module::BeamModuleAssembler;
use arinsal_term::Term;
use arinsal_x64::enc;

impl BeamModuleAssembler {
    /// `i_move Src Dst`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:654-661 (emit_i_move), OTP-29.1.1.
    pub fn emit_i_move(&mut self, src: ArgSource, dst: ArgRegister) {
        let spill = self.alloc_temp_reg();
        self.mov_arg(dst.into(), src.into(), spill)
    }

    /// `init_yregs Size Ys`: stores NIL in every listed Y register, using `stosq` for runs
    /// of consecutive ones.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:569-648 (emit_init_yregs),
    // OTP-29.1.1.
    pub fn emit_init_yregs(&mut self, size: ArgWord, args: &[ArgVal]) {
        let count = usize::try_from(size.get()).expect("init_yregs count fits usize");
        debug_assert_eq!(count, args.len());
        if count == 1 {
            return self.mov_arg_word(args[0], Term::NIL.word(), ARG1);
        }
        let mut i = 0;
        let mut y_ptr: i64 = -1;
        self.asm.mov_imm(enc::RAX, Term::NIL.word());
        while i < count {
            let first = args[i].r#as::<ArgYRegister>();
            let first_y = first.get();
            let mut slots = 1;
            while i + slots < count
                && first_y as usize + slots == args[i + slots].r#as::<ArgYRegister>().get() as usize
            {
                slots += 1;
            }
            let a = &mut self.asm;
            if slots == 1 {
                a.emit(|e| e.mov_mr(get_y_ref(first, 8), enc::RAX));
            } else {
                if first_y == 0 {
                    // With NATIVE_ERLANG_STACK, `mov` is two bytes shorter than `lea`.
                    a.emit(|e| e.mov_rr(enc::RDI, super::beam_asm::register::E));
                    y_ptr = 0;
                } else if y_ptr < 0 {
                    y_ptr = i64::from(first_y);
                    a.emit(|e| e.lea(enc::RDI, get_y_ref(first, 8)));
                } else {
                    let offset = (i64::from(first_y) - y_ptr) * 8;
                    a.emit(|e| e.add_ri(enc::RDI, offset));
                    y_ptr = i64::from(first_y);
                }
                if slots <= 4 {
                    for _ in 0..slots {
                        a.emit(|e| e.stosq());
                    }
                } else {
                    a.mov_imm(enc::RCX, slots as u64);
                    a.emit(|e| e.rep_stosq());
                }
                y_ptr += slots as i64;
            }
            i += slots;
        }
    }

    /// `move_two_words Src1 Dst1 Src2 Dst2`: two adjacent words to adjacent destinations.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:663-707 (emit_move_two_words),
    // OTP-29.1.1.
    pub fn emit_move_two_words(
        &mut self,
        src1: ArgSource,
        dst1: ArgRegister,
        src2: ArgSource,
        dst2: ArgRegister,
    ) {
        let (src1, dst1, src2, dst2) = (src1.into(), dst1.into(), src2.into(), dst2.into());
        debug_assert!(
            memory_relation(src1, src2) == Relation::Consecutive,
            "move_two_words sources not consecutive"
        );
        debug_assert!(
            memory_relation(dst1, dst2) != Relation::None,
            "move_two_words destinations not adjacent"
        );
        // erts moves the pair with one 16-byte `vmovups` / `vpermilpd` load and store.
        let (r1, r2) = self.load_slot_pair(src1, src2);
        self.mov_arg_from_reg(dst1, r1);
        self.mov_arg_from_reg(dst2, r2)
    }

    /// `swap R1 R2`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:709-748 (emit_swap), OTP-29.1.1.
    pub fn emit_swap(&mut self, r1: ArgRegister, r2: ArgRegister) {
        let (r1, r2) = (r1.into(), r2.into());
        let (v1, v2) = match memory_relation(r1, r2) {
            // erts swaps adjacent slots with one 16-byte `vpermilpd` load and store.
            Relation::Consecutive | Relation::ReverseConsecutive => self.load_slot_pair(r1, r2),
            Relation::None => {
                self.mov_arg_to_reg(ARG1, r1);
                self.mov_arg_to_reg(ARG2, r2);
                (ARG1, ARG2)
            }
        };
        self.mov_arg_from_reg(r2, v1);
        self.mov_arg_from_reg(r1, v2)
    }

    /// `self Dst`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:914-924 (emit_self), OTP-29.1.1.
    pub fn emit_self(&mut self, dst: ArgRegister) {
        let reg = self.alloc_temp_reg();
        self.preserve_cache(&[reg], &[], |m| {
            m.asm
                .emit(|e| e.mov_rm(reg, process_ref(process::SELF_PID, 8)));
        });
        self.mov_arg_from_reg(dst.into(), reg)
    }
}
