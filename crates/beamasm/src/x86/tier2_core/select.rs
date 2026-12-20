//! Multi-way switch emitters (`select_val`, `select_tuple_arity`, `jump_on_val`) for `tier2_core`.
// Port of erts/emulator/beam/jit/x86/instr_select.cpp, OTP-29.1.1.

use super::{
    TAG_HEADER_MASK, TAG_IMMED1_MASK, TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, Tier2EmitStats, Tier2Fact,
    Tier2Operand, fits_i32,
};
use crate::common::types::type_id;
use crate::x86::beam_asm::register::{ARG1, ARG1D, ARG2, ARG2D, RET, RETB, RETD};
use crate::x86::beam_asm::{Distance, emit_boxed_val};
use crate::x86::beam_asm_module::BeamModuleAssembler;
use arinsal_x64::buf::{Label, Section};
use arinsal_x64::enc::{CondCode, Gp, Mem};

impl BeamModuleAssembler {
    /// Emits `select_tuple_arity` over `(arityval_word, target_label)` pairs, omitting boxed and
    /// tuple-header checks when `fact` proves them.
    // Port of erts/emulator/beam/jit/x86/instr_select.cpp:58-92 (emit_i_select_tuple_arity).
    pub fn emit_tier2_select_tuple_arity(
        &mut self,
        src: Tier2Operand,
        fact: Tier2Fact,
        fail: Label,
        cases: &[(u64, Label)],
        stats: &mut Tier2EmitStats,
    ) {
        self.tier2_load_reg(ARG2, src);
        self.tier2_is_boxed(fail, fact, ARG2, Distance::Long, stats);
        let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
        self.asm
            .emit(|e| e.mov_rm(ARG2D, emit_boxed_val(boxed, 0, 4)));
        if fact.masked_types(type_id::MAYBE_BOXED) == type_id::TUPLE {
            stats.subchecks_omitted += 1;
        } else {
            self.asm.emit(|e| e.test_ri(ARG2.r8(), TAG_HEADER_MASK));
            self.asm.jcc(CondCode::NE, fail);
        }
        for &(arity_word, target) in cases {
            self.asm.emit(|e| e.cmp_ri(ARG2D, arity_word as i64));
            self.asm.jcc(CondCode::E, target);
        }
        self.asm.jmp(fail);
    }

    /// Emits `jump_on_val` as an indexed jump table in `Section::Data`, omitting the small-int
    /// tag test when `fact.always_small()`.
    // Port of erts/emulator/beam/jit/x86/instr_select.cpp:199-255 (emit_i_jump_on_val).
    pub fn emit_tier2_jump_on_val(
        &mut self,
        src: Tier2Operand,
        fact: Tier2Fact,
        base: u64,
        fail: Label,
        targets: &[Label],
        stats: &mut Tier2EmitStats,
    ) {
        if targets.is_empty() {
            self.asm.jmp(fail);
            return;
        }
        self.tier2_load_reg(ARG1, src);
        if fact.always_small() {
            stats.subchecks_omitted += 1;
        } else {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.jcc(CondCode::NE, fail);
        }
        self.asm.emit(|e| e.sar_ri(ARG1, TAG_IMMED1_SIZE));
        if base != 0 {
            self.tier2_sub_reg_imm(ARG1, base, ARG2);
        }
        self.asm.emit(|e| e.cmp_ri(ARG1, targets.len() as i64));
        self.asm.jcc(CondCode::AE, fail);

        let table = self.asm.new_label();
        self.asm
            .a
            .emit_rip_label(table, |e| e.lea(RET, Mem::rip(0, 8)));
        self.asm.a.select(Section::Data);
        self.asm.bind(table);
        for &target in targets {
            self.asm.a.align(8);
            self.asm.a.embed_label(target);
        }
        self.asm.a.select(Section::Code);
        self.asm
            .emit(|e| e.jmp_m(Mem::base_index(RET, ARG1, 3, 0, 8)));
    }

    /// Emits `select_val` over tagged immediate values as a linear compare chain (`<= 10` arms,
    /// with erts' power-of-two two-way optimization) or a sorted binary-search tree (`> 10` arms).
    // Port of erts/emulator/beam/jit/x86/instr_select.cpp:20-55, 106-197, 257-300.
    pub fn emit_tier2_select_val(
        &mut self,
        src: Tier2Operand,
        fail: Label,
        cases: &[(u64, Label)],
    ) {
        if cases.is_empty() {
            self.asm.jmp(fail);
            return;
        }
        self.tier2_load_reg(ARG2, src);
        if cases.len() <= 10 {
            self.tier2_linear_search(ARG2, fail, cases);
        } else {
            let mut sorted: Vec<(u64, Label)> = cases.to_vec();
            sorted.sort_unstable_by_key(|&(v, _)| v);
            sorted.dedup_by_key(|(v, _)| *v);
            self.tier2_binsearch_nodes(0, sorted.len() - 1, fail, &sorted);
        }
    }

    fn tier2_linear_search(&mut self, comparand: Gp, fail: Label, cases: &[(u64, Label)]) {
        let count = cases.len();
        let mut index = 0;
        while index < count {
            let (v1, target) = cases[index];
            if index + 1 < count && cases[index + 1].1 == target {
                let v2 = cases[index + 1].0;
                let destructive = index == count - 2;
                if self.tier2_optimized_two_way_select(destructive, v1, v2, target) {
                    index += 2;
                    continue;
                }
            }
            self.tier2_cmp_reg_imm(comparand, v1, ARG1);
            self.asm.jcc(CondCode::E, target);
            index += 1;
        }
        self.asm.jmp(fail);
    }

    fn tier2_optimized_two_way_select(
        &mut self,
        destructive: bool,
        x: u64,
        y: u64,
        target: Label,
    ) -> bool {
        let combined = x | y;
        let diff = x ^ y;
        if diff == 0 || (diff & diff.wrapping_sub(1)) != 0 {
            return false;
        }
        if destructive && fits_i32(diff as i64) {
            self.asm.emit(|e| e.or_ri(ARG2, diff as i64));
            self.tier2_cmp_reg_imm(ARG2, combined, RET);
        } else {
            self.asm.mov_imm(RET, diff);
            self.asm.emit(|e| e.or_rr(RET, ARG2));
            self.tier2_cmp_reg_imm(RET, combined, ARG1);
        }
        self.asm.jcc(CondCode::E, target);
        true
    }

    fn tier2_binsearch_nodes(
        &mut self,
        left: usize,
        right: usize,
        fail: Label,
        cases: &[(u64, Label)],
    ) {
        let remaining = right - left + 1;
        if remaining <= 10 {
            self.tier2_linear_search(ARG2, fail, &cases[left..=right]);
            return;
        }
        let mid = (left + right) >> 1;
        let (mid_val, mid_target) = cases[mid];
        self.tier2_cmp_reg_imm(ARG2, mid_val, ARG1);
        self.asm.jcc(CondCode::E, mid_target);
        if left == mid {
            self.asm.jcc(CondCode::B, fail);
        } else {
            let right_tree = self.asm.new_label();
            self.asm.jcc(CondCode::A, right_tree);
            self.tier2_binsearch_nodes(left, mid - 1, fail, cases);
            self.asm.bind(right_tree);
        }
        self.tier2_binsearch_nodes(mid + 1, right, fail, cases);
    }
}
