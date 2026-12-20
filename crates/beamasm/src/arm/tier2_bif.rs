//! Beyond erts: AArch64 tier-2 emitters for guard BIFs and `element/2`, the arm side of
//! `x86/tier2_bif.rs`.
//!
//! A region calls a BIF as `emit_i_bif` does: the arguments in the X register array, the
//! BIF's function pointer in `ARG4`, and the shared fragment `i_bif_guard_shared`, which runs
//! the BIF body with `I = NULL` and returns a non-value instead of raising. A guard BIF (`i_bif*`
//! with a fail label) branches to its fail label on the non-value; a body BIF (no fail label)
//! branches to the exit to its re-execution point, where the baseline `i_bif*` calls the BIF
//! again and raises with its own PC, frame and `error_info` (`i_bif_body_shared`). Guard BIFs
//! allocate only in heap fragments (`erl_bif_guard.c`, `HeapFragOnlyAlloc`), never at `HTOP`,
//! so the region's uncommitted heap is untouched by the call.
//!
//! On arm64 X0..X5 live in machine registers, so the array words the arguments go to
//! (`getXRef(0)`..`getXRef(2)`) hold no BEAM state: every argument is stored there, as
//! `emit_i_bif1`..`emit_i_bif3` store theirs.
//!
//! `element/2` is `emit_bif_element` inline: the tests the operand facts do not prove, then
//! the load; a failing test goes where the BIF's non-value goes.
// Anchors: erts/emulator/beam/jit/arm/instr_bif.cpp (emit_i_bif1, emit_i_bif2, emit_i_bif3,
// emit_i_bif, emit_i_bif_guard_shared) and instr_guard_bifs.cpp (emit_bif_element), OTP-29.1.1.

use arinsal_a64::enc::{Cond, Gpr};

use super::beam_asm::{SCHEDULER_REGS, TMP1, TMP2, x_ref};
use super::beam_asm_global::GlobalLabels;
use super::module::BeamModuleAssembler;
use super::tier2_core::{
    ARG1, ARG2, HEADER_ARITY_OFFS, HomeLoc, Label, TAG_HEADER_MASK, TAG_IMMED1_MASK,
    TAG_IMMED1_SIZE, TAG_IMMED1_SMALL, TAG_PRIMARY_BOXED, Tier2Clobber, Tier2EmitStats, Tier2Fact,
    Tier2Loc, Tier2Operand,
};
use crate::common::types::type_id;

/// `ARG4`: the BIF's function pointer for `i_bif_guard_shared`.
const ARG4: Gpr = Gpr::x(3);

/// The value registers [`BeamModuleAssembler::emit_tier2_element`] writes: the position in
/// `ARG1`, the tuple in `ARG2` when it is not in a register; the header, the element's base
/// and the element go through `TMP1` and `TMP2`.
pub const TIER2_ELEMENT_CLOBBER: Tier2Clobber = Tier2Clobber::SCRATCH;

impl BeamModuleAssembler {
    /// `i_bif1`/`i_bif2`/`i_bif3` and `nofail_bif1/2`: calls `bif_fn` on `args` through
    /// `i_bif_guard_shared`; a non-value branches to `fail`, else the result goes to `dst`.
    /// Returns the argument words it stored.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp (emit_i_bif1, emit_i_bif2,
    // emit_i_bif3, emit_i_bif), OTP-29.1.1.
    pub fn emit_tier2_guard_bif(
        &mut self,
        dst: Tier2Loc,
        args: &[Tier2Operand],
        bif_fn: u64,
        fail: Label,
    ) -> usize {
        debug_assert!(!args.is_empty() && args.len() <= 3);
        // `emit_i_bif2`/`emit_i_bif3`: the first two as a pair, then the third.
        if let [a, b, ..] = *args {
            let a = self.tier2_read_reg(a, TMP1);
            let b = self.tier2_read_reg(b, TMP2);
            self.code
                .emit(|e| e.stp(a, b, SCHEDULER_REGS, x_ref(0) as i16));
        } else {
            self.tier2_store_word(SCHEDULER_REGS, x_ref(0), args[0], TMP1);
        }
        if let [_, _, c] = *args {
            self.tier2_store_word(SCHEDULER_REGS, x_ref(2), c, TMP1);
        }
        self.code.emit(|e| e.mov_const(ARG4, bif_fn));
        self.tier2_fragment_call(GlobalLabels::IBifGuardShared);
        self.code.cbz(ARG1, fail);
        self.tier2_store(dst, ARG1);
        args.len()
    }

