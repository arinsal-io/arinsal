//! Beyond erts: per-value type facts, branch narrowing, check elimination, and constant folding
//! during IR construction and loop-phi fixpoint propagation.
//!
//! Every removed guard or folded branch is strictly exact: facts come only from dominating
//! definitions, dominating tests/guards, and the module's verified BEAM `Type` chunk — never
//! from runtime profiles or speculation.
//!
//! Loop headers: during initial SSA construction (`build_ssa`), loop phis start conservatively
//! at [`TypeFact::ANY`] so no guard inside a loop is dropped before the back-edge is known.
//! Immediately after construction (or on hand-built IR via [`optimize_ir`]),
//! [`run_fixpoint_and_simplify`] seeds each loop header from its entry edges and iterates to a
//! sound post-fixpoint using Cousot-Cousot widening on integer ranges (bounded at 8 rounds,
//! falling back to `ANY` if unconverged), followed by one Tarski narrowing pass to recover
//! tight loop bounds before committing any guard elimination or constant folding.
// Anchors: V8 `src/maglev/maglev-known-node-aspects.h` (per-block narrowed aspects, merge by
// join); OTP `lib/compiler/src/beam_ssa_type.erl`, `lib/compiler/src/beam_types.erl`,
// `lib/compiler/src/beam_bounds.erl`; erts `erts/emulator/beam/jit/beam_jit_types.hpp` and
// `beam_jit_common.hpp`, OTP-29.1.1.

use arinsal_beamasm::common::types::ArgType;
use arinsal_opt_ir::{
    AtomInfo, BsCtxInfo, ConsTail, IntRange, TupleInfo, TypeFact, ValueId, type_bits,
};
use smallvec::SmallVec;

mod bif_types;
mod eval;
mod fixpoint;
mod fold;

#[cfg(test)]
pub(crate) use bif_types::ubif2mfa;
pub use eval::{eval_test, narrow_test};
pub use fixpoint::optimize_ir;
pub(crate) use fixpoint::{cleanup_cfg, run_fixpoint_and_simplify};
pub(crate) use fold::OperandHint;
pub use fold::{
    apply_op_operand_facts, eval_op_result, narrow_switch_default, switch_case_fact,
    try_fold_arith, try_fold_mul_add, try_fold_pure_bif, try_fold_switch, try_fold_unary_arith,
};
/// Statistics collected by type-fact propagation, guard elimination, and constant folding.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FactStats {
    /// Total `IrOp::Guard` instructions before elimination.
    pub guards_before: usize,
    /// Remaining `IrOp::Guard` instructions after elimination.
    pub guards_after: usize,
    /// `IrOp::Guard` instructions eliminated (`AlwaysTrue` dropped or `AlwaysFalse` exited).
    pub guards_eliminated: usize,
    /// Conditional `Terminator::Branch` terminators folded to `Jump`.
    pub branches_folded: usize,
    /// `Terminator::Switch` (`select_*`) terminators folded to `Jump`/`ExitToBaseline`.
    pub switches_folded: usize,
    /// Arithmetic/bitwise/comparison/BIF instructions folded to constants.
    pub constants_folded: usize,
    /// Non-trivial `Type` chunk operand facts applied from `ModuleImage::types`.
    pub type_chunk_facts: usize,
    /// Number of loop-fixpoint iterations executed.
    pub loop_fixpoint_iters: usize,
}

/// Outcome of statically evaluating a [`TestOp`] against dominating type facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestOutcome {
    AlwaysTrue,
    AlwaysFalse,
    Unknown,
}

/// Per-block narrowed facts (`ValueId -> TypeFact`) strictly more specific than `values[v].ty`,
/// plus flow-sensitive binary match-context state (`ValueId -> BsCtxInfo`). Stored sorted by
/// `ValueId` for deterministic O(n + m) lattice joins.
// Anchor: V8 `maglev-known-node-aspects.h` (KnownNodeAspects).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockFacts {
    entries: Vec<(ValueId, TypeFact)>,
    bs_ctx: Vec<(ValueId, BsCtxInfo)>,
}

