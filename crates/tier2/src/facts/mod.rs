//! Beyond erts: per-value type facts, branch narrowing, check elimination, and constant folding
//! during IR construction and loop-phi fixpoint propagation.
//!
//! A guard is removed and a branch folded only on what is certain. Facts come from dominating
//! definitions and dominating tests, never from runtime profiles or speculation, and never from
//! the module's `Type` chunk, which OTP 29.1.1 writes wrong:
//!
//! * an integer range: `beam_bounds:bounds('bor', {-17,-15}, {16,16})` is `{'-inf',-15}`, but
//!   `-17 bor 16` is -1; sums, products and negations of such a value inherit the error;
//! * a type: behind `V =:= W` both have the meet of their types (`beam_types:meet/2`). When V is a
//!   tuple or that integer and W a tuple or an integer above -15, the meet of the ranges is empty
//!   and the file says "a tuple" of an integer. The ranges of the elements of tuples and lists do
//!   the same: when V is `{-1}` or an atom, the file can say "an atom" of the tuple.
//!
//! The file does not say which entries are concerned. erts leaves out checks by them, and some
//! results and answers of its code follow from them. There the region leaves for the baseline if
//! an entry is wrong (`leaves_below_zero` in `build/ssa/lower_ops.rs`, `build/ssa/claims.rs`):
//! every value of a region is the baseline's, and it goes no way that the baseline does not go.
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

use arinsal_opt_ir::{BsCtxInfo, TypeFact, ValueId};
use smallvec::SmallVec;

mod bif_types;
mod eval;
mod fixpoint;
mod fold;
mod id_map;

#[cfg(test)]
pub(crate) use bif_types::ubif2mfa;
pub use eval::{eval_test, narrow_test};
pub use fixpoint::optimize_ir;
pub(crate) use fixpoint::{cleanup_cfg, run_fixpoint_and_simplify};
pub use fold::{
    apply_op_operand_facts, eval_op_result, narrow_switch_default, switch_case_fact,
    try_fold_arith, try_fold_mul_add, try_fold_pure_bif, try_fold_switch, try_fold_unary_arith,
};
use id_map::IdMap;
pub(crate) use id_map::IdSet;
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

/// What is known at one point of the function: the facts (`ValueId -> TypeFact`) strictly more
/// specific than `values[v].ty`, and the state of the binary match contexts
/// (`ValueId -> BsCtxInfo`). The points of a function share what they have in common ([`IdMap`]).
// Anchor: V8 `maglev-known-node-aspects.h` (KnownNodeAspects).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockFacts {
    entries: IdMap<TypeFact>,
    bs_ctx: IdMap<BsCtxInfo>,
}

impl BlockFacts {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.bs_ctx.is_empty()
    }

    /// Visits the facts in the order of their values.
    pub fn for_each_entry(&self, mut f: impl FnMut(ValueId, TypeFact)) {
        self.entries.for_each(|v, &tf| f(v, tf));
    }

    /// Returns the flow-sensitive [`BsCtxInfo`] for match context `v` (`BsCtxInfo::ANY` if unknown).
    #[inline]
    pub fn bs_ctx(&self, v: ValueId) -> BsCtxInfo {
        self.bs_ctx.get(v).copied().unwrap_or(BsCtxInfo::ANY)
    }

    /// Sets the flow-sensitive [`BsCtxInfo`] for match context `v` (replacing any prior state).
    pub fn set_bs_ctx(&mut self, v: ValueId, info: BsCtxInfo) {
        if info.is_any() {
            self.bs_ctx.remove(v);
        } else {
            self.bs_ctx.insert(v, info);
        }
    }

    /// The fact of `v` here, if it says more than the type of `v` everywhere.
    pub fn entry(&self, v: ValueId) -> Option<TypeFact> {
        self.entries.get(v).copied()
    }

    /// Returns the active [`TypeFact`] for `v` in this block, falling back to `base_ty(v)`.
    #[inline]
    pub fn get(&self, v: ValueId, base_ty: impl Fn(ValueId) -> TypeFact) -> TypeFact {
        self.entry(v).unwrap_or_else(|| base_ty(v))
    }

    /// Narrows `v` in this block by meeting with `fact`. Returns `true` if `v`'s fact changed.
    pub fn narrow(
        &mut self,
        v: ValueId,
        fact: TypeFact,
        base_ty: impl Fn(ValueId) -> TypeFact,
    ) -> bool {
        let base = base_ty(v);
        let old = self.entry(v);
        let met = old.unwrap_or(base).meet(fact);
        if met == old.unwrap_or(base) {
            return false;
        }
        if met == base {
            self.entries.remove(v);
        } else {
            self.entries.insert(v, met);
        }
        true
    }

    /// Lattice join of two predecessor block-exit fact maps.
    ///
    /// A value absent from one predecessor defaults to `base_ty(v)`, so joining with it yields
    /// `base_ty(v)` (not narrowed). Hence only values present in BOTH maps can remain narrowed.
    pub fn join(&self, other: &Self, base_ty: impl Fn(ValueId) -> TypeFact) -> Self {
        Self {
            entries: self.entries.intersect(&other.entries, |v, a, b| {
                Some(a.join(*b)).filter(|joined| *joined != base_ty(v))
            }),
            bs_ctx: self.bs_ctx.intersect(&other.bs_ctx, |_, a, b| {
                Some(a.join(*b)).filter(|j| !j.is_any())
            }),
        }
    }

    /// Loop-header widening of `self` (previous iteration) with `next`.
    pub fn widen(&self, next: &Self, base_ty: impl Fn(ValueId) -> TypeFact) -> Self {
        Self {
            entries: self.entries.intersect(&next.entries, |v, a, b| {
                Some(a.widen(*b)).filter(|widened| *widened != base_ty(v))
            }),
            bs_ctx: self.bs_ctx.intersect(&next.bs_ctx, |_, a, b| {
                Some(a.widen(*b)).filter(|w| !w.is_any())
            }),
        }
    }

    /// The facts of `values`, in the compact `Block::facts` representation.
    pub fn of_values(
        &self,
        values: impl IntoIterator<Item = ValueId>,
    ) -> SmallVec<[(ValueId, TypeFact); 4]> {
        let mut facts: SmallVec<[(ValueId, TypeFact); 4]> = values
            .into_iter()
            .filter_map(|v| Some((v, self.entry(v)?)))
            .collect();
        facts.sort_unstable_by_key(|&(v, _)| v);
        facts.dedup_by_key(|&mut (v, _)| v);
        facts
    }
}
