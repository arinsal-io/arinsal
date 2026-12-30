//! Beyond erts: x86-64 core emitters for tier-2 SSA IR.
//!
//! Emits x86-64 directly from lowered IR operations without touching baseline `RegisterCache`:
//! moves and parallel phi/argument/exit copies (cycle-safe via `TMP1`), reduction checks, all 29
//! `TestOp` type tests and term comparisons with `Tier2Fact`-driven sub-check omission,
//! `select_val` (linear/two-way/binary search), `select_tuple_arity`, `jump_on_val` jump tables,
//! `ReexecPoint` exit stubs (reusing `tier2_exit`), returns, and direct tail calls.
// Anchors: erts/emulator/beam/jit/x86/instr_common.cpp (emit_is_*, emit_is_eq_exact,
// emit_is_lt, emit_is_ge, emit_is_int_in_range, emit_is_int_ge),
// erts/emulator/beam/jit/x86/instr_select.cpp (emit_i_select_tuple_arity,
// emit_i_select_val_lins, emit_i_select_val_bins, emit_i_jump_on_val),
// V8 src/maglev/maglev-code-generator.cc (deopt exits per eager-deopt point), OTP-29.1.1.

pub use arinsal_x64::buf::Label;
use arinsal_x64::enc::{self, CondCode, Gp, Mem};

use super::beam_asm::register::{
    ARG1, ARG1D, ARG2, ARG2D, ARG3, C_P, FCALLS, RET, RETB, RETD, TMP1,
};
use super::beam_asm::{
    Distance, TAG_PRIMARY_LIST, TAG_PRIMARY_MASK, Update, emit_boxed_val, get_arg_ref, tmp_mem_q,
};

mod arith;
mod cmp;
mod data;
mod select;
pub use crate::common::tier2::*;
pub use arith::{TIER2_MUL_ADD_CLOBBER, tier2_int_arith_clobber};
pub use cmp::tier2_min_max_clobber;
#[cfg(test)]
mod tests;
use super::beam_asm_module::BeamModuleAssembler;
use super::rt::{addr, erl_is_function};
use crate::common::args::{ArgExport, ArgLabel, ArgVal};
use crate::common::types::type_id;

/// The machine register a [`Tier2Operand::Reg`] or [`Tier2Loc::Reg`] names.
pub type Tier2Reg = Gp;

const NIL: i64 = 0x3b;
pub(super) const TAG_IMMED1_MASK: i64 = 0x0f;
pub(super) const TAG_IMMED1_SMALL: i64 = 0x0f;
const TAG_IMMED1_PID: i64 = 0x03;
const TAG_IMMED1_PORT: i64 = 0x07;
pub(super) const TAG_IMMED1_SIZE: i64 = 4;
const TAG_IMMED2_MASK: i64 = 0x3f;
const TAG_IMMED2_ATOM: i64 = 0x0b;
pub(super) const TAG_HEADER_MASK: i64 = 0x3f;
pub(super) const TAG_HEADER_POS_BIG: i64 = 0x08;
pub(super) const TAG_HEADER_NEG_BIG: i64 = 0x0c;
const TAG_HEADER_REF: i64 = 0x10;
const TAG_HEADER_FLOAT: i64 = 0x58;
const TAG_HEADER_EXTERNAL_PID: i64 = 0x30;
const TAG_HEADER_EXTERNAL_PORT: i64 = 0x34;
const TAG_HEADER_EXTERNAL_REF: i64 = 0x38;
const TAG_HEADER_HEAP_BITS: i64 = 0x20;
const TAG_HEADER_MAP: i64 = 0x2c;
const BITSTRING_TAG_MASK: i64 = 0x3b;
const BIG_TAG_MASK: i64 = 0x3b;
const FUN_SUBTAG: i64 = 0x14;
const AM_FALSE: i64 = 0x0b;
const AM_TRUE: i64 = 0x4b;
const HEADER_SUB_BITS: i64 = 0x124;
const HEADER_ARITY_OFFS: u32 = 6;
const FUN_HEADER_ARITY_OFFS: i64 = (HEADER_ARITY_OFFS as i64) + 2;

impl Tier2Home {
    #[inline]
    pub(super) fn mem(self, size: u8) -> Mem {
        get_arg_ref(self.to_arg_val(), size)
    }
}

/// The general registers a region may keep SSA values in between operations.
///
/// BeamAsm pins `registers` (rbx), `E` (rsp), `E_saved`/`frame_pointer` (rbp), `active_code_ix`
/// (r12), `c_p` (r13), `FCALLS` (r14) and `HTOP` (r15) (`beam_asm.hpp` x86 `BeamAssembler`), so
/// they are never allocated. `TMP1` (r10) is the one scratch every tier-2 emitter, parallel move
/// and exit stub may write at any time (V8's `kScratchRegister`); every other caller-saved
/// register holds values. An emitter declares the ones it writes ([`Tier2Clobber`]) and the
/// allocator keeps values everywhere else. Ordered by preference: the registers fewer
/// operations write come first (`RET`, `ARG1`, `ARG2` are the scratch of the emitters that
/// declare [`Tier2Clobber::SCRATCH`]).
pub const TIER2_VALUE_REGS: [Gp; 8] = [
    enc::R8,
    enc::R9,
    enc::R11,
    enc::RCX,
    enc::RDX,
    enc::RSI,
    enc::RDI,
    enc::RAX,
];

