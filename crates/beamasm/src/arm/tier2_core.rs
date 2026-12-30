//! Beyond erts: AArch64 core emitters for the tier-2 region code the shared lowering of
//! `arinsal_tier2` drives, the arm side of `x86/tier2_core.rs`: the same interface
//! ([`crate::common::tier2`]) over the arm64 BeamAsm register conventions.
//!
//! Where x86-64 keeps every X register in `x_reg_array`, arm64 BeamAsm keeps X0..X5 in
//! x25..x28, x15, x16 (`register_backed_xregs`): a [`Tier2Home::X`] below six is a machine
//! register here, and a move into it is a register move, as the baseline's `mov_arg` is.
// Anchors: erts/emulator/beam/jit/arm/beam_asm.hpp (register assignments, getXRef, getYRef,
// mov_arg), erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_test_yield),
// V8 src/maglev/maglev-code-generator.cc (ParallelMoveResolver), OTP-29.1.1.

pub use crate::common::tier2::*;
pub use arinsal_a64::buf::Label;
use arinsal_a64::enc::{Cond, Gpr, Shift, Shifted};

use super::beam_asm::{
    E, FCALLS, NUM_REGISTER_BACKED_XREGS, SCHEDULER_REGS, SUPER_TMP, TMP1, TMP2, XREGS,
    tmp_mem_ref, x_ref,
};
use super::beam_asm_global::GlobalLabels;
use super::module::BeamModuleAssembler;
use crate::common::types::type_id;

mod data;
mod select;

mod cmp;
pub use cmp::tier2_min_max_clobber;

mod arith;
pub use arith::{TIER2_MUL_ADD_CLOBBER, tier2_int_arith_clobber};

/// `ARG1`..`ARG3` (x0..x2): the scratch of the emitters that declare
/// [`Tier2Clobber::SCRATCH`], as `RET`/`ARG1`/`ARG2` are on x86-64.
pub(super) const ARG1: Gpr = Gpr::x(0);
pub(super) const ARG2: Gpr = Gpr::x(1);
pub(super) const ARG3: Gpr = Gpr::x(2);

// erl_term.h tag constants (OTP-29.1.1).
pub(super) const NIL: u64 = 0x3b;
pub(super) const TAG_PRIMARY_MASK: u64 = 0x3;
pub(super) const TAG_PRIMARY_LIST: u64 = 0x1;
pub(super) const TAG_PRIMARY_BOXED: u64 = 0x2;
pub(super) const TAG_IMMED1_MASK: u64 = 0x0f;
pub(super) const TAG_IMMED1_SMALL: u64 = 0x0f;
pub(super) const TAG_IMMED1_PID: u64 = 0x03;
pub(super) const TAG_IMMED1_PORT: u64 = 0x07;
pub(super) const TAG_IMMED1_SIZE: u32 = 4;
pub(super) const TAG_IMMED2_MASK: u64 = 0x3f;
pub(super) const TAG_IMMED2_ATOM: u64 = 0x0b;
pub(super) const TAG_HEADER_MASK: u64 = 0x3f;
pub(super) const TAG_HEADER_POS_BIG: u64 = 0x08;
pub(super) const TAG_HEADER_REF: u64 = 0x10;
pub(super) const TAG_HEADER_FLOAT: u64 = 0x58;
pub(super) const TAG_HEADER_EXTERNAL_PID: u64 = 0x30;
pub(super) const TAG_HEADER_EXTERNAL_PORT: u64 = 0x34;
pub(super) const TAG_HEADER_EXTERNAL_REF: u64 = 0x38;
pub(super) const TAG_HEADER_HEAP_BITS: u64 = 0x20;
pub(super) const TAG_HEADER_MAP: u64 = 0x2c;
pub(super) const BITSTRING_TAG_MASK: u64 = 0x3b;
pub(super) const BIG_TAG_MASK: u64 = 0x3b;
pub(super) const FUN_SUBTAG: u64 = 0x14;
pub(super) const AM_FALSE: u64 = 0x0b;
pub(super) const AM_TRUE: u64 = 0x4b;
pub(super) const HEADER_SUB_BITS: u64 = 0x124;
pub(super) const HEADER_ARITY_OFFS: u32 = 6;
pub(super) const FUN_HEADER_ARITY_OFFS: u32 = HEADER_ARITY_OFFS + 2;

/// The machine register a [`Tier2Operand::Reg`] or [`Tier2Loc::Reg`] names.
pub type Tier2Reg = Gpr;

