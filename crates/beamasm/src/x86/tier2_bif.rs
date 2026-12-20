//! Beyond erts: x86-64 tier-2 emitters for guard BIFs and `element/2`.
//!
//! A region calls a BIF as `emit_i_bif` does: the arguments in a vector, the BIF's function
//! pointer in `ARG4`, and the shared fragment `i_bif_guard_shared`, which runs the BIF body with
//! `I = NULL` and returns a non-value instead of raising. A guard BIF (`i_bif*` with a fail
//! label) jumps to its fail label on the non-value; a body BIF (no fail label) jumps to the exit
//! to its re-execution point, where the baseline `i_bif*` calls the BIF again and raises with its
//! own PC, frame and `error_info` (`i_bif_body_shared`). Guard BIFs allocate only in heap
//! fragments (`erl_bif_guard.c`, `HeapFragOnlyAlloc`), never at `HTOP`, so the region's
//! uncommitted heap is untouched by the call.
//!
//! `element/2` is `emit_bif_element` inline: the tests the operand facts do not prove, then
//! the load; a failing test goes where the BIF's non-value goes.
// Port of erts/emulator/beam/jit/x86/instr_bif.cpp (emit_setup_guard_bif, emit_i_bif,
// emit_i_bif_guard_shared) and instr_guard_bifs.cpp (emit_bif_element), OTP-29.1.1.

use super::beam_asm::register::{ARG1, ARG2, ARG4, RET, TMP1};
use super::beam_asm::{Distance, TAG_PRIMARY_BOXED, emit_boxed_val, tmp_mem_q};
use super::beam_asm_global::GlobalLabels;
use super::beam_asm_module::BeamModuleAssembler;
use super::tier2_core::{
    Tier2Clobber, Tier2EmitStats, Tier2Fact, Tier2Home, Tier2Loc, Tier2Operand,
};
use crate::common::types::type_id;
use arinsal_x64::buf::Label;
use arinsal_x64::enc::{CondCode, Mem, qword_ptr};

/// `_TAG_IMMED1_SIZE`.
const TAG_IMMED1_SIZE: i64 = 4;
/// `_TAG_HEADER_MASK`.
const TAG_HEADER_MASK: i64 = 0x3f;
/// `_HEADER_ARITY_OFFS`.
const HEADER_ARITY_OFFS: i64 = 6;

/// The first slot when every argument is in its register slot and each slot follows the
/// previous one in memory (`ArgVal::memory_relation(prev, curr) == consecutive`).
fn contiguous_homes(args: &[Tier2Operand]) -> Option<Tier2Home> {
    let Tier2Operand::Home(first) = args[0] else {
        return None;
    };
    let follows = |prev: Tier2Home, curr: Tier2Home| match (prev, curr) {
        (Tier2Home::X(a), Tier2Home::X(b)) | (Tier2Home::Y(a), Tier2Home::Y(b)) => b == a + 1,
        _ => false,
    };
    args.windows(2)
        .all(|w| matches!(w, [Tier2Operand::Home(a), Tier2Operand::Home(b)] if follows(*a, *b)))
        .then_some(first)
}

/// The value registers [`BeamModuleAssembler::emit_tier2_element`] writes: the position in
/// `ARG1`, the tuple in `ARG2` when it is not in a register, the header and the element in
/// `RET`.
pub const TIER2_ELEMENT_CLOBBER: Tier2Clobber = Tier2Clobber::SCRATCH;

impl BeamModuleAssembler {
    /// `i_bif1`/`i_bif2`/`i_bif3` and `nofail_bif1/2`: calls `bif_fn` on `args` through
    /// `i_bif_guard_shared`; a non-value jumps to `fail`, else the result goes to `dst`.
    /// Returns the argument words it stored.
    pub fn emit_tier2_guard_bif(
        &mut self,
        dst: Tier2Loc,
        args: &[Tier2Operand],
        bif_fn: u64,
        fail: Label,
    ) -> usize {
        debug_assert!(!args.is_empty() && args.len() <= 3);
        // `emit_setup_guard_bif`: arguments already in consecutive register slots are passed
        // where they are, others are copied into the scratch words.
        let stored = match contiguous_homes(args) {
            Some(first) => {
                self.asm.emit(|e| e.lea(ARG2, first.mem(8)));
                0
            }
            None => {
                for (index, &arg) in args.iter().enumerate() {
                    self.tier2_store_mem(tmp_mem_q(2 + index as u32), arg);
                }
                self.asm.emit(|e| e.lea(ARG2, tmp_mem_q(2)));
                args.len()
            }
        };
        self.asm.mov_imm(ARG4, bif_fn);
        self.tier2_fragment_call(GlobalLabels::IBifGuardShared);
        self.asm.jcc(CondCode::E, fail);
        self.tier2_store(dst, RET);
        stored
    }

    /// `bif_element`: `dst := element(pos, tuple)`, jumping to `fail` where `element/2` fails
    /// (a position that is no small in `1..=arity`, or no tuple). The facts omit the tests
    /// they prove, as `emit_bif_element` does with the loader's types.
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
        self.tier2_load_reg(ARG1, pos);
        let t = self.tier2_read_reg(tuple, ARG2);
        if pf.always_small() {
            stats.subchecks_omitted += 1;
        } else {
            // A small has primary tag 3 and immediate tag 0xF: `pos & 0xF == 0xF`.
            self.asm.emit(|e| e.mov_rr(RET, ARG1));
            self.asm.emit(|e| e.and_ri(RET, 0xF));
            self.asm.emit(|e| e.cmp_ri(RET, 0xF));
            self.asm.jcc(CondCode::NE, fail);
        }
        let arity = tf
            .exact_tuple_arity
            .filter(|_| tf.exact_type(type_id::TUPLE));
        if arity.is_some() {
            stats.subchecks_omitted += 1;
        } else {
            self.tier2_is_boxed(fail, tf, t, Distance::Long, stats);
        }
        let boxed = self.asm.emit_ptr_val(t, t);
        self.asm.emit(|e| e.sar_ri(ARG1, TAG_IMMED1_SIZE));
        let (min, max) = (pf.min.unwrap_or(i64::MIN), pf.max.unwrap_or(i64::MAX));
        match arity {
            Some(n) if 1 <= min && max <= i64::from(n) => stats.subchecks_omitted += 1,
            Some(n) => {
                // `pos - 1 < arity` unsigned: one compare for both bounds.
                self.asm.emit(|e| e.lea(RET, qword_ptr(ARG1, -1)));
                self.asm.emit(|e| e.cmp_ri(RET, i64::from(n)));
                self.asm.jcc(CondCode::AE, fail);
            }
            None => {
                // The header must be a tuple's (`arityval`) and hold `pos`.
                self.asm
                    .emit(|e| e.mov_rm(RET, emit_boxed_val(boxed, 0, 8)));
                self.asm.emit(|e| e.test_ri(RET.r8(), TAG_HEADER_MASK));
                self.asm.jcc(CondCode::NE, fail);
                self.asm.emit(|e| e.shr_ri(RET, HEADER_ARITY_OFFS));
                self.asm.emit(|e| e.lea(TMP1, qword_ptr(ARG1, -1)));
                self.asm.emit(|e| e.cmp_rr(TMP1, RET));
                self.asm.jcc(CondCode::AE, fail);
            }
        }
        // Element `pos` is the word `pos` past the header.
        let element = Mem::base_index(boxed, ARG1, 3, -(TAG_PRIMARY_BOXED as i32), 8);
        self.asm.emit(|e| e.mov_rm(RET, element));
        self.tier2_store(dst, RET);
    }
}