/// Which of [`TIER2_VALUE_REGS`] an operation's emitter overwrites (V8 Maglev
/// `RegisterSnapshot` / Go `regInfo.clobbers`): values that must survive the operation, or that
/// its exit reads, cannot stay there, and its result is not placed there. A set over the
/// indices of [`TIER2_VALUE_REGS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tier2Clobber(u16);

impl Tier2Clobber {
    /// The emitter writes none of them (only `TMP1` and vector scratch).
    pub const NONE: Self = Self(0);
    /// The emitter's own scratch: `RET`, `ARG1` and `ARG2`.
    pub const SCRATCH: Self = Self(1 << 5 | 1 << 6 | 1 << 7);
    /// [`Self::SCRATCH`] and rcx, rdx: shift counts, `idiv`, the `mul_add` addend.
    pub const COUNT_DIVIDE: Self = Self(Self::SCRATCH.0 | 1 << 3 | 1 << 4);
    /// A runtime or fragment call: every caller-saved register.
    pub const ALL: Self = Self((1 << TIER2_VALUE_REGS.len()) - 1);

    /// Whether the operation overwrites `reg`.
    #[inline]
    pub fn clobbers(self, reg: Gp) -> bool {
        TIER2_VALUE_REGS
            .iter()
            .position(|&r| r == reg)
            .is_some_and(|k| self.0 & (1 << k) != 0)
    }

    /// Both sets.
    #[inline]
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether every value register is written (a call).
    #[inline]
    pub const fn is_all(self) -> bool {
        self.0 == Self::ALL.0
    }
}

/// The constant arity `is_function2` tests against, when its operand or facts fix it.
fn is_function2_const_arity(arity_op: Tier2Operand, arity_fact: Tier2Fact) -> Option<i64> {
    match arity_op {
        Tier2Operand::Immed(w) if (w as i64) & TAG_IMMED1_MASK == TAG_IMMED1_SMALL => {
            Some((w as i64) >> TAG_IMMED1_SIZE)
        }
        _ if arity_fact.always_small() && arity_fact.min == arity_fact.max => arity_fact.min,
        _ => None,
    }
}

/// The value registers [`BeamModuleAssembler::emit_tier2_test`] writes for `test` on `args`: a
/// variable-arity `is_function2` calls out of line and writes every caller-saved register (the
/// comparisons spill them to their homes on their slow path instead); the tag tests and word
/// comparisons write none; every other test writes the emitter scratch.
pub fn tier2_test_clobber(test: Tier2Test, args: &[(Tier2Operand, Tier2Fact)]) -> Tier2Clobber {
    match test {
        Tier2Test::IsEqExact
        | Tier2Test::IsNeExact
        | Tier2Test::IsEq
        | Tier2Test::IsNe
        | Tier2Test::IsLt
        | Tier2Test::IsGe => cmp::compare_clobber(test, args),
        Tier2Test::IsFunction2 => match is_function2_const_arity(args[1].0, args[1].1) {
            Some(_) => Tier2Clobber::SCRATCH,
            None => Tier2Clobber::ALL,
        },
        // The tag tests that read their operand in place or through `TMP1`.
        Tier2Test::IsSmall
        | Tier2Test::IsNil
        | Tier2Test::IsNonemptyList
        | Tier2Test::IsList
        | Tier2Test::IsAtom
        | Tier2Test::IsBoolean => Tier2Clobber::NONE,
        _ => Tier2Clobber::SCRATCH,
    }
}

#[inline]
pub(super) fn fits_i32(value: i64) -> bool {
    value as i32 as i64 == value
}

impl BeamModuleAssembler {
    /// A new label of the code being emitted.
    #[inline]
    pub fn tier2_new_label(&mut self) -> Label {
        self.asm.new_label()
    }

    /// Binds `label` at the current offset.
    #[inline]
    pub fn tier2_bind(&mut self, label: Label) {
        self.asm.bind(label);
    }

    /// An unconditional jump to `label`.
    #[inline]
    pub fn tier2_jump(&mut self, label: Label) {
        self.asm.jmp(label);
    }

    /// The offset of the next instruction in the text section.
    #[inline]
    pub fn tier2_offset(&self) -> usize {
        self.asm.get_offset()
    }

    /// Before each region instruction: x86-64 branches reach the whole region (`rel32`), so
    /// there are no veneers to flush (the AArch64 backend flushes them here).
    #[inline]
    pub fn tier2_check_pending_stubs(&mut self) {}

    pub(super) fn tier2_load_reg(&mut self, dst: Gp, src: Tier2Operand) {
        match src {
            Tier2Operand::Home(h) => {
                self.asm.emit(|e| e.mov_rm(dst, h.mem(8)));
            }
            Tier2Operand::Reg(r) => {
                if r != dst {
                    self.asm.emit(|e| e.mov_rr(dst, r));
                }
            }
            Tier2Operand::Immed(w) | Tier2Operand::Word(w) => {
                self.asm.mov_imm(dst, w);
            }
            Tier2Operand::Literal(idx) => {
                let patches = self.literals.entry(idx).or_default();
                Self::make_move_patch(&mut self.asm, dst, patches, 0);
            }
        }
    }

