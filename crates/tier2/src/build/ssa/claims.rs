//! Tests and BIFs whose outcome the baseline takes from a claim of the `Type` chunk.
//!
//! The baseline does not only leave out checks by the chunk: it answers some tests by it. A bignum
//! that is claimed to be at most -7 is less than every small integer without a look at its sign,
//! and a tuple that is claimed to be an atom or a map is a map because it is boxed. Such a claim
//! can be wrong ([`crate::facts`]), for a value of any type: the compiler finds `{V}` and `{W}`
//! disjoint when the ranges of `V` and `W` are, and drops the tuple from the type of both. A
//! region that found the right answer there would go a way that this program never goes in erl,
//! whose code then relies on the same claim.
//!
//! There is one rule. Where the baseline reads a claim to give an answer, the region tests that
//! the value has one of the claimed types ([`SsaCtx::leaves_if_among`]), and that it is small
//! where that is claimed, and leaves for the baseline if not. No case depends on how a claim can
//! become wrong. A test that only the wrong value of one outcome concerns stands on the way of
//! that outcome.
//!
//! Not covered is what erl computes from a word that is no pointer, or from outside of a term.
// Anchors: erts/emulator/beam/jit/{x86,arm}/instr_common.cpp (emit_is_lt, emit_is_ge,
// emit_is_in_range, emit_is_atom, emit_is_integer, emit_is_nil, emit_i_is_tuple, emit_is_eq_exact
// and others), instr_guard_bifs.cpp (emit_bif_is_eq_ne_exact, emit_bif_is_ge_lt,
// emit_bif_min_max, emit_bif_element, emit_bif_and and others), arm/instr_select.cpp
// (emit_select_untag, emit_i_jump_on_val) and beam_asm.hpp (emit_is_unequal_based_on_tags,
// emit_are_both_immediate), OTP-29.1.1.

use super::{RegState, SsaCtx};
use crate::build::decode::{self, Src};
use crate::facts::{TestOutcome, eval_test, narrow_test};
use arinsal_beamasm::common::types::{ArgType, type_id};
use arinsal_beamops::bif_id;
use arinsal_opt_ir::{
    BlockId, Const, ExitReason, IrOp, PureBifOp, SwitchKind, Terminator, TestOp, TypeFact, ValueId,
    type_bits,
};
use arinsal_term::{MAX_SMALL, MIN_SMALL};
use smallvec::{SmallVec, smallvec};

// A union of the chunk is a set of `type_bits` as it is.
const _: () = {
    assert!(type_id::ATOM == type_bits::ATOM && type_id::BITSTRING == type_bits::BITSTRING);
    assert!(type_id::CONS == type_bits::CONS && type_id::FLOAT == type_bits::FLOAT);
    assert!(type_id::FUN == type_bits::FUN && type_id::INTEGER == type_bits::INTEGER);
    assert!(type_id::MAP == type_bits::MAP && type_id::NIL == type_bits::NIL);
    assert!(type_id::PID == type_bits::PID && type_id::PORT == type_bits::PORT);
    assert!(type_id::REFERENCE == type_bits::REFERENCE && type_id::TUPLE == type_bits::TUPLE);
    assert!(type_id::RECORD == type_bits::RECORD && type_id::ANY == type_bits::ANY);
};

/// The types of which every immediate is a small integer.
const SMALL_OR_BOXED: u16 = type_id::INTEGER | type_id::ALWAYS_BOXED;

/// `always_one_of`, `exact_type`.
fn within(union: u16, types: u16) -> bool {
    union & !types == 0
}

fn small(bound: Option<i64>) -> bool {
    bound.is_some_and(|b| (MIN_SMALL..=MAX_SMALL).contains(&b))
}

/// `always_small` of a register.
fn always_small(ty: ArgType) -> bool {
    within(ty.union_bits, type_id::INTEGER) && small(ty.min) && small(ty.max)
}

/// `always_immediate`.
fn always_immediate(ty: ArgType) -> bool {
    within(ty.union_bits, type_id::ALWAYS_IMMEDIATE) || always_small(ty)
}

/// `exact_type<Integer>` with `hasLowerBound` or `hasUpperBound`: the sign of a bignum is claimed.
fn bounded(ty: ArgType) -> bool {
    within(ty.union_bits, type_id::INTEGER) && (ty.min.is_some() || ty.max.is_some())
}

