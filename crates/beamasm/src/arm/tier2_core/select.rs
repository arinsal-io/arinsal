//! Beyond erts: AArch64 multi-way switch emitters (`select_val`, `select_tuple_arity`,
//! `jump_on_val`) for `tier2_core`, the arm side of `x86/tier2_core/select.rs`. The operand
//! is read in place; the comparisons go through `TMP1`/`TMP2` and `SUPER_TMP`.
// Anchors: erts/emulator/beam/jit/arm/instr_select.cpp (emit_i_select_tuple_arity,
// emit_i_jump_on_val, emit_i_select_val_lins, emit_i_select_val_bins), the arm baseline
// `arm/select.rs`, OTP-29.1.1.

use super::{
    TAG_HEADER_MASK, TAG_IMMED1_MASK, TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, Tier2EmitStats, Tier2Fact,
    Tier2Operand,
};
use crate::arm::beam_asm::{TMP1, TMP2};
use crate::arm::module::BeamModuleAssembler;
use crate::common::types::type_id;
use arinsal_a64::buf::Label;
use arinsal_a64::enc::{Cond, Gpr};

/// Jump tables up to this many entries are inlined in the text after the branch, longer ones
/// go to the `.rodata` section (`embed_vararg_rodata`).
const INLINE_TABLE_ENTRIES: usize = 6;

/// `NZCV::kEqual`: the flags a skipped conditional compare sets, `Z` alone.
const NZCV_EQUAL: u8 = 0b0100;

impl BeamModuleAssembler {
    /// Emits `select_tuple_arity` over `(arityval_word, target_label)` pairs, omitting boxed and
    /// tuple-header checks when `fact` proves them.
    // Port of erts/emulator/beam/jit/arm/instr_select.cpp:258-281 (emit_i_select_tuple_arity),
    // OTP-29.1.1.
    pub fn emit_tier2_select_tuple_arity(
        &mut self,
        src: Tier2Operand,
        fact: Tier2Fact,
        fail: Label,
        cases: &[(u64, Label)],
        stats: &mut Tier2EmitStats,
    ) {
        let r = self.tier2_read_reg(src, TMP1);
        self.tier2_is_boxed(fail, fact, r, stats);
        self.code.emit(|e| e.ldur(TMP1, r, -2));
        if fact.masked_types(type_id::MAYBE_BOXED) == type_id::TUPLE {
            stats.subchecks_omitted += 1;
        } else {
            self.code.emit(|e| e.tst_imm(TMP1, TAG_HEADER_MASK));
            self.code.b_cond(Cond::Ne, fail);
        }
        self.check_pending_stubs();
        for &(arity_word, target) in cases {
            self.cmp_signed(TMP1, arity_word as i64);
            self.code.b_cond(Cond::Eq, target);
        }
        self.code.b(fail);
    }