/// The general registers a region may keep SSA values in between operations.
///
/// BeamAsm arm64 pins x19 (scheduler registers), x20 (`E`), x21 (`c_p`), w22 (`FCALLS`),
/// x23 (`HTOP`), x24 (`active_code_ix`), X0..X5 in x25..x28, x15, x16, and x29/x30 (frame
/// pointer, link register); x18 is the platform register (`beam_asm.hpp` arm
/// `BeamAssembler`), so they are never allocated. `TMP1` (x8) and `TMP2` (x9) are the scratch
/// every tier-2 emitter, parallel move and exit stub may write at any time, and `SUPER_TMP`
/// (x14) is the scratch of `mov_const` sequences and dispatch stubs. Every other caller-saved
/// register holds values; an emitter declares the ones it writes ([`Tier2Clobber`]). Ordered
/// by preference: the registers fewer operations write come first (`ARG1`..`ARG3`, x0..x2,
/// are the scratch of the emitters that declare [`Tier2Clobber::SCRATCH`]).
pub const TIER2_VALUE_REGS: [Gpr; 12] = [
    Gpr::x(10),
    Gpr::x(11),
    Gpr::x(12),
    Gpr::x(13),
    Gpr::x(7),
    Gpr::x(6),
    Gpr::x(5),
    Gpr::x(4),
    Gpr::x(3),
    Gpr::x(2),
    Gpr::x(1),
    Gpr::x(0),
];

/// Which of [`TIER2_VALUE_REGS`] an operation's emitter overwrites: values that must survive
/// the operation, or that its exit reads, cannot stay there, and its result is not placed
/// there. A set over the indices of [`TIER2_VALUE_REGS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tier2Clobber(u16);

impl Tier2Clobber {
    /// The emitter writes none of them (only `TMP1`, `TMP2` and `SUPER_TMP`).
    pub const NONE: Self = Self(0);
    /// The emitter's own scratch: `ARG1`..`ARG3` (x0..x2).
    pub const SCRATCH: Self = Self(1 << 9 | 1 << 10 | 1 << 11);
    /// A runtime or fragment call: every caller-saved register.
    pub const ALL: Self = Self((1 << TIER2_VALUE_REGS.len()) - 1);

    /// Whether the operation overwrites `reg`.
    #[inline]
    pub fn clobbers(self, reg: Gpr) -> bool {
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
        Tier2Operand::Immed(w) if w & TAG_IMMED1_MASK == TAG_IMMED1_SMALL => {
            Some((w as i64) >> TAG_IMMED1_SIZE)
        }
        _ if arity_fact.always_small() && arity_fact.min == arity_fact.max => arity_fact.min,
        _ => None,
    }
}

/// The value registers [`BeamModuleAssembler::emit_tier2_test`] writes for `test` on `args`:
/// a variable-arity `is_function2` calls out of line and writes every caller-saved register
/// (the comparisons spill them to their homes on their slow path instead); the tag tests and
/// word comparisons write none; every other test writes the emitter scratch.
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

/// Where a BEAM register slot lives on arm64.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HomeLoc {
    /// A register-backed X register.
    Reg(Gpr),
    /// A word at `[base, #offset]`: `x_reg_array` from x19 or a Y slot from `E`.
    Mem(Gpr, u32),
}

impl Tier2Home {
    /// `getXRef` / `getYRef`, or the machine register of a register-backed X register.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:252-270 (getXRef, getYRef) and
    // 1460-1469 (isRegisterBacked), OTP-29.1.1.
    #[inline]
    pub(super) fn loc(self) -> HomeLoc {
        match self {
            Self::X(i) if i < NUM_REGISTER_BACKED_XREGS => HomeLoc::Reg(XREGS[i as usize]),
            Self::X(i) => HomeLoc::Mem(SCHEDULER_REGS, x_ref(i)),
            Self::Y(i) => HomeLoc::Mem(E, i * 8),
        }
    }
}

/// Whether a parallel move between these locations goes through memory on both sides, so its
/// copy needs `TMP1`.
fn in_memory(loc: Tier2Loc) -> bool {
    matches!(loc, Tier2Loc::Home(h) if matches!(h.loc(), HomeLoc::Mem(..)))
}

impl BeamModuleAssembler {
    /// A new label of the code being emitted.
    #[inline]
    pub fn tier2_new_label(&mut self) -> Label {
        self.code.new_label()
    }

    /// Binds `label` at the current offset. A label joins paths, so the register cache the
    /// baseline emitters keep holds nothing past it (`emit_label`).
    #[inline]
    pub fn tier2_bind(&mut self, label: Label) {
        self.code.bind(label);
        self.reg_cache.invalidate_all();
    }

    /// An unconditional jump to `label`.
    #[inline]
    pub fn tier2_jump(&mut self, label: Label) {
        self.code.b(label);
    }

    /// The offset of the next instruction in the text section.
    #[inline]
    pub fn tier2_offset(&self) -> usize {
        self.code.offset()
    }