impl BlockFacts {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.bs_ctx.is_empty()
    }

    #[inline]
    pub fn entries(&self) -> &[(ValueId, TypeFact)] {
        &self.entries
    }

    /// Returns the flow-sensitive [`BsCtxInfo`] for match context `v` (`BsCtxInfo::ANY` if unknown).
    #[inline]
    pub fn bs_ctx(&self, v: ValueId) -> BsCtxInfo {
        match self.bs_ctx.binary_search_by_key(&v, |&(id, _)| id) {
            Ok(idx) => self.bs_ctx[idx].1,
            Err(_) => BsCtxInfo::ANY,
        }
    }

    /// Sets the flow-sensitive [`BsCtxInfo`] for match context `v` (replacing any prior state).
    pub fn set_bs_ctx(&mut self, v: ValueId, info: BsCtxInfo) {
        match self.bs_ctx.binary_search_by_key(&v, |&(id, _)| id) {
            Ok(idx) => {
                if info.is_any() {
                    self.bs_ctx.remove(idx);
                } else {
                    self.bs_ctx[idx].1 = info;
                }
            }
            Err(idx) => {
                if !info.is_any() {
                    self.bs_ctx.insert(idx, (v, info));
                }
            }
        }
    }

    /// Returns the active [`TypeFact`] for `v` in this block, falling back to `base_ty(v)`.
    #[inline]
    pub fn get(&self, v: ValueId, base_ty: impl Fn(ValueId) -> TypeFact) -> TypeFact {
        match self.entries.binary_search_by_key(&v, |&(id, _)| id) {
            Ok(idx) => self.entries[idx].1,
            Err(_) => base_ty(v),
        }
    }

    /// Narrows `v` in this block by meeting with `fact`. Returns `true` if `v`'s fact changed.
    pub fn narrow(
        &mut self,
        v: ValueId,
        fact: TypeFact,
        base_ty: impl Fn(ValueId) -> TypeFact,
    ) -> bool {
        let base = base_ty(v);
        match self.entries.binary_search_by_key(&v, |&(id, _)| id) {
            Ok(idx) => {
                let old = self.entries[idx].1;
                let met = old.meet(fact);
                if met == old {
                    return false;
                }
                if met == base {
                    self.entries.remove(idx);
                } else {
                    self.entries[idx].1 = met;
                }
                true
            }
            Err(idx) => {
                let met = base.meet(fact);
                if met == base {
                    return false;
                }
                self.entries.insert(idx, (v, met));
                true
            }
        }
    }

    /// Lattice join of two predecessor block-exit fact maps.
    ///
    /// A value absent from one predecessor defaults to `base_ty(v)`, so joining with it yields
    /// `base_ty(v)` (not narrowed). Hence only values present in BOTH maps can remain narrowed.
    pub fn join(&self, other: &Self, base_ty: impl Fn(ValueId) -> TypeFact) -> Self {
        let mut out = Vec::new();
        let (mut i, mut j) = (0, 0);
        let a = &self.entries;
        let b = &other.entries;
        while i < a.len() && j < b.len() {
            match a[i].0.cmp(&b[j].0) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    let v = a[i].0;
                    let joined = a[i].1.join(b[j].1);
                    if joined != base_ty(v) {
                        out.push((v, joined));
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        let mut bs_out = Vec::new();
        let (mut bi, mut bj) = (0, 0);
        let ba = &self.bs_ctx;
        let bb = &other.bs_ctx;
        while bi < ba.len() && bj < bb.len() {
            match ba[bi].0.cmp(&bb[bj].0) {
                std::cmp::Ordering::Less => bi += 1,
                std::cmp::Ordering::Greater => bj += 1,
                std::cmp::Ordering::Equal => {
                    let joined = ba[bi].1.join(bb[bj].1);
                    if !joined.is_any() {
                        bs_out.push((ba[bi].0, joined));
                    }
                    bi += 1;
                    bj += 1;
                }
            }
        }
        Self {
            entries: out,
            bs_ctx: bs_out,
        }
    }

    /// Loop-header widening of `self` (previous iteration) with `next`.
    pub fn widen(&self, next: &Self, base_ty: impl Fn(ValueId) -> TypeFact) -> Self {
        let mut out = Vec::new();
        let (mut i, mut j) = (0, 0);
        let a = &self.entries;
        let b = &next.entries;
        while i < a.len() && j < b.len() {
            match a[i].0.cmp(&b[j].0) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    let v = a[i].0;
                    let widened = a[i].1.widen(b[j].1);
                    if widened != base_ty(v) {
                        out.push((v, widened));
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        let mut bs_out = Vec::new();
        let (mut bi, mut bj) = (0, 0);
        let ba = &self.bs_ctx;
        let bb = &next.bs_ctx;
        while bi < ba.len() && bj < bb.len() {
            match ba[bi].0.cmp(&bb[bj].0) {
                std::cmp::Ordering::Less => bi += 1,
                std::cmp::Ordering::Greater => bj += 1,
                std::cmp::Ordering::Equal => {
                    let widened = ba[bi].1.widen(bb[bj].1);
                    if !widened.is_any() {
                        bs_out.push((ba[bi].0, widened));
                    }
                    bi += 1;
                    bj += 1;
                }
            }
        }
        Self {
            entries: out,
            bs_ctx: bs_out,
        }
    }

    /// Converts to the compact `Block::facts` representation.
    pub fn to_block_facts(&self) -> SmallVec<[(ValueId, TypeFact); 4]> {
        self.entries.iter().copied().collect()
    }
}

/// Converts a BEAM `Type` chunk entry (`ArgType`, ported from `BeamArgType`) to [`TypeFact`].
// Anchor: `erts/emulator/beam/jit/beam_jit_types.hpp` (BeamArgType) and
// `lib/compiler/src/beam_types.erl` (`encode_ext`), OTP-29.1.1.
pub fn type_fact_from_arg_type(entry: &ArgType) -> TypeFact {
    let mut bits = entry.union_bits & type_bits::ANY;
    if bits == 0 {
        return TypeFact::NONE;
    }
    let int_range = if bits & type_bits::INTEGER != 0 {
        match IntRange::new(entry.min, entry.max) {
            Some(r) => r,
            None => {
                bits &= !type_bits::INTEGER;
                IntRange::ANY
            }
        }
    } else {
        IntRange::ANY
    };
    let bitstring_unit = if bits & type_bits::BITSTRING != 0 {
        entry.unit.max(1)
    } else {
        1
    };
    TypeFact {
        bits,
        int_range,
        atom: AtomInfo::Any,
        tuple: TupleInfo::ANY,
        cons_tail: ConsTail::Any,
        bitstring_unit,
        fun_arity: None,
    }
    .normalize()
}