    /// The register holding `src` for a read-only use: its allocated register, or `scratch`
    /// loaded with it.
    pub(super) fn tier2_read_reg(&mut self, src: Tier2Operand, scratch: Gp) -> Gp {
        match src {
            Tier2Operand::Reg(r) => r,
            _ => {
                self.tier2_load_reg(scratch, src);
                scratch
            }
        }
    }

    /// Writes `src` to the value location `dst`.
    pub(super) fn tier2_store(&mut self, dst: Tier2Loc, src: Gp) {
        match dst {
            Tier2Loc::Home(h) => self.asm.emit(|e| e.mov_mr(h.mem(8), src)),
            Tier2Loc::Reg(r) => {
                if r != src {
                    self.asm.emit(|e| e.mov_rr(r, src));
                }
            }
        }
    }

    pub(super) fn tier2_cmp_reg_imm(&mut self, reg: Gp, imm: u64, scratch: Gp) {
        let signed = imm as i64;
        if fits_i32(signed) {
            self.asm.emit(|e| e.cmp_ri(reg, signed));
        } else {
            self.asm.mov_imm(scratch, imm);
            self.asm.emit(|e| e.cmp_rr(reg, scratch));
        }
    }

    pub(super) fn tier2_sub_reg_imm(&mut self, reg: Gp, imm: u64, scratch: Gp) {
        let signed = imm as i64;
        if fits_i32(signed) {
            self.asm.emit(|e| e.sub_ri(reg, signed));
        } else {
            self.asm.mov_imm(scratch, imm);
            self.asm.emit(|e| e.sub_rr(reg, scratch));
        }
    }

    pub(super) fn tier2_is_boxed(
        &mut self,
        fail: Label,
        fact: Tier2Fact,
        reg: Gp,
        dist: Distance,
        stats: &mut Tier2EmitStats,
    ) {
        if fact.always_boxed() {
            stats.subchecks_omitted += 1;
            return;
        }
        self.asm.emit_is_boxed(fail, reg, dist);
    }

    /// Emits a single move from `src` into the location `dst` (no-op on self-move).
    pub fn emit_tier2_move(&mut self, dst: Tier2Loc, src: Tier2Operand) {
        if Tier2Loc::of_operand(src) == Some(dst) {
            return;
        }
        match (dst, src) {
            (Tier2Loc::Reg(d), _) => self.tier2_load_reg(d, src),
            (Tier2Loc::Home(h), Tier2Operand::Reg(s)) => self.asm.emit(|e| e.mov_mr(h.mem(8), s)),
            (Tier2Loc::Home(h), Tier2Operand::Immed(w) | Tier2Operand::Word(w))
                if fits_i32(w as i64) =>
            {
                self.asm.emit(|e| e.mov_mi(h.mem(8), w as i64));
            }
            (Tier2Loc::Home(h), _) => {
                self.tier2_load_reg(TMP1, src);
                self.asm.emit(|e| e.mov_mr(h.mem(8), TMP1));
            }
        }
    }

    /// Emits a cycle-safe parallel assignment `dst_i := src_i` (all `dst_i` distinct) over BEAM
    /// register slots and value registers. Writes only `TMP1` (the copy scratch, and the
    /// saved first destination of a register cycle) and `TMP_MEM1q` (the saved first
    /// destination of a cycle that copies a slot to a slot, which needs `TMP1` for the copy),
    /// so every value register may hold a move's source.
    // Anchor: V8 `maglev-code-generator.cc` (ParallelMoveResolver).
    pub fn emit_tier2_parallel_moves(&mut self, moves: &[(Tier2Loc, Tier2Operand)]) {
        let mut loc_moves: Vec<(Tier2Loc, Tier2Loc)> = Vec::new();
        let mut const_moves: Vec<(Tier2Loc, Tier2Operand)> = Vec::new();
        for &(dst, src) in moves {
            match Tier2Loc::of_operand(src) {
                Some(s) if s == dst => {}
                Some(s) => loc_moves.push((dst, s)),
                None => const_moves.push((dst, src)),
            }
        }

        while !loc_moves.is_empty() {
            if let Some(pos) = loc_moves
                .iter()
                .position(|&(dst, _)| !loc_moves.iter().any(|&(_, src)| src == dst))
            {
                let (dst, src) = loc_moves.swap_remove(pos);
                self.emit_tier2_move(dst, src.operand());
                continue;
            }
            // All remaining moves lie on cycles: save the first destination and peel.
            let (cycle_start, first_src) = loc_moves.swap_remove(0);
            // The cycle in order: each move frees the destination of the next.
            let mut cycle = vec![(cycle_start, first_src)];
            let mut freed = first_src;
            while freed != cycle_start {
                let pos = loc_moves
                    .iter()
                    .position(|&(dst, _)| dst == freed)
                    .expect("parallel move cycle closed");
                let (dst, src) = loc_moves.swap_remove(pos);
                cycle.push((dst, src));
                freed = src;
            }
            let slot_to_slot = cycle
                .iter()
                .any(|&(d, s)| matches!((d, s), (Tier2Loc::Home(_), Tier2Loc::Home(_))));
            let saved = tmp_mem_q(0);
            self.tier2_load_reg(TMP1, cycle_start.operand());
            if slot_to_slot {
                self.asm.emit(|e| e.mov_mr(saved, TMP1));
            }
            let (last_dst, _) = cycle.pop().expect("cycle has a closing move");
            for (dst, src) in cycle {
                self.emit_tier2_move(dst, src.operand());
            }
            if slot_to_slot {
                self.asm.emit(|e| e.mov_rm(TMP1, saved));
            }
            self.tier2_store(last_dst, TMP1);
        }

        for (dst, src) in const_moves {
            self.emit_tier2_move(dst, src);
        }
    }