    /// `bif_element`: `dst := element(pos, tuple)`, branching to `fail` where `element/2`
    /// fails (a position that is no small in `1..=arity`, or no tuple). The facts omit the
    /// tests they prove, as `emit_bif_element` does with the loader's types.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp (emit_bif_element), OTP-29.1.1.
    pub fn emit_tier2_element(
        &mut self,
        dst: Tier2Loc,
        pos: (Tier2Operand, Tier2Fact),
        tuple: (Tier2Operand, Tier2Fact),
        fail: Label,
        stats: &mut Tier2EmitStats,
    ) {
        let (pos, pf) = pos;
        let (tuple, tf) = tuple;
        let p = self.tier2_read_reg(pos, ARG1);
        let t = self.tier2_read_reg(tuple, ARG2);
        if pf.always_small() {
            stats.subchecks_omitted += 1;
        } else {
            self.code.emit(|e| {
                e.and_imm(TMP1, p, TAG_IMMED1_MASK)?;
                e.cmp_imm(TMP1, TAG_IMMED1_SMALL as u16, false)
            });
            self.code.b_cond(Cond::Ne, fail);
        }
        let arity = tf
            .exact_tuple_arity
            .filter(|_| tf.exact_type(type_id::TUPLE));
        if arity.is_some() {
            stats.subchecks_omitted += 1;
        } else {
            self.tier2_is_boxed(fail, tf, t, stats);
        }
        // ARG1 := pos - 1, TMP2 := the address of element 1 (the word past the header), so
        // `pos - 1 < arity` unsigned is one compare for both bounds and indexes the element.
        self.code.emit(|e| {
            e.asr_imm(ARG1, p, TAG_IMMED1_SIZE as u8)?;
            e.sub_imm(ARG1, ARG1, 1, false)?;
            e.add_imm(TMP2, t, (8 - TAG_PRIMARY_BOXED) as u16, false)
        });
        let (min, max) = (pf.min.unwrap_or(i64::MIN), pf.max.unwrap_or(i64::MAX));
        match arity {
            Some(n) if 1 <= min && max <= i64::from(n) => stats.subchecks_omitted += 1,
            Some(n) => {
                self.cmp_signed(ARG1, i64::from(n));
                self.code.b_cond(Cond::Cs, fail);
            }
            None => {
                // The header must be a tuple's (`arityval`) and hold `pos`.
                self.code.emit(|e| {
                    e.ldur(TMP1, TMP2, -8)?;
                    e.tst_imm(TMP1, TAG_HEADER_MASK)
                });
                self.code.b_cond(Cond::Ne, fail);
                self.code.emit(|e| {
                    e.lsr_imm(TMP1, TMP1, HEADER_ARITY_OFFS as u8)?;
                    e.cmp_reg(ARG1, TMP1, arinsal_a64::enc::Shift::Lsl, 0)
                });
                self.code.b_cond(Cond::Cs, fail);
            }
        }
        let r = match dst {
            Tier2Loc::Reg(r) => r,
            Tier2Loc::Home(h) => match h.loc() {
                HomeLoc::Reg(r) => r,
                HomeLoc::Mem(..) => TMP1,
            },
        };
        self.code.emit(|e| e.ldr_regoff(r, TMP2, ARG1, 3));
        self.tier2_store(dst, r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::tier2::Tier2Home;
    use arinsal_a64::enc::Emitter;

    fn words(f: impl FnOnce(&mut BeamModuleAssembler)) -> Vec<u32> {
        let mut ba = BeamModuleAssembler::blank();
        let start = ba.tier2_offset() / 4;
        f(&mut ba);
        let end = ba.tier2_offset() / 4;
        ba.code.finish().expect("finish tier-2 code")[start..end].to_vec()
    }

    fn expect(
        f: impl FnOnce(&mut Emitter) -> Result<(), arinsal_a64::enc::EncodeError>,
    ) -> Vec<u32> {
        let mut e = Emitter::new();
        f(&mut e).expect("encode expectation");
        e.words
    }

    #[test]
    fn element_of_a_known_tuple_tests_the_position_once() {
        let tuple = Tier2Fact {
            union_bits: type_id::TUPLE,
            min: None,
            max: None,
            exact_tuple_arity: Some(3),
        };
        let pos = Tier2Fact::small(0);
        let mut stats = Tier2EmitStats::default();
        let got = words(|ba| {
            let fail = ba.tier2_new_label();
            ba.emit_tier2_element(
                Tier2Loc::Reg(Gpr::x(10)),
                (
                    Tier2Operand::Reg(Gpr::x(11)),
                    Tier2Fact { min: None, ..pos },
                ),
                (Tier2Operand::Reg(Gpr::x(12)), tuple),
                fail,
                &mut stats,
            );
            ba.tier2_bind(fail);
        });
        // A small of unknown range: the small test is omitted only for a known range; the
        // range test is `pos - 1 < 3` unsigned.
        let mut want = expect(|e| {
            e.and_imm(TMP1, Gpr::x(11), 0xf)?;
            e.cmp_imm(TMP1, 0xf, false)
        });
        want.push(0); // b.ne fail
        want.extend(expect(|e| {
            e.asr_imm(ARG1, Gpr::x(11), 4)?;
            e.sub_imm(ARG1, ARG1, 1, false)?;
            e.add_imm(TMP2, Gpr::x(12), 6, false)?;
            e.cmp_imm(ARG1, 3, false)
        }));
        want.push(0); // b.hs fail
        want.extend(expect(|e| e.ldr_regoff(Gpr::x(10), TMP2, ARG1, 3)));
        assert_eq!(got.len(), want.len());
        for (i, (g, w)) in got.iter().zip(&want).enumerate() {
            if *w == 0 {
                // Conditional branches: `b.<cond> fail` (0x54 opcode) with ne / hs.
                assert_eq!(g >> 24, 0x54, "word {i} is a b.cond");
                assert_eq!(g & 0xf, if i == 2 { 1 } else { 2 }, "word {i} condition");
            } else {
                assert_eq!(g, w, "word {i}");
            }
        }
    }

    #[test]
    fn element_reads_an_unknown_header_and_compares_unsigned() {
        let mut stats = Tier2EmitStats::default();
        let got = words(|ba| {
            let fail = ba.tier2_new_label();
            ba.emit_tier2_element(
                Tier2Loc::Home(Tier2Home::X(7)),
                (Tier2Operand::Reg(Gpr::x(11)), Tier2Fact::small(2)),
                (Tier2Operand::Home(Tier2Home::X(0)), Tier2Fact::ANY),
                fail,
                &mut stats,
            );
            ba.tier2_bind(fail);
        });
        // Always small: no small test. Not a known tuple: the boxed test on X0 (x25), then
        // the header word before element 1.
        assert_eq!(stats.subchecks_omitted, 1);
        assert_eq!(got[0] >> 24, 0x37, "tbnz x25, #0");
        assert_eq!(
            got[1..4],
            expect(|e| {
                e.asr_imm(ARG1, Gpr::x(11), 4)?;
                e.sub_imm(ARG1, ARG1, 1, false)?;
                e.add_imm(TMP2, Gpr::x(25), 6, false)
            })[..]
        );
        assert_eq!(
            got[4..6],
            expect(|e| {
                e.ldur(TMP1, TMP2, -8)?;
                e.tst_imm(TMP1, 0x3f)
            })[..]
        );
        assert_eq!(
            got[7..9],
            expect(|e| {
                e.lsr_imm(TMP1, TMP1, 6)?;
                e.cmp_reg(ARG1, TMP1, arinsal_a64::enc::Shift::Lsl, 0)
            })[..]
        );
        assert_eq!(
            got[10..],
            expect(|e| {
                e.ldr_regoff(TMP1, TMP2, ARG1, 3)?;
                e.str_uoff(TMP1, SCHEDULER_REGS, x_ref(7))
            })[..]
        );
    }
}