    /// Before each region instruction, as `BeamModuleAssembler::emit` before each baseline
    /// one: flushes the veneers of short branches (`tbz`, `cbz`, `b.cond`) whose reach is
    /// about to run out.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp (BeamModuleAssembler::emit,
    // check_pending_stubs), OTP-29.1.1.
    #[inline]
    pub fn tier2_check_pending_stubs(&mut self) {
        self.check_pending_stubs();
    }

    /// Loads `src` into `dst`.
    pub(super) fn tier2_load_reg(&mut self, dst: Gpr, src: Tier2Operand) {
        match src {
            Tier2Operand::Home(h) => match h.loc() {
                HomeLoc::Reg(r) => {
                    if r != dst {
                        self.code.emit(|e| e.mov_reg(dst, r));
                    }
                }
                HomeLoc::Mem(base, offset) => self.code.emit(|e| e.ldr_uoff(dst, base, offset)),
            },
            Tier2Operand::Reg(r) => {
                if r != dst {
                    self.code.emit(|e| e.mov_reg(dst, r));
                }
            }
            Tier2Operand::Immed(w) | Tier2Operand::Word(w) => {
                self.code.emit(|e| e.mov_const(dst, w));
            }
            Tier2Operand::Literal(idx) => self.load_literal(dst, idx),
        }
    }

    /// The register holding `src` for a read-only use: its allocated or register-backed
    /// register, or `scratch` loaded with it.
    pub(super) fn tier2_read_reg(&mut self, src: Tier2Operand, scratch: Gpr) -> Gpr {
        match src {
            Tier2Operand::Reg(r) => r,
            Tier2Operand::Home(h) => match h.loc() {
                HomeLoc::Reg(r) => r,
                HomeLoc::Mem(..) => {
                    self.tier2_load_reg(scratch, src);
                    scratch
                }
            },
            _ => {
                self.tier2_load_reg(scratch, src);
                scratch
            }
        }
    }

    /// Writes `src` to the value location `dst`.
    pub(super) fn tier2_store(&mut self, dst: Tier2Loc, src: Gpr) {
        let to = match dst {
            Tier2Loc::Reg(r) => r,
            Tier2Loc::Home(h) => match h.loc() {
                HomeLoc::Reg(r) => r,
                HomeLoc::Mem(base, offset) => {
                    self.code.emit(|e| e.str_uoff(src, base, offset));
                    return;
                }
            },
        };
        if to != src {
            self.code.emit(|e| e.mov_reg(to, src));
        }
    }

    /// Branches to `fail` when `reg` is not boxed, unless `fact` proves it is.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp (emit_is_boxed), OTP-29.1.1.
    pub(super) fn tier2_is_boxed(
        &mut self,
        fail: Label,
        fact: Tier2Fact,
        reg: Gpr,
        stats: &mut Tier2EmitStats,
    ) {
        if fact.always_boxed() {
            stats.subchecks_omitted += 1;
            return;
        }
        self.code.tbnz(reg, 0, fail);
    }

    /// Calls a shared fragment from region code.
    ///
    /// `IBifGuardShared` runs a BIF with `I = NULL`: a guard BIF returns a non-value, never
    /// raises, traps or publishes a PC. No fragment that raises is called from a region: a
    /// region raises with the PC of its baseline instruction (`emit_tier2_raise_int_badarith`),
    /// as module code raises with its own. The fragments keep X0..X5 (`emit_enter_runtime`
    /// saves the caller-saved x15/x16), so only the value registers are lost
    /// ([`Tier2Clobber::ALL`]).
    pub(super) fn tier2_fragment_call(&mut self, label: GlobalLabels) {
        debug_assert!(
            matches!(
                label,
                GlobalLabels::IsEqExactShallowBoxedShared
                    | GlobalLabels::IBifGuardShared
                    | GlobalLabels::ArithCompareShared
            ),
            "region code calls {label:?}, which may publish an unhandled region PC"
        );
        self.fragment_call(self.ga(label));
    }

    /// Stores the stale ones of `held` (value registers live across a call made only on an
    /// operation's slow path) to their BEAM homes, the allocator's spill slots.
    pub(super) fn tier2_spill_held(&mut self, held: &[Tier2Held]) {
        for h in held.iter().filter(|h| h.dirty) {
            self.tier2_store(Tier2Loc::Home(h.home), h.reg);
        }
    }

    /// Reloads every value register of `held` from its home after the call.
    pub(super) fn tier2_reload_held(&mut self, held: &[Tier2Held]) {
        for h in held {
            self.tier2_load_reg(h.reg, Tier2Operand::Home(h.home));
        }
    }