    /// Emits `CheckYield { cost, reexec }`: subtracts `cost` from `FCALLS` and jumps to `fail`
    /// when `FCALLS <= 0`.
    // Anchor: erts/emulator/beam/jit/x86/instr_common.cpp:3217-3252 (emit_i_test_yield), OTP-29.1.1.
    pub fn emit_tier2_check_yield(&mut self, cost: u32, fail: Label) {
        if cost == 1 {
            self.asm.emit(|e| e.dec_r(FCALLS));
        } else if cost > 1 {
            self.asm.emit(|e| e.sub_ri(FCALLS, i64::from(cost)));
        }
        if cost > 0 {
            self.asm.jcc(CondCode::LE, fail);
        }
    }

    /// Emits `Return(val)`: moves `val` into `X0` and executes baseline `emit_return`.
    pub fn emit_tier2_return(&mut self, val: Tier2Operand) {
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), val);
        self.emit_return();
    }

    /// Emits `TailCallLocal`: places `args` in `X0..` via parallel moves and tail-calls `target`
    /// (with `elided`, on the erts frames a loop that builds a list elided).
    pub fn emit_tier2_tail_call_local(
        &mut self,
        target: ArgLabel,
        args: &[Tier2Operand],
        elided: Option<Tier2ElidedFrames>,
    ) {
        let moves: Vec<(Tier2Loc, Tier2Operand)> = args
            .iter()
            .enumerate()
            .map(|(i, &op)| (Tier2Loc::Home(Tier2Home::X(i as u32)), op))
            .collect();
        self.emit_tier2_parallel_moves(&moves);
        // erts' callee returns through the frames of the body self calls: the loop that elided them
        // rebuilds them first.
        if let Some(frames) = elided {
            self.emit_tier2_rebuild_elided_frames(frames);
        }
        self.emit_i_call_only(target);
    }

    /// Emits `TailCallExt`: places `args` in `X0..` via parallel moves and tail-calls `export`.
    pub fn emit_tier2_tail_call_ext(
        &mut self,
        export: ArgExport,
        args: &[Tier2Operand],
        elided: Option<Tier2ElidedFrames>,
    ) {
        let moves: Vec<(Tier2Loc, Tier2Operand)> = args
            .iter()
            .enumerate()
            .map(|(i, &op)| (Tier2Loc::Home(Tier2Home::X(i as u32)), op))
            .collect();
        self.emit_tier2_parallel_moves(&moves);
        // erts' callee returns through the frames of the body self calls: the loop that elided them
        // rebuilds them first.
        if let Some(frames) = elided {
            self.emit_tier2_rebuild_elided_frames(frames);
        }
        self.emit_i_call_ext_only(export);
    }

    /// Jumps to `fail` unless the export `export` resolves, in the process's code index, to
    /// `entry`: what `i_call_ext_only` would jump to (`emit_setup_dispatchable_call`) is this
    /// function's own entry, so the tail call is the self loop's back edge. A traced export, a
    /// reloaded module or `save_calls` (`active_code_ix` = `ERTS_SAVE_CALLS_CODE_IX`) fails it, and
    /// the region makes the call as `i_call_ext_only` does.
    // Port of erts/emulator/beam/jit/x86/instr_call.cpp (emit_i_call_ext_only), OTP-29.1.1:
    // the same address load, compared instead of jumped to.
    pub fn emit_tier2_self_export_test(&mut self, export: u32, entry: usize, fail: Label) {
        self.mov_arg_to_reg(RET, ArgVal::export(export).r#as::<ArgExport>().into());
        let target = self.asm.emit_setup_dispatchable_call_active(RET);
        self.asm.mov_imm(TMP1, entry as u64);
        self.asm.emit(|e| e.cmp_rm(TMP1, target));
        self.asm.jcc(CondCode::NE, fail);
    }

    /// Emits `test`, jumping to `pass` when it holds and falling through when it fails, for the
    /// tests whose [`Tier2Test::has_pass_form`] is true: the branch of a rotated loop head, whose
    /// taken side goes back into the loop.
    // Port of erts/emulator/beam/jit/x86/beam_asm.hpp (emit_is_not_cons), OTP-29.1.1.
    pub fn emit_tier2_test_pass(
        &mut self,
        test: Tier2Test,
        args: &[(Tier2Operand, Tier2Fact)],
        pass: Label,
    ) {
        match test {
            Tier2Test::IsNonemptyList => {
                let (src, _) = args[0];
                match src {
                    Tier2Operand::Home(h) => {
                        self.asm.emit(|e| {
                            e.test_mi(h.mem(1), i64::from(TAG_PRIMARY_MASK - TAG_PRIMARY_LIST))
                        });
                        self.asm.jcc(CondCode::E, pass);
                    }
                    _ => {
                        let r = self.tier2_read_reg(src, TMP1);
                        self.asm.emit_is_not_cons(pass, r, Distance::Long);
                    }
                }
            }
            _ => unreachable!("{test:?} has no jump-on-pass form"),
        }
    }

    /// Emits any of the 29 `TestOp` predicates, jumping to `fail` when the test fails and
    /// falling through when it succeeds. `held` are the value registers holding values: a
    /// test that calls out only on its slow path (the comparisons) spills them to their homes
    /// around the call instead of declaring them written ([`tier2_test_clobber`]).
    // Anchors: erts/emulator/beam/jit/x86/instr_common.cpp (emit_is_*), OTP-29.1.1.
    pub fn emit_tier2_test(
        &mut self,
        test: Tier2Test,
        args: &[(Tier2Operand, Tier2Fact)],
        fail: Label,
        held: &[Tier2Held],
        stats: &mut Tier2EmitStats,
    ) {
        match test {
            Tier2Test::IsSmall => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.tier2_small_test(&[(r, fact)], fail, stats);
            }
            Tier2Test::IsNil => {
                let (src, _) = args[0];
                match src {
                    Tier2Operand::Home(h) => {
                        self.asm.emit(|e| e.cmp_mi(h.mem(1), NIL));
                        self.asm.jcc(CondCode::NE, fail);
                    }
                    Tier2Operand::Reg(r) => {
                        self.asm.emit(|e| e.cmp_ri(r, NIL));
                        self.asm.jcc(CondCode::NE, fail);
                    }
                    _ => {
                        self.tier2_load_reg(TMP1, src);
                        self.asm.emit(|e| e.cmp_ri(TMP1, NIL));
                        self.asm.jcc(CondCode::NE, fail);
                    }
                }
            }
            Tier2Test::IsNonemptyList => {
                let (src, _) = args[0];
                match src {
                    Tier2Operand::Home(h) => {
                        self.asm.emit(|e| {
                            e.test_mi(h.mem(1), i64::from(TAG_PRIMARY_MASK - TAG_PRIMARY_LIST))
                        });
                        self.asm.jcc(CondCode::NE, fail);
                    }
                    _ => {
                        let r = self.tier2_read_reg(src, TMP1);
                        self.asm.emit_is_cons(fail, r, Distance::Long);
                    }
                }
            }
            Tier2Test::IsAtom => {
                let (src, fact) = args[0];
                self.tier2_load_reg(TMP1, src);
                if fact.always_one_of(type_id::ATOM | type_id::ALWAYS_BOXED) {
                    stats.subchecks_omitted += 1;
                    self.asm.emit_is_not_boxed(fail, TMP1, Distance::Long);
                } else {
                    self.asm.emit(|e| e.and_ri(TMP1.r8(), TAG_IMMED2_MASK));
                    self.asm.emit(|e| e.cmp_ri(TMP1.r8(), TAG_IMMED2_ATOM));
                    self.asm.jcc(CondCode::NE, fail);
                }
            }
            Tier2Test::IsBoolean => {
                let (src, _) = args[0];
                self.tier2_load_reg(TMP1, src);
                self.asm
                    .emit(|e| e.and_ri(TMP1, !(AM_TRUE & !TAG_IMMED2_MASK)));
                self.asm.emit(|e| e.cmp_ri(TMP1, AM_FALSE));
                self.asm.jcc(CondCode::NE, fail);
            }
            Tier2Test::IsInteger => {
                let (src, fact) = args[0];
                if fact.always_immediate() {
                    stats.subchecks_omitted += 1;
                    self.tier2_load_reg(RET, src);
                    self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                    self.asm.jcc(CondCode::NE, fail);
                    return;
                }
                let next = self.asm.new_label();
                self.tier2_load_reg(ARG1, src);
                if fact.always_one_of(type_id::INTEGER | type_id::ALWAYS_BOXED) {
                    stats.subchecks_omitted += 1;
                    self.tier2_is_boxed(next, fact, ARG1, Distance::Long, stats);
                } else {
                    self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                    self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                    self.asm.short_jcc(CondCode::E, next);
                    self.tier2_is_boxed(fail, fact, ARG1, Distance::Long, stats);
                }
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::INTEGER {
                    stats.subchecks_omitted += 1;
                } else {
                    let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                    self.asm
                        .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                    self.asm.emit(|e| e.and_ri(RETB, BIG_TAG_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_POS_BIG));
                    self.asm.jcc(CondCode::NE, fail);
                }
                self.asm.bind(next);
            }
            Tier2Test::IsFloat => {
                let (src, fact) = args[0];
                self.tier2_load_reg(ARG1, src);
                self.tier2_is_boxed(fail, fact, ARG1, Distance::Long, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::FLOAT {
                    stats.subchecks_omitted += 1;
                    return;
                }
                let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                self.asm
                    .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 8), TAG_HEADER_FLOAT));
                self.asm.jcc(CondCode::NE, fail);
            }
            Tier2Test::IsNumber => {
                let (src, fact) = args[0];
                if fact.always_immediate() {
                    stats.subchecks_omitted += 1;
                    self.tier2_load_reg(RET, src);
                    self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                    self.asm.jcc(CondCode::NE, fail);
                    return;
                }
                let next = self.asm.new_label();
                self.tier2_load_reg(ARG1, src);
                if fact.always_one_of(type_id::INTEGER | type_id::ALWAYS_BOXED) {
                    stats.subchecks_omitted += 1;
                    self.tier2_is_boxed(next, fact, ARG1, Distance::Long, stats);
                } else {
                    self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                    self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                    self.asm.short_jcc(CondCode::E, next);
                    self.tier2_is_boxed(fail, fact, ARG1, Distance::Long, stats);
                }
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::NUMBER {
                    stats.subchecks_omitted += 1;
                } else {
                    let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                    self.asm
                        .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed, 0, 8)));
                    self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                    self.asm.emit(|e| e.and_ri(RETB, BIG_TAG_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_POS_BIG));
                    self.asm.short_jcc(CondCode::E, next);
                    self.asm.emit(|e| e.cmp_ri(ARG1D, TAG_HEADER_FLOAT));
                    self.asm.jcc(CondCode::NE, fail);
                }
                self.asm.bind(next);
            }
            Tier2Test::IsList => {
                let (src, fact) = args[0];
                if fact.never_one_of(type_id::NIL) {
                    stats.subchecks_omitted += 1;
                    self.emit_tier2_test(Tier2Test::IsNonemptyList, args, fail, held, stats);
                    return;
                }
                if fact.never_one_of(type_id::CONS) {
                    stats.subchecks_omitted += 1;
                    self.emit_tier2_test(Tier2Test::IsNil, args, fail, held, stats);
                    return;
                }
                let next = self.asm.new_label();
                let r = self.tier2_read_reg(src, TMP1);
                self.asm.emit(|e| e.cmp_ri(r, NIL));
                self.asm.short_jcc(CondCode::E, next);
                self.asm.emit_is_cons(fail, r, Distance::Long);
                self.asm.bind(next);
            }
            Tier2Test::IsMap => {
                let (src, fact) = args[0];
                self.tier2_load_reg(ARG1, src);
                self.tier2_is_boxed(fail, fact, ARG1, Distance::Long, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::MAP {
                    stats.subchecks_omitted += 1;
                    return;
                }
                let boxed = self.asm.emit_ptr_val(RET, ARG1);
                self.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                self.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
                self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_MAP));
                self.asm.jcc(CondCode::NE, fail);
            }
            Tier2Test::IsBitstr => {
                let (src, fact) = args[0];
                self.tier2_load_reg(ARG1, src);
                self.tier2_is_boxed(fail, fact, ARG1, Distance::Long, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    stats.subchecks_omitted += 1;
                    return;
                }
                let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                self.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                self.asm.emit(|e| e.and_ri(RETB, BITSTRING_TAG_MASK));
                self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_HEAP_BITS));
                self.asm.jcc(CondCode::NE, fail);
            }
            Tier2Test::IsBinary => {
                let (src, fact) = args[0];
                let not_sub_bits = self.asm.new_label();
                self.tier2_load_reg(ARG1, src);
                self.tier2_is_boxed(fail, fact, ARG1, Distance::Long, stats);
                let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                self.asm
                    .emit(|e| e.mov_rm(RET, emit_boxed_val(boxed, 8, 8)));
                self.asm
                    .emit(|e| e.mov_rm(ARG2D, emit_boxed_val(boxed, 0, 4)));
                self.asm.emit(|e| e.cmp_ri(ARG2D, HEADER_SUB_BITS));
                self.asm.short_jcc(CondCode::NE, not_sub_bits);
                self.asm
                    .emit(|e| e.mov_rm(RET, emit_boxed_val(boxed, 24, 8)));
                self.asm
                    .emit(|e| e.sub_rm(RET, emit_boxed_val(boxed, 16, 8)));
                self.asm.bind(not_sub_bits);
                self.asm.emit(|e| e.shl_ri(RETD, 32 - 3));
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    stats.subchecks_omitted += 1;
                } else {
                    self.asm.emit(|e| e.and_ri(ARG2D, BITSTRING_TAG_MASK));
                    self.asm.emit(|e| e.or_rr(ARG2D, RETD));
                    self.asm.emit(|e| e.cmp_ri(ARG2D, TAG_HEADER_HEAP_BITS));
                }
                self.asm.jcc(CondCode::NE, fail);
            }
            Tier2Test::IsFunction => {
                let (src, fact) = args[0];
                self.tier2_load_reg(RET, src);
                self.tier2_is_boxed(fail, fact, RET, Distance::Long, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::FUN {
                    stats.subchecks_omitted += 1;
                    return;
                }
                let boxed = self.asm.emit_ptr_val(RET, RET);
                self.asm
                    .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 1), FUN_SUBTAG));
                self.asm.jcc(CondCode::NE, fail);
            }
            Tier2Test::IsFunction2 => {
                let (src, src_fact) = args[0];
                let (arity_op, arity_fact) = args[1];
                let const_arity = is_function2_const_arity(arity_op, arity_fact);
                if let Some(a) = const_arity {
                    if !(0..=255).contains(&a) {
                        self.asm.jmp(fail);
                        return;
                    }
                    self.tier2_load_reg(ARG1, src);
                    self.tier2_is_boxed(fail, src_fact, ARG1, Distance::Long, stats);
                    let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                    let expected = FUN_SUBTAG | (a << FUN_HEADER_ARITY_OFFS);
                    self.asm
                        .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 2), expected));
                    self.asm.jcc(CondCode::NE, fail);
                } else {
                    debug_assert_eq!(tier2_test_clobber(test, args), Tier2Clobber::ALL);
                    self.tier2_load_reg(ARG2, src);
                    self.tier2_load_reg(ARG3, arity_op);
                    self.asm.emit_enter_runtime(Update::NONE);
                    self.asm.emit(|e| e.mov_rr(ARG1, C_P));
                    self.asm.runtime_call(addr(erl_is_function as *const ()));
                    self.asm.emit_leave_runtime(Update::NONE);
                    self.asm.emit(|e| e.cmp_ri(RET, AM_TRUE));
                    self.asm.jcc(CondCode::NE, fail);
                }
            }
            Tier2Test::IsPid => {
                let (src, fact) = args[0];
                let next = self.asm.new_label();
                self.tier2_load_reg(ARG1, src);
                if fact.always_one_of(type_id::PID | type_id::ALWAYS_BOXED) {
                    stats.subchecks_omitted += 1;
                    self.tier2_is_boxed(next, fact, ARG1, Distance::Long, stats);
                } else {
                    self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                    self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_PID));
                    self.asm.short_jcc(CondCode::E, next);
                    self.tier2_is_boxed(fail, fact, ARG1, Distance::Long, stats);
                }
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::PID {
                    stats.subchecks_omitted += 1;
                } else {
                    let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                    self.asm
                        .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                    self.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_EXTERNAL_PID));
                    self.asm.jcc(CondCode::NE, fail);
                }
                self.asm.bind(next);
            }
            Tier2Test::IsPort => {
                let (src, fact) = args[0];
                let next = self.asm.new_label();
                self.tier2_load_reg(ARG1, src);
                if fact.always_one_of(type_id::PORT | type_id::ALWAYS_BOXED) {
                    stats.subchecks_omitted += 1;
                    self.tier2_is_boxed(next, fact, ARG1, Distance::Long, stats);
                } else {
                    self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                    self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_PORT));
                    self.asm.short_jcc(CondCode::E, next);
                    self.tier2_is_boxed(fail, fact, ARG1, Distance::Long, stats);
                }
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::PORT {
                    stats.subchecks_omitted += 1;
                } else {
                    let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                    self.asm
                        .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                    self.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_EXTERNAL_PORT));
                    self.asm.jcc(CondCode::NE, fail);
                }
                self.asm.bind(next);
            }
            Tier2Test::IsReference => {
                let (src, fact) = args[0];
                self.tier2_load_reg(ARG1, src);
                self.tier2_is_boxed(fail, fact, ARG1, Distance::Long, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::REFERENCE {
                    stats.subchecks_omitted += 1;
                    return;
                }
                let next = self.asm.new_label();
                let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                self.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                self.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
                self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_REF));
                self.asm.short_jcc(CondCode::E, next);
                self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_EXTERNAL_REF));
                self.asm.jcc(CondCode::NE, fail);
                self.asm.bind(next);
            }
            Tier2Test::IsTuple => {
                let (src, fact) = args[0];
                let t = self.tier2_read_reg(src, ARG2);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::TUPLE {
                    stats.subchecks_omitted += 1;
                    self.tier2_is_boxed(fail, fact, t, Distance::Long, stats);
                } else {
                    self.tier2_is_boxed(fail, fact, t, Distance::Long, stats);
                    let boxed = self.asm.emit_ptr_val(t, t);
                    self.asm
                        .emit(|e| e.test_mi(emit_boxed_val(boxed, 0, 1), TAG_HEADER_MASK));
                    self.asm.jcc(CondCode::NE, fail);
                }
            }
            Tier2Test::IsTupleOfArity(arity) => {
                let (src, fact) = args[0];
                let arity_word = i64::from(arity) << HEADER_ARITY_OFFS;
                let t = self.tier2_read_reg(src, ARG2);
                self.tier2_is_boxed(fail, fact, t, Distance::Long, stats);
                let boxed = self.asm.emit_ptr_val(t, t);
                self.asm
                    .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 4), arity_word));
                self.asm.jcc(CondCode::NE, fail);
            }
            Tier2Test::TestArity(arity) => {
                let (src, _) = args[0];
                let arity_word = i64::from(arity) << HEADER_ARITY_OFFS;
                let t = self.tier2_read_reg(src, ARG2);
                let boxed = self.asm.emit_ptr_val(t, t);
                self.asm
                    .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 4), arity_word));
                self.asm.jcc(CondCode::NE, fail);
            }
            Tier2Test::IsTaggedTuple { arity, tag } => {
                let (src, fact) = args[0];
                let arity_word = i64::from(arity) << HEADER_ARITY_OFFS;
                let t = self.tier2_read_reg(src, ARG2);
                self.tier2_is_boxed(fail, fact, t, Distance::Long, stats);
                let boxed = self.asm.emit_ptr_val(t, t);
                if fact.exact_tuple_arity == Some(arity) {
                    stats.subchecks_omitted += 1;
                } else {
                    self.asm
                        .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 4), arity_word));
                    self.asm.jcc(CondCode::NE, fail);
                }
                let tag_signed = tag as i64;
                if fits_i32(tag_signed) {
                    self.asm
                        .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 8, 8), tag_signed));
                } else {
                    self.asm.mov_imm(ARG1, tag);
                    self.asm
                        .emit(|e| e.cmp_mr(emit_boxed_val(boxed, 8, 8), ARG1));
                }
                self.asm.jcc(CondCode::NE, fail);
            }
            Tier2Test::IsEqExact => {
                self.emit_tier2_eq_exact(args[0], args[1], fail, false, held, stats);
            }
            Tier2Test::IsNeExact => {
                self.emit_tier2_eq_exact(args[0], args[1], fail, true, held, stats);
            }
            Tier2Test::IsEq => {
                self.emit_tier2_arith_eq(args[0], args[1], fail, false, held, stats);
            }
            Tier2Test::IsNe => {
                self.emit_tier2_arith_eq(args[0], args[1], fail, true, held, stats);
            }
            Tier2Test::IsLt => {
                self.emit_tier2_is_lt(args[0], args[1], fail, held, stats);
            }
            Tier2Test::IsGe => {
                self.emit_tier2_is_ge(args[0], args[1], fail, held, stats);
            }
            Tier2Test::IsIntInRange { min, max } => {
                let (src, fact) = args[0];
                match (src, i32::try_from((min as i64).wrapping_neg())) {
                    (Tier2Operand::Reg(r), Ok(less)) => {
                        self.asm.emit(|e| e.lea(RET, Mem::base_disp(r, less, 8)));
                    }
                    _ => {
                        self.tier2_load_reg(RET, src);
                        self.tier2_sub_reg_imm(RET, min, ARG1);
                    }
                }
                if fact.always_small() {
                    stats.subchecks_omitted += 1;
                } else {
                    self.asm.emit(|e| e.test_ri(RETB, TAG_IMMED1_MASK));
                    self.asm.jcc(CondCode::NE, fail);
                }
                if (min, max) == TIER2_FROM_ZERO {
                    // Of the smalls only the negative ones are left to find.
                    self.asm.emit(|e| e.test_rr(RET, RET));
                    self.asm.jcc(CondCode::S, fail);
                    return;
                }
                self.tier2_cmp_reg_imm(RET, max.wrapping_sub(min), ARG1);
                self.asm.jcc(CondCode::A, fail);
            }
            Tier2Test::IsIntGe { min } => {
                let (src, fact) = args[0];
                if fact.always_small() {
                    stats.subchecks_omitted += 1;
                    let signed = min as i64;
                    match src {
                        Tier2Operand::Home(h) if fits_i32(signed) => {
                            self.asm.emit(|e| e.cmp_mi(h.mem(8), signed));
                        }
                        Tier2Operand::Reg(r) if fits_i32(signed) => {
                            self.asm.emit(|e| e.cmp_ri(r, signed));
                        }
                        _ => {
                            self.tier2_load_reg(RET, src);
                            self.tier2_cmp_reg_imm(RET, min, ARG1);
                        }
                    }
                    self.asm.jcc(CondCode::L, fail);
                    return;
                }
                let small = self.asm.new_label();
                let bignum_fail = self.asm.new_label();
                let bignum_next = self.asm.new_label();
                // erts uses rcx here; `ARG1` keeps it free for values.
                let src_reg = ARG1;
                self.tier2_load_reg(src_reg, src);
                if fact.always_one_of(type_id::INTEGER | type_id::ALWAYS_BOXED) {
                    stats.subchecks_omitted += 1;
                    self.tier2_is_boxed(small, fact, src_reg, Distance::Long, stats);
                } else {
                    self.asm.emit(|e| e.mov_rr(RETD, src_reg.r32()));
                    self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                    self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                    self.asm.short_jcc(CondCode::E, small);
                    self.tier2_is_boxed(fail, fact, src_reg, Distance::Long, stats);
                }
                let boxed = self.asm.emit_ptr_val(src_reg, src_reg);
                self.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                self.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
                self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_POS_BIG));
                self.asm.short_jcc(CondCode::E, bignum_next);
                self.asm.bind(bignum_fail);
                self.asm.jmp(fail);
                self.asm.bind(small);
                self.tier2_cmp_reg_imm(src_reg, min, RET);
                self.asm.short_jcc(CondCode::L, bignum_fail);
                self.asm.bind(bignum_next);
            }
            Tier2Test::IsSelfExport { .. } => {
                unreachable!("emitted by emit_tier2_self_export_test")
            }
        }
    }
}