    /// Emits `jump_on_val` as an indexed jump table, omitting the small-int tag test when
    /// `fact.always_small()`.
    // Port of erts/emulator/beam/jit/arm/instr_select.cpp:448-518 (emit_i_jump_on_val),
    // OTP-29.1.1.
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
            self.code.b(fail);
            return;
        }
        let r = self.tier2_read_reg(src, TMP1);
        if fact.always_small() {
            stats.subchecks_omitted += 1;
        } else {
            self.code.emit(|e| {
                e.and_imm(TMP2, r, TAG_IMMED1_MASK)?;
                e.cmp_imm(TMP2, TAG_IMMED1_SMALL as u16, false)
            });
            self.code.b_cond(Cond::Ne, fail);
        }
        self.code
            .emit(|e| e.asr_imm(TMP1, r, TAG_IMMED1_SIZE as u8));
        if base != 0 {
            self.sub_signed(TMP1, TMP1, base as i64);
        }
        self.cmp_signed(TMP1, targets.len() as i64);
        self.code.b_cond(Cond::Cs, fail);
        let data = (targets.len() <= INLINE_TABLE_ENTRIES).then(|| self.code.new_label());
        match data {
            Some(data) => self.code.adr(TMP2, data),
            None => {
                // embed_vararg_rodata: the table in `.rodata`, its address in the literal pool.
                let relocation = self.code.ldr_literal_reloc(TMP2);
                self.rodata_pointer_patches
                    .push((relocation, self.rodata_words.len()));
                for &target in targets {
                    self.rodata_label_patches
                        .push((self.rodata_words.len(), target));
                    self.rodata_words.push(0);
                }
            }
        }
        self.code.emit(|e| {
            e.ldr_regoff(TMP2, TMP2, TMP1, 3)?;
            e.br(TMP2)
        });
        self.mark_unreachable_check_pending_stubs();
        if let Some(data) = data {
            self.code.bind(data);
            for &target in targets {
                let site = self.code.offset();
                self.code.data_u64(0);
                self.code_label_patches.push((site, target));
            }
        }
    }

    /// Emits `select_val` over tagged immediate values as a linear compare chain (`<= 10` arms,
    /// with erts' power-of-two two-way optimization) or a sorted binary-search tree (`> 10`
    /// arms).
    // Port of erts/emulator/beam/jit/arm/instr_select.cpp (emit_i_select_val_lins,
    // emit_i_select_val_bins, emit_linear_search, emit_binsearch_nodes,
    // emit_optimized_two_way_select), OTP-29.1.1.
    pub fn emit_tier2_select_val(
        &mut self,
        src: Tier2Operand,
        fail: Label,
        cases: &[(u64, Label)],
    ) {
        if cases.is_empty() {
            self.code.b(fail);
            return;
        }
        let r = self.tier2_read_reg(src, TMP1);
        if cases.len() <= 10 {
            self.tier2_linear_search(r, fail, cases);
        } else {
            let mut sorted: Vec<(u64, Label)> = cases.to_vec();
            sorted.sort_unstable_by_key(|&(v, _)| v);
            sorted.dedup_by_key(|(v, _)| *v);
            self.tier2_binsearch_nodes(r, 0, sorted.len() - 1, fail, &sorted);
        }
    }

    // Port of erts/emulator/beam/jit/arm/instr_select.cpp:199-256 (emit_linear_search),
    // OTP-29.1.1.
    fn tier2_linear_search(&mut self, comparand: Gpr, fail: Label, cases: &[(u64, Label)]) {
        // Keep the branch veneers in range before emitting the search.
        self.check_pending_stubs();
        let count = cases.len();
        let mut index = 0;
        while index < count {
            let (v1, target) = cases[index];
            if index + 1 < count && cases[index + 1].1 == target {
                self.tier2_optimized_two_way_select(comparand, v1, cases[index + 1].0, target);
                index += 2;
                continue;
            }
            self.cmp_signed(comparand, v1 as i64);
            self.code.b_cond(Cond::Eq, target);
            index += 1;
        }
        self.code.b(fail);
        self.mark_unreachable_check_pending_stubs();
    }

    /// Two values with one target: a range test when they are adjacent, one `orr` and one
    /// compare when they differ in one bit, else a compare and a conditional compare.
    // Port of erts/emulator/beam/jit/arm/instr_select.cpp:533-582
    // (emit_optimized_two_way_select), OTP-29.1.1.
    fn tier2_optimized_two_way_select(&mut self, comparand: Gpr, x: u64, y: u64, target: Label) {
        let diff = x ^ y;
        if x.wrapping_add(1) == y {
            if x == 0 {
                self.code.emit(|e| e.cmp_imm(comparand, 2, false));
            } else {
                self.sub_signed(TMP2, comparand, x as i64);
                self.code.emit(|e| e.cmp_imm(TMP2, 2, false));
            }
            self.code.b_cond(Cond::Cc, target);
            return;
        }
        if diff.is_power_of_two() {
            self.code.emit(|e| e.orr_imm(TMP2, comparand, diff));
            self.cmp_signed(TMP2, (x | y) as i64);
        } else if x < 32 {
            self.cmp_signed(comparand, y as i64);
            self.code
                .emit(|e| e.ccmp_imm(comparand, x as u8, NZCV_EQUAL, Cond::Ne));
        } else if y.wrapping_neg() < 32 {
            self.cmp_signed(comparand, x as i64);
            self.code
                .emit(|e| e.ccmn_imm(comparand, y.wrapping_neg() as u8, NZCV_EQUAL, Cond::Ne));
        } else {
            self.cmp_signed(comparand, x as i64);
            self.code.emit(|e| {
                e.mov_const(TMP2, y)?;
                e.ccmp_reg(comparand, TMP2, NZCV_EQUAL, Cond::Ne)
            });
        }
        self.code.b_cond(Cond::Eq, target);
    }

    // Port of erts/emulator/beam/jit/arm/instr_select.cpp:386-443 (emit_binsearch_nodes),
    // OTP-29.1.1.
    fn tier2_binsearch_nodes(
        &mut self,
        comparand: Gpr,
        left: usize,
        right: usize,
        fail: Label,
        cases: &[(u64, Label)],
    ) {
        let remaining = right - left + 1;
        if remaining <= 10 {
            self.tier2_linear_search(comparand, fail, &cases[left..=right]);
            return;
        }
        // Flush the veneers before emitting another subtree's branches.
        self.check_pending_stubs();
        let mid = (left + right) >> 1;
        let (mid_val, mid_target) = cases[mid];
        self.cmp_signed(comparand, mid_val as i64);
        self.code.b_cond(Cond::Eq, mid_target);
        // More than ten values: the pivot always has a left subtree.
        debug_assert_ne!(left, mid);
        let right_tree = self.code.new_label();
        self.code.b_cond(Cond::Cs, right_tree);
        self.tier2_binsearch_nodes(comparand, left, mid - 1, fail, cases);
        self.code.bind(right_tree);
        self.tier2_binsearch_nodes(comparand, mid + 1, right, fail, cases);
    }
}