    /// Stores `src` into the word at `[base, #offset]`, loading it into `scratch` unless it is
    /// in a register (zero is stored from `xzr`).
    pub(super) fn tier2_store_word(
        &mut self,
        base: Gpr,
        offset: u32,
        src: Tier2Operand,
        scratch: Gpr,
    ) {
        let from = match src {
            Tier2Operand::Immed(0) | Tier2Operand::Word(0) => Gpr::xzr(),
            _ => self.tier2_read_reg(src, scratch),
        };
        self.code.emit(|e| e.str_uoff(from, base, offset));
    }

    /// Emits a single move from `src` into the location `dst` (no-op on self-move).
    pub fn emit_tier2_move(&mut self, dst: Tier2Loc, src: Tier2Operand) {
        if Tier2Loc::of_operand(src) == Some(dst) {
            return;
        }
        let into = match dst {
            Tier2Loc::Reg(r) => Some(r),
            Tier2Loc::Home(h) => match h.loc() {
                HomeLoc::Reg(r) => Some(r),
                HomeLoc::Mem(..) => None,
            },
        };
        match into {
            Some(r) => self.tier2_load_reg(r, src),
            None => {
                let from = match src {
                    Tier2Operand::Immed(0) | Tier2Operand::Word(0) => Gpr::xzr(),
                    _ => self.tier2_read_reg(src, TMP1),
                };
                self.tier2_store(dst, from);
            }
        }
    }