/// Whether the baseline may answer "true" for a value that has not the type of `test`, because the
/// value is claimed to have one of `union`: it looks at the primary tag alone.
fn true_by_tag(test: TestOp, union: u16) -> bool {
    let boxed = union & type_id::MAYBE_BOXED;
    let or_boxed = |immediate: u16| within(union, immediate | type_id::ALWAYS_BOXED);
    match test {
        TestOp::IsAtom => cfg!(target_arch = "x86_64") && or_boxed(type_id::ATOM),
        TestOp::IsNil => cfg!(target_arch = "aarch64") && within(union, type_bits::LIST),
        TestOp::IsInteger => or_boxed(type_id::INTEGER) || boxed == type_id::INTEGER,
        TestOp::IsNumber => or_boxed(type_id::INTEGER) || boxed == type_id::NUMBER,
        TestOp::IsPid => or_boxed(type_id::PID) || boxed == type_id::PID,
        TestOp::IsPort => or_boxed(type_id::PORT) || boxed == type_id::PORT,
        TestOp::IsTuple => boxed == type_id::TUPLE,
        TestOp::IsFloat => boxed == type_id::FLOAT,
        TestOp::IsMap => boxed == type_id::MAP,
        TestOp::IsReference => boxed == type_id::REFERENCE,
        TestOp::IsFunction => boxed == type_id::FUN,
        TestOp::IsBinary | TestOp::IsBitstr => boxed == type_id::BITSTRING,
        _ => false,
    }
}

/// The tests that are true together for exactly the values of `types`; none for a native record,
/// which no instruction tests.
fn tests_of(types: u16) -> Option<SmallVec<[TestOp; 8]>> {
    if types & type_bits::RECORD != 0 {
        return None;
    }
    let mut tests = SmallVec::new();
    let mut rest = types;
    for (bits, test) in [
        (type_bits::NUMBER, TestOp::IsNumber),
        (type_bits::LIST, TestOp::IsList),
        (type_bits::INTEGER, TestOp::IsInteger),
        (type_bits::ATOM, TestOp::IsAtom),
        (type_bits::CONS, TestOp::IsNonemptyList),
        (type_bits::NIL, TestOp::IsNil),
        (type_bits::TUPLE, TestOp::IsTuple),
        (type_bits::BITSTRING, TestOp::IsBitstr),
        (type_bits::MAP, TestOp::IsMap),
        (type_bits::FLOAT, TestOp::IsFloat),
        (type_bits::FUN, TestOp::IsFunction),
        (type_bits::PID, TestOp::IsPid),
        (type_bits::PORT, TestOp::IsPort),
        (type_bits::REFERENCE, TestOp::IsReference),
    ] {
        if rest & bits == bits {
            tests.push(test);
            rest &= !bits;
        }
    }
    Some(tests)
}

impl SsaCtx<'_> {
    /// What the chunk claims for a register operand.
    fn claim(&self, src: Src) -> Option<ArgType> {
        match src {
            Src::Reg(_, type_index) => Some(self.b.image.type_entry(type_index)),
            Src::Const(_) => None,
        }
    }

    /// `getTypeUnion`: a claim of a register, the type of a constant.
    fn type_union(&self, src: Src, v: ValueId) -> u16 {
        self.claim(src)
            .map_or(self.b.func.values[v.index()].ty.bits, |ty| ty.union_bits)
    }

    fn outcome(&self, state: &RegState, test: TestOp, v: ValueId) -> TestOutcome {
        let values = &self.b.func.values;
        eval_test(test, &[v], &state.facts, |id| values[id.index()].ty)
    }

    /// Leaves for the baseline where an operand of `test` is not what its claim says and the
    /// baseline answers by it, whatever the outcome. Returns whether that is always so.
    pub(super) fn leaves_before_test(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        pc: u32,
        test: TestOp,
        srcs: &[Src],
        vals: &[ValueId],
    ) -> bool {
        match test {
            TestOp::IsLt | TestOp::IsGe => self.leaves_before_order(state, cur_b, pc, srcs, vals),
            TestOp::IsEqExact | TestOp::IsNeExact => {
                self.leaves_before_equality(state, cur_b, pc, srcs, vals)
            }
            // Two immediates that differ are unequal: a float that is claimed to be one is equal to
            // no integer (`emit_are_both_immediate`).
            TestOp::IsEq | TestOp::IsNe => {
                self.leaves_before_word(state, cur_b, pc, srcs, vals) == Some(true)
            }
            // A bignum that is claimed to be an immediate is no integer.
            TestOp::IsInteger => match self.claim(srcs[0]) {
                Some(ty) if always_immediate(ty) => {
                    self.leaves_unless_claimed(state, cur_b, pc, vals[0], ty)
                }
                _ => false,
            },
            // An immediate or a list that is claimed to be small or boxed is compared as a small.
            TestOp::IsIntGe { .. } => match self.claim(srcs[0]) {
                Some(ty) if within(ty.union_bits, SMALL_OR_BOXED) => {
                    self.leaves_if_among(state, cur_b, pc, vals[0], !ty.union_bits, ty.union_bits)
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// [`Self::leaves_before_test`] for a BIF.
    pub(super) fn leaves_before_bif(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        pc: u32,
        bif: PureBifOp,
        srcs: &[Src],
        vals: &[ValueId],
    ) -> bool {
        match bif {
            PureBifOp::Min | PureBifOp::Max | PureBifOp::IsLt | PureBifOp::IsGe => {
                self.leaves_before_order(state, cur_b, pc, srcs, vals)
            }
            PureBifOp::IsEqExact | PureBifOp::IsNeExact => {
                !self.known_immediate(state, srcs, vals)
                    && self.leaves_before_word(state, cur_b, pc, srcs, vals) == Some(true)
            }
            _ => false,
        }
    }

    /// A comparison by order: the words are compared where the claims say that an operand is
    /// small, or small if it is not boxed; a bignum is compared by its claimed sign.
    fn leaves_before_order(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        pc: u32,
        srcs: &[Src],
        vals: &[ValueId],
    ) -> bool {
        let claims: SmallVec<[Option<ArgType>; 2]> = srcs.iter().map(|&s| self.claim(s)).collect();
        let by_box = srcs
            .iter()
            .zip(vals)
            .all(|(&s, &v)| within(self.type_union(s, v), SMALL_OR_BOXED));
        for (i, &v) in vals.iter().enumerate() {
            let Some(ty) = claims[i] else { continue };
            let other_small = match claims[1 - i] {
                Some(other) => always_small(other),
                None => matches!(srcs[1 - i], Src::Const(Const::Immed(_))),
            };
            let leaves = if always_small(ty) || (bounded(ty) && other_small) {
                self.leaves_unless(
                    state,
                    *cur_b,
                    pc,
                    TestOp::IsSmall,
                    v,
                    ExitReason::WrongClaim,
                )
            } else {
                by_box && self.leaves_if_among(state, cur_b, pc, v, !ty.union_bits, ty.union_bits)
            };
            if leaves {
                return true;
            }
        }
        false
    }

    /// Two terms are equal by their words when one of them is an immediate, whatever the claims.
    fn known_immediate(&self, state: &RegState, srcs: &[Src], vals: &[ValueId]) -> bool {
        srcs.iter()
            .any(|s| matches!(s, Src::Const(Const::Immed(_))))
            || vals.iter().any(|&v| {
                [TestOp::IsSmall, TestOp::IsAtom, TestOp::IsNil]
                    .iter()
                    .any(|&t| self.outcome(state, t, v) == TestOutcome::AlwaysTrue)
            })
    }

    /// Equality by the words where an operand is claimed to be an immediate: none if none is.
    fn leaves_before_word(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        pc: u32,
        srcs: &[Src],
        vals: &[ValueId],
    ) -> Option<bool> {
        for (&src, &v) in srcs.iter().zip(vals) {
            if let Some(ty) = self.claim(src).filter(|&ty| always_immediate(ty)) {
                return Some(self.leaves_unless_claimed(state, cur_b, pc, v, ty));
            }
        }
        None
    }

    /// `=:=` and `=/=` as tests: by the words, then by the primary tags as far as the claims leave
    /// them open (`emit_is_unequal_based_on_tags`), then by the words behind the headers of two
    /// numbers. The baseline reads the claim of one operand for each.
    fn leaves_before_equality(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        pc: u32,
        srcs: &[Src],
        vals: &[ValueId],
    ) -> bool {
        if self.known_immediate(state, srcs, vals) {
            return false;
        }
        if let Some(leaves) = self.leaves_before_word(state, cur_b, pc, srcs, vals) {
            return leaves;
        }
        let unions = [
            self.type_union(srcs[0], vals[0]),
            self.type_union(srcs[1], vals[1]),
        ];
        // The empty bitstring is found by its size, which is a digit of a bignum.
        for i in 0..2 {
            if matches!(srcs[1 - i], Src::Const(_))
                && unions[1 - i] == type_id::BITSTRING
                && unions[i] & type_id::MAYBE_BOXED == type_id::BITSTRING
                && self.leaves_if_among(state, cur_b, pc, vals[i], !unions[i], unions[i])
            {
                return true;
            }
        }
        // Two numbers are compared word by word.
        let number = |u: u16| within(u, type_id::NUMBER);
        if let Some(i) = [0, 1].into_iter().find(|&i| number(unions[i])) {
            // One of two that claim it is enough: the one that is known to be a number.
            let i = match number(unions[1 - i]) {
                true if self.outcome(state, TestOp::IsNumber, vals[1 - i])
                    == TestOutcome::AlwaysTrue =>
                {
                    1 - i
                }
                _ => i,
            };
            if self.leaves_if_among(state, cur_b, pc, vals[i], !unions[i], unions[i]) {
                return true;
            }
        }
        if unions[0] == unions[1] && unions[0].is_power_of_two() {
            return false;
        }
        // Which operand decides what `emit_is_unequal_based_on_tags` tests, and the types it must
        // not have then.
        let lacks = |types: u16| (0..2).find(|&i| unions[i] & types == 0);
        let of = |types: u16| (0..2).find(|&i| within(unions[i], types));
        if let Some(i) = of(type_id::ALWAYS_BOXED) {
            self.leaves_if_among(state, cur_b, pc, vals[i], type_id::CONS, unions[i])
        } else if let Some(i) = of(type_id::CONS) {
            self.leaves_if_among(state, cur_b, pc, vals[i], !type_id::CONS, unions[i])
        } else if let Some(i) = lacks(type_id::CONS) {
            self.leaves_if_among(state, cur_b, pc, vals[i], type_id::CONS, unions[i])
        } else if let Some(i) = lacks(type_id::MAYBE_BOXED) {
            self.leaves_if_among(state, cur_b, pc, vals[i], !unions[i], unions[i])
        } else {
            false
        }
    }

    /// The way to `fail` where `test` is false for `v`: over a test that leaves for the baseline if
    /// the claim for `v` is wrong and the baseline answers `test` by it. `state` is the one on this
    /// way. Returns the block the way starts with, and the one it reaches `fail` from: `from` where
    /// `fail` follows it at once, none if it always leaves.
    pub(super) fn way_if_false(
        &mut self,
        state: &mut RegState,
        from: BlockId,
        pc: u32,
        test: TestOp,
        operand: (Src, ValueId),
        fail: BlockId,
    ) -> (BlockId, Option<BlockId>) {
        let read = self
            .claim(operand.0)
            .is_some_and(|ty| true_by_tag(test, ty.union_bits));
        let operands: &[(Src, ValueId)] = if read { &[operand] } else { &[] };
        self.way_if_claimed(state, from, pc, operands, fail)
    }

    /// [`Self::way_if_false`] where `element/2` fails: the baseline takes an index and a tuple
    /// without a test. The other BIFs that read a claim run in the baseline only.
    pub(super) fn way_if_bif_fails(
        &mut self,
        state: &mut RegState,
        from: BlockId,
        pc: u32,
        bif: PureBifOp,
        (srcs, vals): (&[Src], &[ValueId]),
        fail: BlockId,
    ) -> (BlockId, Option<BlockId>) {
        let read: SmallVec<[(Src, ValueId); 2]> = srcs
            .iter()
            .copied()
            .zip(vals.iter().copied())
            .enumerate()
            .filter(|&(i, (src, _))| {
                self.claim(src).is_some_and(|ty| {
                    let types = match bif {
                        PureBifOp::Element if i == 0 => type_id::INTEGER,
                        PureBifOp::Element => type_id::TUPLE,
                        _ => return false,
                    };
                    within(ty.union_bits, types)
                })
            })
            .map(|(_, operand)| operand)
            .collect();
        self.way_if_claimed(state, from, pc, &read, fail)
    }

    /// [`Self::way_if_false`] where `and/2` or `or/2` fails: on arm64 the baseline tests the bits
    /// above those of `true` alone when both operands are claimed to be atoms.
    pub(super) fn way_if_guard_bif_fails(
        &mut self,
        state: &mut RegState,
        from: BlockId,
        pc: u32,
        bif_fn: u64,
        (srcs, vals): (&[Src], &[ValueId]),
        fail: BlockId,
    ) -> (BlockId, Option<BlockId>) {
        let read: SmallVec<[(Src, ValueId); 2]> = if cfg!(target_arch = "aarch64")
            && [bif_id("and_2"), bif_id("or_2")]
                .iter()
                .any(|&id| decode::bif_fn(id) == bif_fn)
        {
            srcs.iter().copied().zip(vals.iter().copied()).collect()
        } else {
            SmallVec::new()
        };
        let atoms = read
            .iter()
            .all(|&(s, v)| within(self.type_union(s, v), type_id::ATOM));
        self.way_if_claimed(state, from, pc, if atoms { &read } else { &[] }, fail)
    }

    /// [`Self::way_if_false`] for the default of a switch: on arm64 the baseline leaves out the tag
    /// test of what is claimed to have the type of the cases, and shifts the tag away.
    pub(super) fn way_to_default(
        &mut self,
        state: &mut RegState,
        from: BlockId,
        pc: u32,
        (kind, cases): (SwitchKind, &[(Const, u32)]),
        operand: (Src, ValueId),
        fail: BlockId,
    ) -> (BlockId, Option<BlockId>) {
        let cases = cases.first().map(|&(c, _)| TypeFact::from_const(c).bits);
        let read = cfg!(target_arch = "aarch64")
            && self.claim(operand.0).is_some_and(|ty| match kind {
                SwitchKind::JumpOnVal { .. } => always_small(ty),
                SwitchKind::Val => {
                    always_small(ty) && cases == Some(type_bits::INTEGER)
                        || within(ty.union_bits, type_id::ATOM) && cases == Some(type_bits::ATOM)
                }
                SwitchKind::TupleArity => false,
            });
        let operands: &[(Src, ValueId)] = if read { &[operand] } else { &[] };
        self.way_if_claimed(state, from, pc, operands, fail)
    }

    /// The way to `to` over a test of the claim of each of `operands`.
    fn way_if_claimed(
        &mut self,
        state: &mut RegState,
        from: BlockId,
        pc: u32,
        operands: &[(Src, ValueId)],
        to: BlockId,
    ) -> (BlockId, Option<BlockId>) {
        let open: SmallVec<[(ValueId, ArgType); 2]> = operands
            .iter()
            .filter_map(|&(src, v)| Some((v, self.claim(src)?)))
            .filter(|&(v, ty)| !self.has_claimed_type(state, v, ty))
            .collect();
        if open.is_empty() {
            return (to, Some(from));
        }
        let way = self.b.new_block(None, false);
        let mut at = way;
        for (v, ty) in open {
            if self.leaves_unless_claimed(state, &mut at, pc, v, ty) {
                return (way, None);
            }
        }
        self.b.func.blocks[at.index()].term = Terminator::Jump(to);
        (way, Some(at))
    }

    fn types_of(&self, state: &RegState, v: ValueId) -> u16 {
        let values = &self.b.func.values;
        state.facts.get(v, |id| values[id.index()].ty).bits
    }

    fn has_claimed_type(&self, state: &RegState, v: ValueId, ty: ArgType) -> bool {
        within(self.types_of(state, v), ty.union_bits)
            && (!always_small(ty)
                || self.outcome(state, TestOp::IsSmall, v) == TestOutcome::AlwaysTrue)
    }

    /// Leaves for the baseline if `v` is not of a type that `ty` allows, or not small where `ty`
    /// says so. Returns whether that is always so.
    fn leaves_unless_claimed(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        pc: u32,
        v: ValueId,
        ty: ArgType,
    ) -> bool {
        if always_small(ty) {
            self.leaves_unless(
                state,
                *cur_b,
                pc,
                TestOp::IsSmall,
                v,
                ExitReason::WrongClaim,
            )
        } else {
            self.leaves_if_among(state, cur_b, pc, v, !ty.union_bits, ty.union_bits)
        }
    }

    /// Leaves for the baseline if `v` has one of the types `wrong` that are not in `claimed`.
    /// Returns whether that is always so. It may leave for every type that is not in `claimed`,
    /// and tests for the side with fewer types.
    fn leaves_if_among(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        pc: u32,
        v: ValueId,
        wrong: u16,
        claimed: u16,
    ) -> bool {
        let possible = self.types_of(state, v);
        let wrong = wrong & !claimed & possible;
        if wrong == 0 {
            return false;
        }
        let right = tests_of(possible & claimed);
        match tests_of(wrong) {
            Some(tests) if right.as_ref().is_none_or(|r| tests.len() < r.len()) => tests
                .iter()
                .any(|&test| self.leaves_if(state, cur_b, test, v)),
            _ => {
                let right = right.expect("a native record is claimed or not");
                self.leaves_unless_one_of(state, cur_b, pc, v, &right)
            }
        }
    }

    /// Leaves for the baseline unless one of `tests` is true for `v`. Returns whether that is
    /// always so.
    fn leaves_unless_one_of(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        pc: u32,
        v: ValueId,
        tests: &[TestOp],
    ) -> bool {
        let Some((&last, others)) = tests.split_last() else {
            self.b.func.blocks[cur_b.index()].term = Terminator::ExitToBaseline {
                reexec: state.reexec,
                reason: ExitReason::WrongClaim,
            };
            return true;
        };
        if others.is_empty() {
            return self.leaves_unless(state, *cur_b, pc, last, v, ExitReason::WrongClaim);
        }
        let next = self.b.new_block(None, false);
        for &test in others {
            let other = self.b.new_block(None, false);
            self.b.func.blocks[cur_b.index()].term = Terminator::Branch {
                test,
                args: smallvec![v],
                then_bb: next,
                else_bb: other,
            };
            *cur_b = other;
        }
        let guard = IrOp::Guard {
            test: last,
            args: smallvec![v],
            reexec: state.reexec,
            reason: ExitReason::WrongClaim,
        };
        self.b.emit(*cur_b, None, guard, pc);
        self.b.func.blocks[cur_b.index()].term = Terminator::Jump(next);
        *cur_b = next;
        false
    }

    /// Ends `cur_b` with a test that leaves for the baseline if `test` is true for `v`, and goes on
    /// in a new block. Returns whether it always is.
    fn leaves_if(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        test: TestOp,
        v: ValueId,
    ) -> bool {
        let leave = Terminator::ExitToBaseline {
            reexec: state.reexec,
            reason: ExitReason::WrongClaim,
        };
        match self.outcome(state, test, v) {
            TestOutcome::AlwaysFalse => false,
            TestOutcome::AlwaysTrue => {
                self.b.func.blocks[cur_b.index()].term = leave;
                true
            }
            TestOutcome::Unknown => {
                let values = &self.b.func.values;
                state.facts = narrow_test(test, &[v], &state.facts, |id| values[id.index()].ty).1;
                let exit = self.b.new_block(None, false);
                self.b.func.blocks[exit.index()].term = leave;
                let next = self.b.new_block(None, false);
                self.b.func.blocks[cur_b.index()].term = Terminator::Branch {
                    test,
                    args: smallvec![v],
                    then_bb: exit,
                    else_bb: next,
                };
                *cur_b = next;
                false
            }
        }
    }

    /// Lets the baseline go on from the re-execution point if `test` is false for `v`. Returns
    /// whether it always is.
    pub(super) fn leaves_unless(
        &mut self,
        state: &mut RegState,
        cur_b: BlockId,
        pc: u32,
        test: TestOp,
        v: ValueId,
        reason: ExitReason,
    ) -> bool {
        match self.outcome(state, test, v) {
            TestOutcome::AlwaysTrue => false,
            TestOutcome::AlwaysFalse => {
                self.b.func.blocks[cur_b.index()].term = Terminator::ExitToBaseline {
                    reexec: state.reexec,
                    reason,
                };
                true
            }
            TestOutcome::Unknown => {
                let values = &self.b.func.values;
                state.facts = narrow_test(test, &[v], &state.facts, |id| values[id.index()].ty).0;
                let guard = IrOp::Guard {
                    test,
                    args: smallvec![v],
                    reexec: state.reexec,
                    reason,
                };
                self.b.emit(cur_b, None, guard, pc);
                false
            }
        }
    }
}