    /// Emits a cycle-safe parallel assignment `dst_i := src_i` (all `dst_i` distinct) over BEAM
    /// register slots and value registers. Writes only `TMP1` (the copy scratch, and the
    /// saved first destination of a register cycle) and `TMP_MEM1q` (the saved first
    /// destination of a cycle that copies memory to memory, which needs `TMP1` for the copy),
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
            let mem_to_mem = cycle.iter().any(|&(d, s)| in_memory(d) && in_memory(s));
            let saved = tmp_mem_ref(0);
            self.tier2_load_reg(TMP1, cycle_start.operand());
            if mem_to_mem {
                self.code.emit(|e| e.str_uoff(TMP1, SCHEDULER_REGS, saved));
            }
            let (last_dst, _) = cycle.pop().expect("cycle has a closing move");
            for (dst, src) in cycle {
                self.emit_tier2_move(dst, src.operand());
            }
            if mem_to_mem {
                self.code.emit(|e| e.ldr_uoff(TMP1, SCHEDULER_REGS, saved));
            }
            self.tier2_store(last_dst, TMP1);
        }

        for (dst, src) in const_moves {
            self.emit_tier2_move(dst, src);
        }
    }

    /// Emits `CheckYield { cost, reexec }`: subtracts `cost` from `FCALLS` and jumps to `fail`
    /// when `FCALLS <= 0`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3097-3119 (emit_i_test_yield: `subs
    // FCALLS, FCALLS, 1; b.le`), OTP-29.1.1.
    pub fn emit_tier2_check_yield(&mut self, cost: u32, fail: Label) {
        if cost == 0 {
            return;
        }
        let cost = u16::try_from(cost).expect("a reduction cost within an add immediate");
        self.code.emit(|e| e.subs_imm(FCALLS, FCALLS, cost, false));
        self.code.b_cond(Cond::Le, fail);
    }

    /// Emits `Return(val)`: moves `val` into `X0` and executes baseline `emit_return`.
    pub fn emit_tier2_return(&mut self, val: Tier2Operand) {
        self.emit_tier2_move(Tier2Loc::Home(Tier2Home::X(0)), val);
        self.emit_return();
    }

    /// The header word of the boxed term `boxed` (`ldur dst, [boxed, #-2]`:
    /// `emit_boxed_val(emit_ptr_val(boxed))`).
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp (emit_ptr_val, emit_boxed_val),
    // OTP-29.1.1.
    fn tier2_load_header(&mut self, dst: Gpr, boxed: Gpr) {
        self.code
            .emit(|e| e.ldur(dst, boxed, -(TAG_PRIMARY_BOXED as i16)));
    }

    /// Emits `test`, jumping to `pass` when it holds and falling through when it fails, for the
    /// tests whose [`Tier2Test::has_pass_form`] is true: the branch of a rotated loop head,
    /// whose taken side goes back into the loop.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp (emit_is_not_cons), OTP-29.1.1.
    pub fn emit_tier2_test_pass(
        &mut self,
        test: Tier2Test,
        args: &[(Tier2Operand, Tier2Fact)],
        pass: Label,
    ) {
        match test {
            Tier2Test::IsNonemptyList => {
                let (src, _) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.code.tbz(r, 1, pass);
            }
            _ => unreachable!("{test:?} has no jump-on-pass form"),
        }
    }

    /// Emits any of the 29 `TestOp` predicates, jumping to `fail` when the test fails and
    /// falling through when it succeeds. `held` are the value registers holding values: a
    /// test that calls out only on its slow path (the comparisons) spills them to their homes
    /// around the call instead of declaring them written ([`tier2_test_clobber`]). The
    /// operand is read in place; the tag and header words go through `TMP1`/`TMP2` and the
    /// emitter scratch `ARG1`..`ARG3`.
    // Anchors: erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_*, emit_is_int_in_range,
    // emit_is_int_ge), OTP-29.1.1.
    pub fn emit_tier2_test(
        &mut self,
        test: Tier2Test,
        args: &[(Tier2Operand, Tier2Fact)],
        fail: Label,
        held: &[Tier2Held],
        stats: &mut Tier2EmitStats,
    ) {
        match test {
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_small: the tag
            // test of emit_is_integer), OTP-29.1.1.
            Tier2Test::IsSmall => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.tier2_small_test(&[(r, fact)], fail, stats);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_nil), OTP-29.1.1.
            Tier2Test::IsNil => {
                let (src, _) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.code.emit(|e| e.cmp_imm(r, NIL as u16, false));
                self.code.b_cond(Cond::Ne, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_nonempty_list,
            // beam_asm.hpp emit_is_cons), OTP-29.1.1.
            Tier2Test::IsNonemptyList => {
                let (src, _) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.code.tbnz(r, 1, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_atom), OTP-29.1.1.
            Tier2Test::IsAtom => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                if fact.always_one_of(type_id::ATOM | type_id::ALWAYS_BOXED) {
                    stats.subchecks_omitted += 1;
                    // emit_is_not_boxed: fails when the value is boxed.
                    self.code.tbz(r, 0, fail);
                } else {
                    self.code.emit(|e| {
                        e.and_imm(TMP1, r, TAG_IMMED2_MASK)?;
                        e.cmp_imm(TMP1, TAG_IMMED2_ATOM as u16, false)
                    });
                    self.code.b_cond(Cond::Ne, fail);
                }
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_boolean), OTP-29.1.1.
            Tier2Test::IsBoolean => {
                let (src, _) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.code.emit(|e| {
                    e.and_imm(TMP1, r, !(AM_TRUE & !TAG_IMMED2_MASK))?;
                    e.cmp_imm(TMP1, AM_FALSE as u16, false)
                });
                self.code.b_cond(Cond::Ne, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_integer), OTP-29.1.1.
            Tier2Test::IsInteger => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                if fact.always_immediate() {
                    stats.subchecks_omitted += 1;
                    self.tier2_is_small_tag(r, Cond::Ne, fail);
                    return;
                }
                let next = self.code.new_label();
                self.tier2_small_or_boxed(
                    r,
                    fact,
                    type_id::INTEGER,
                    TAG_IMMED1_SMALL,
                    next,
                    fail,
                    stats,
                );
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::INTEGER {
                    stats.subchecks_omitted += 1;
                } else {
                    // `_HEADER_SUBTAG_MASK - _BIG_SIGN_BIT`: the sign-free big mask is no
                    // logical immediate, and a header's primary tag is 0.
                    self.tier2_load_header(TMP1, r);
                    self.code.emit(|e| {
                        e.and_imm(TMP1, TMP1, BIG_TAG_MASK & !TAG_PRIMARY_MASK)?;
                        e.cmp_imm(TMP1, TAG_HEADER_POS_BIG as u16, false)
                    });
                    self.code.b_cond(Cond::Ne, fail);
                }
                self.code.bind(next);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_float), OTP-29.1.1.
            Tier2Test::IsFloat => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.tier2_is_boxed(fail, fact, r, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::FLOAT {
                    stats.subchecks_omitted += 1;
                    return;
                }
                self.tier2_load_header(TMP1, r);
                self.code
                    .emit(|e| e.cmp_imm(TMP1, TAG_HEADER_FLOAT as u16, false));
                self.code.b_cond(Cond::Ne, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_number), OTP-29.1.1.
            Tier2Test::IsNumber => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                if fact.always_immediate() {
                    stats.subchecks_omitted += 1;
                    self.tier2_is_small_tag(r, Cond::Ne, fail);
                    return;
                }
                let next = self.code.new_label();
                self.tier2_small_or_boxed(
                    r,
                    fact,
                    type_id::INTEGER,
                    TAG_IMMED1_SMALL,
                    next,
                    fail,
                    stats,
                );
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::NUMBER {
                    stats.subchecks_omitted += 1;
                } else {
                    self.tier2_load_header(TMP1, r);
                    self.code.emit(|e| {
                        e.and_imm(TMP2, TMP1, BIG_TAG_MASK & !TAG_PRIMARY_MASK)?;
                        e.cmp_imm(TMP2, TAG_HEADER_POS_BIG as u16, false)?;
                        e.mov_const(ARG1, TAG_HEADER_FLOAT)?;
                        e.ccmp_reg(TMP1, ARG1, 4, Cond::Ne)
                    });
                    self.code.b_cond(Cond::Ne, fail);
                }
                self.code.bind(next);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_list), OTP-29.1.1.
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
                let r = self.tier2_read_reg(src, TMP1);
                // Port of erts/emulator/beam/jit/arm/beam_asm.hpp (emit_is_list): a cons
                // passes the `tst`, `[]` the conditional compare.
                self.code.emit(|e| {
                    e.tst_imm(r, TAG_PRIMARY_MASK - TAG_PRIMARY_LIST)?;
                    e.mov_const(SUPER_TMP, NIL)?;
                    e.ccmp_reg(r, SUPER_TMP, 0b0100, Cond::Ne)
                });
                self.code.b_cond(Cond::Ne, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_map), OTP-29.1.1.
            Tier2Test::IsMap => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.tier2_is_boxed(fail, fact, r, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::MAP {
                    stats.subchecks_omitted += 1;
                    return;
                }
                self.tier2_header_tag_test(r, TAG_HEADER_MASK, TAG_HEADER_MAP, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_bitstring),
            // OTP-29.1.1.
            Tier2Test::IsBitstr => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.tier2_is_boxed(fail, fact, r, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    stats.subchecks_omitted += 1;
                    return;
                }
                // `_BITSTRING_TAG_MASK & ~_TAG_PRIMARY_MASK`: the full mask is no logical
                // immediate, and a header's primary tag is 0.
                self.tier2_header_tag_test(
                    r,
                    BITSTRING_TAG_MASK & !TAG_PRIMARY_MASK,
                    TAG_HEADER_HEAP_BITS,
                    fail,
                );
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_binary), OTP-29.1.1.
            Tier2Test::IsBinary => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.tier2_is_boxed(fail, fact, r, stats);
                // emit_untag_ptr; `ErlHeapBits` thing word and size, `ErlSubBits` start and
                // end.
                self.code.emit(|e| {
                    e.and_imm(ARG1, r, !7)?;
                    e.ldp(TMP1, TMP2, ARG1, 0)
                });
                let not_sub_bits = self.code.new_label();
                self.code
                    .emit(|e| e.cmp_imm(TMP1, HEADER_SUB_BITS as u16, false));
                self.code.b_cond(Cond::Ne, not_sub_bits);
                self.code.emit(|e| {
                    e.ldp(TMP2, ARG2, ARG1, 16)?;
                    e.sub_reg(TMP2, ARG2, TMP2, Shift::Lsl, 0)
                });
                self.code.bind(not_sub_bits);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    stats.subchecks_omitted += 1;
                    self.code.emit(|e| e.tst_imm(TMP2, 7));
                } else {
                    // The low three bits of the size, shifted to the top, make the header
                    // test fail for a bitstring that is not a binary.
                    self.code.emit(|e| {
                        e.and_imm(TMP1, TMP1, BITSTRING_TAG_MASK & !TAG_PRIMARY_MASK)?;
                        e.orr_reg(
                            TMP1,
                            TMP1,
                            Shifted {
                                reg: TMP2,
                                shift: Shift::Lsl,
                                amount: 64 - 3,
                            },
                        )?;
                        e.cmp_imm(TMP1, TAG_HEADER_HEAP_BITS as u16, false)
                    });
                }
                self.code.b_cond(Cond::Ne, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_function),
            // OTP-29.1.1.
            Tier2Test::IsFunction => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.tier2_is_boxed(fail, fact, r, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::FUN {
                    stats.subchecks_omitted += 1;
                    return;
                }
                self.code.emit(|e| {
                    e.ldurb(Gpr::w(TMP1.number), r, -(TAG_PRIMARY_BOXED as i16))?;
                    e.cmp_imm(TMP1, FUN_SUBTAG as u16, false)
                });
                self.code.b_cond(Cond::Ne, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_function2),
            // OTP-29.1.1.
            Tier2Test::IsFunction2 => {
                let (src, src_fact) = args[0];
                let (arity_op, arity_fact) = args[1];
                match is_function2_const_arity(arity_op, arity_fact) {
                    Some(a) if !(0..=255).contains(&a) => self.code.b(fail),
                    Some(a) => {
                        let r = self.tier2_read_reg(src, TMP1);
                        self.tier2_is_boxed(fail, src_fact, r, stats);
                        self.code
                            .emit(|e| e.ldurh(Gpr::w(TMP2.number), r, -(TAG_PRIMARY_BOXED as i16)));
                        self.cmp_signed(
                            TMP2,
                            (FUN_SUBTAG | ((a as u64) << FUN_HEADER_ARITY_OFFS)) as i64,
                        );
                        self.code.b_cond(Cond::Ne, fail);
                    }
                    None => {
                        debug_assert_eq!(tier2_test_clobber(test, args), Tier2Clobber::ALL);
                        // Neither operand is in a value register the call writes.
                        self.tier2_load_reg(ARG2, src);
                        self.tier2_load_reg(ARG3, arity_op);
                        self.emit_runtime_hook(
                            crate::rt::addr(crate::rt::erl_is_function as *const ()),
                            &[],
                            NUM_REGISTER_BACKED_XREGS as usize,
                            crate::Update::NONE,
                        );
                        self.code.emit(|e| e.cmp_imm(ARG1, AM_TRUE as u16, false));
                        self.code.b_cond(Cond::Ne, fail);
                    }
                }
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_pid), OTP-29.1.1.
            Tier2Test::IsPid => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                let next = self.code.new_label();
                self.tier2_small_or_boxed(r, fact, type_id::PID, TAG_IMMED1_PID, next, fail, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::PID {
                    stats.subchecks_omitted += 1;
                } else {
                    self.tier2_header_tag_test(r, TAG_HEADER_MASK, TAG_HEADER_EXTERNAL_PID, fail);
                }
                self.code.bind(next);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_port), OTP-29.1.1.
            Tier2Test::IsPort => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                let next = self.code.new_label();
                self.tier2_small_or_boxed(
                    r,
                    fact,
                    type_id::PORT,
                    TAG_IMMED1_PORT,
                    next,
                    fail,
                    stats,
                );
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::PORT {
                    stats.subchecks_omitted += 1;
                } else {
                    self.tier2_header_tag_test(r, TAG_HEADER_MASK, TAG_HEADER_EXTERNAL_PORT, fail);
                }
                self.code.bind(next);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_reference),
            // OTP-29.1.1.
            Tier2Test::IsReference => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.tier2_is_boxed(fail, fact, r, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::REFERENCE {
                    stats.subchecks_omitted += 1;
                    return;
                }
                self.tier2_load_header(TMP1, r);
                self.code.emit(|e| {
                    e.and_imm(TMP1, TMP1, TAG_HEADER_MASK)?;
                    e.cmp_imm(TMP1, TAG_HEADER_EXTERNAL_REF as u16, false)?;
                    e.ccmp_imm(TMP1, TAG_HEADER_REF as u8, 0b0100, Cond::Ne)
                });
                self.code.b_cond(Cond::Ne, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_is_tuple),
            // OTP-29.1.1.
            Tier2Test::IsTuple => {
                let (src, fact) = args[0];
                let t = self.tier2_read_reg(src, TMP1);
                self.tier2_is_boxed(fail, fact, t, stats);
                if fact.masked_types(type_id::MAYBE_BOXED) == type_id::TUPLE {
                    stats.subchecks_omitted += 1;
                } else {
                    self.tier2_load_header(TMP1, t);
                    self.code.emit(|e| e.tst_imm(TMP1, TAG_HEADER_MASK));
                    self.code.b_cond(Cond::Ne, fail);
                }
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_is_tuple_of_arity),
            // OTP-29.1.1.
            Tier2Test::IsTupleOfArity(arity) => {
                let (src, fact) = args[0];
                let t = self.tier2_read_reg(src, TMP1);
                self.tier2_is_boxed(fail, fact, t, stats);
                self.tier2_load_header(TMP1, t);
                self.cmp_signed(TMP1, i64::from(arity) << HEADER_ARITY_OFFS);
                self.code.b_cond(Cond::Ne, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_test_arity),
            // OTP-29.1.1.
            Tier2Test::TestArity(arity) => {
                let (src, _) = args[0];
                let t = self.tier2_read_reg(src, TMP1);
                self.tier2_load_header(TMP1, t);
                self.cmp_signed(TMP1, i64::from(arity) << HEADER_ARITY_OFFS);
                self.code.b_cond(Cond::Ne, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_is_tagged_tuple),
            // OTP-29.1.1.
            Tier2Test::IsTaggedTuple { arity, tag } => {
                let (src, fact) = args[0];
                let t = self.tier2_read_reg(src, TMP1);
                self.tier2_is_boxed(fail, fact, t, stats);
                let arity_word = u64::from(arity) << HEADER_ARITY_OFFS;
                if fact.exact_tuple_arity == Some(arity) {
                    stats.subchecks_omitted += 1;
                    self.code
                        .emit(|e| e.ldur(TMP2, t, 8 - TAG_PRIMARY_BOXED as i16));
                    self.cmp_signed(TMP2, tag as i64);
                } else {
                    self.code.emit(|e| {
                        e.and_imm(ARG1, t, !7)?;
                        e.ldp(TMP1, TMP2, ARG1, 0)
                    });
                    self.cmp_signed(TMP2, tag as i64);
                    self.code.emit(|e| {
                        e.mov_const(ARG2, arity_word)?;
                        e.ccmp_reg(TMP1, ARG2, 0, Cond::Eq)
                    });
                }
                self.code.b_cond(Cond::Ne, fail);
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
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_int_in_range),
            // OTP-29.1.1: subtracting the tagged lower bound leaves tag bits of zero exactly
            // for a small.
            Tier2Test::IsIntInRange { min, max } => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                self.sub_signed(TMP1, r, min as i64);
                if fact.always_small() {
                    stats.subchecks_omitted += 1;
                } else {
                    self.code.emit(|e| e.tst_imm(TMP1, TAG_IMMED1_MASK));
                    self.code.b_cond(Cond::Ne, fail);
                }
                if (min, max) == TIER2_FROM_ZERO {
                    // Of the smalls only the negative ones are left to find.
                    self.code.tbnz(TMP1, 63, fail);
                    return;
                }
                self.cmp_signed(TMP1, max.wrapping_sub(min) as i64);
                self.code.b_cond(Cond::Hi, fail);
            }
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_int_ge), OTP-29.1.1.
            Tier2Test::IsIntGe { min } => {
                let (src, fact) = args[0];
                let r = self.tier2_read_reg(src, TMP1);
                if fact.always_small() {
                    stats.subchecks_omitted += 1;
                    self.cmp_signed(r, min as i64);
                    self.code.b_cond(Cond::Lt, fail);
                    return;
                }
                let small = self.code.new_label();
                let next = self.code.new_label();
                if fact.always_one_of(type_id::INTEGER | type_id::ALWAYS_BOXED) {
                    stats.subchecks_omitted += 1;
                    self.tier2_is_boxed(small, fact, r, stats);
                } else {
                    self.tier2_is_small_tag(r, Cond::Eq, small);
                    self.tier2_is_boxed(fail, fact, r, stats);
                }
                self.tier2_header_tag_test(r, TAG_HEADER_MASK, TAG_HEADER_POS_BIG, fail);
                self.code.b(next);
                self.code.bind(small);
                self.cmp_signed(r, min as i64);
                self.code.b_cond(Cond::Lt, fail);
                self.code.bind(next);
            }
            Tier2Test::IsSelfExport { .. } => {
                unreachable!("emitted by emit_tier2_self_export_test")
            }
        }
    }

    /// `and TMP2, reg, #_TAG_IMMED1_MASK; cmp TMP2, #_TAG_IMMED1_SMALL; b.<cond> label`.
    fn tier2_is_small_tag(&mut self, reg: Gpr, cond: Cond, label: Label) {
        self.code.emit(|e| {
            e.and_imm(TMP2, reg, TAG_IMMED1_MASK)?;
            e.cmp_imm(TMP2, TAG_IMMED1_SMALL as u16, false)
        });
        self.code.b_cond(cond, label);
    }

    /// The immediate half of the tests of a type that is an immediate or a boxed term
    /// (`emit_is_integer`, `emit_is_pid`, `emit_is_port`): branches to `next` when `reg` has
    /// the immediate tag `tag`, to `fail` when it is neither that nor boxed, and falls through
    /// to the header test for a boxed term.
    #[allow(clippy::too_many_arguments)]
    fn tier2_small_or_boxed(
        &mut self,
        reg: Gpr,
        fact: Tier2Fact,
        immediate: u16,
        tag: u64,
        next: Label,
        fail: Label,
        stats: &mut Tier2EmitStats,
    ) {
        if fact.always_one_of(immediate | type_id::ALWAYS_BOXED) {
            // Every other type is boxed: one boxed test tells them apart.
            stats.subchecks_omitted += 1;
            self.tier2_is_boxed(next, fact, reg, stats);
        } else {
            self.code.emit(|e| {
                e.and_imm(TMP2, reg, TAG_IMMED1_MASK)?;
                e.cmp_imm(TMP2, tag as u16, false)
            });
            self.code.b_cond(Cond::Eq, next);
            self.tier2_is_boxed(fail, fact, reg, stats);
        }
    }

    /// Branches to `fail` unless the header of the boxed term `boxed` masked with `mask` is
    /// `expected`.
    fn tier2_header_tag_test(&mut self, boxed: Gpr, mask: u64, expected: u64, fail: Label) {
        self.tier2_load_header(TMP1, boxed);
        self.code.emit(|e| {
            e.and_imm(TMP1, TMP1, mask)?;
            e.cmp_imm(TMP1, expected as u16, false)
        });
        self.code.b_cond(Cond::Ne, fail);
    }
}

#[cfg(test)]
mod tests;
