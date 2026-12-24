//! The verifier of the IR: what holds between any two passes.
// Anchor: lib/compiler/src/beam_ssa_lint.erl (the checks between the SSA passes), OTP-29.1.1.

use crate::ir::{BlockId, FunctionIr, IrOp, ReexecId, Terminator, ValueId};
use crate::reg::Reg;

/// Verification failure found by [`FunctionIr::verify`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifyError {
    EmptyBlocks,
    BlockIdMismatch {
        index: usize,
        id: BlockId,
    },
    InvalidBlock {
        from: BlockId,
        target: BlockId,
    },
    InvalidValue {
        at: BlockId,
        value: ValueId,
    },
    InvalidReexec {
        at: BlockId,
        reexec: ReexecId,
    },
    PhiPredecessorMismatch {
        block: BlockId,
        phi: ValueId,
    },
    ValueDoesNotDominate {
        value: ValueId,
        def_block: BlockId,
        use_block: BlockId,
    },
    ReexecDoesNotDominate {
        reexec: ReexecId,
        reexec_block: BlockId,
        use_block: BlockId,
    },
    /// A value has two definitions.
    DefinedTwice {
        value: ValueId,
        at: BlockId,
    },
    /// A phi reads two values on the edge from one predecessor.
    PhiInputTwice {
        block: BlockId,
        phi: ValueId,
        from: BlockId,
    },
    /// Inside a loop, a value the loop's head merges into a phi is read as it was at the
    /// loop's entry: the value of the first iteration in every iteration.
    LoopEntryValueRead {
        value: ValueId,
        head: BlockId,
        use_block: BlockId,
    },
    /// The point is not established by exactly one marker, in the block it names.
    ReexecMisplaced {
        reexec: ReexecId,
        at: BlockId,
    },
    /// The point has two values for one register.
    ReexecRegisterTwice {
        reexec: ReexecId,
        reg: Reg,
    },
    ImpureBetweenReexecAndGuard {
        reexec: ReexecId,
        guard_block: BlockId,
        guard_inst: usize,
    },
}

impl FunctionIr {
    /// Verifies structural integrity, SSA dominance, re-execution point dominance, that no loop
    /// reads what only its entry may read, and that no impure instruction intervenes between a
    /// re-execution point and any guard referring to it. Every pass is followed by it, in every
    /// build: a broken function keeps its baseline code.
    pub fn verify(&self) -> Result<(), VerifyError> {
        let n = self.blocks.len();
        if n == 0 {
            return Err(VerifyError::EmptyBlocks);
        }
        for (i, b) in self.blocks.iter().enumerate() {
            if b.id.index() != i {
                return Err(VerifyError::BlockIdMismatch { index: i, id: b.id });
            }
        }
        // Predecessors and successor validity.
        let mut preds: Vec<Vec<BlockId>> = vec![Vec::new(); n];
        for b in &self.blocks {
            let mut bad = None;
            b.term.for_each_succ(|s| {
                if s.index() >= n {
                    bad = Some(s);
                } else {
                    preds[s.index()].push(b.id);
                }
            });
            if let Some(target) = bad {
                return Err(VerifyError::InvalidBlock { from: b.id, target });
            }
        }

        // Value definition sites: `(block_idx, inst_order)` where entry params/consts have
        // `(0, 0)`, phis have `(b, 0)`, inst `k` has `(b, k + 1)`.
        let mut val_def: Vec<Option<(usize, usize)>> = vec![None; self.values.len()];
        let mut define = |value: ValueId, at: usize, ord: usize| {
            let block = BlockId(at as u32);
            match val_def.get_mut(value.index()) {
                None => Err(VerifyError::InvalidValue { at: block, value }),
                Some(Some(_)) => Err(VerifyError::DefinedTwice { value, at: block }),
                Some(def) => {
                    *def = Some((at, ord));
                    Ok(())
                }
            }
        };
        for &(_, v) in &self.params {
            define(v, 0, 0)?;
        }
        for &(v, _) in &self.consts {
            define(v, 0, 0)?;
        }
        // Reexec establishment sites: `(block_idx, inst_idx)`.
        let mut reexec_pos: Vec<Option<(usize, usize)>> = vec![None; self.reexecs.len()];
        for b in &self.blocks {
            let bi = b.id.index();
            for phi in &b.phis {
                define(phi.dst, bi, 0)?;
            }
            for (k, inst) in b.insts.iter().enumerate() {
                if let Some(dst) = inst.dst {
                    define(dst, bi, k + 1)?;
                }
                if let IrOp::Reexec(rid) = inst.op {
                    if rid.index() >= reexec_pos.len() {
                        return Err(VerifyError::InvalidReexec {
                            at: b.id,
                            reexec: rid,
                        });
                    }
                    let point = &self.reexecs[rid.index()];
                    if reexec_pos[rid.index()].is_some() || point.id != rid || point.block != b.id {
                        return Err(VerifyError::ReexecMisplaced {
                            reexec: rid,
                            at: b.id,
                        });
                    }
                    reexec_pos[rid.index()] = Some((bi, k));
                    for (i, &(reg, _)) in point.regs.iter().enumerate() {
                        if point.regs[..i].iter().any(|&(r, _)| r == reg) {
                            return Err(VerifyError::ReexecRegisterTwice { reexec: rid, reg });
                        }
                    }
                }
            }
        }

        let idom = self.dominators();
        // The heads through which each value enters a loop as the input of a head phi. Past the
        // head the register the phi stands for holds another value in each iteration, so the
        // value itself is out of reach of the baseline code there. Dominance does not see this:
        // what is defined before the loop dominates all of it.
        let mut enters: Vec<(ValueId, usize)> = Vec::new();
        for b in self.blocks.iter().filter(|b| !b.phis.is_empty()) {
            let h = b.id.index();
            let back = |p: usize| Self::dominates(&idom, h, p);
            if !preds[h].iter().any(|p| back(p.index())) {
                continue;
            }
            for phi in &b.phis {
                for &(p, v) in &phi.inputs {
                    if p.index() < n && !back(p.index()) && !enters.contains(&(v, h)) {
                        enters.push((v, h));
                    }
                }
            }
        }
        enters.retain(|&(v, _)| self.consts.iter().all(|&(c, _)| c != v));
        enters.sort_unstable();
        let check_val_dom = |v: ValueId, use_b: usize, use_ord: usize| -> Result<(), VerifyError> {
            let first = enters.partition_point(|&(e, _)| e < v);
            for &(_, h) in enters[first..].iter().take_while(|&&(e, _)| e == v) {
                if Self::dominates(&idom, h, use_b) {
                    return Err(VerifyError::LoopEntryValueRead {
                        value: v,
                        head: BlockId(h as u32),
                        use_block: BlockId(use_b as u32),
                    });
                }
            }
            let Some(&(def_b, def_ord)) = val_def.get(v.index()).and_then(Option::as_ref) else {
                return Err(VerifyError::InvalidValue {
                    at: BlockId(use_b as u32),
                    value: v,
                });
            };
            let ok = if def_b == use_b {
                def_ord <= use_ord
            } else {
                Self::dominates(&idom, def_b, use_b)
            };
            if !ok {
                return Err(VerifyError::ValueDoesNotDominate {
                    value: v,
                    def_block: BlockId(def_b as u32),
                    use_block: BlockId(use_b as u32),
                });
            }
            Ok(())
        };

        let check_reexec_dom =
            |rid: ReexecId, use_b: usize, use_k: usize| -> Result<(), VerifyError> {
                let Some(&(rb, rk)) = reexec_pos.get(rid.index()).and_then(Option::as_ref) else {
                    return Err(VerifyError::InvalidReexec {
                        at: BlockId(use_b as u32),
                        reexec: rid,
                    });
                };
                let ok = if rb == use_b {
                    rk <= use_k
                } else {
                    Self::dominates(&idom, rb, use_b)
                };
                if !ok {
                    return Err(VerifyError::ReexecDoesNotDominate {
                        reexec: rid,
                        reexec_block: BlockId(rb as u32),
                        use_block: BlockId(use_b as u32),
                    });
                }
                Ok(())
            };

        // Verify phis, inst uses, terminator uses, and reexec dominance.
        for b in &self.blocks {
            let bi = b.id.index();
            let mut expected_preds = preds[bi].clone();
            expected_preds.sort_unstable();
            expected_preds.dedup();
            for phi in &b.phis {
                let mut got_preds: Vec<BlockId> = phi.inputs.iter().map(|&(p, _)| p).collect();
                got_preds.sort_unstable();
                got_preds.dedup();
                if got_preds != expected_preds {
                    return Err(VerifyError::PhiPredecessorMismatch {
                        block: b.id,
                        phi: phi.dst,
                    });
                }
                for (i, &(p, v)) in phi.inputs.iter().enumerate() {
                    if phi.inputs[..i].iter().any(|&(q, _)| q == p) {
                        return Err(VerifyError::PhiInputTwice {
                            block: b.id,
                            phi: phi.dst,
                            from: p,
                        });
                    }
                    let p_end = self.blocks[p.index()].insts.len() + 1;
                    check_val_dom(v, p.index(), p_end)?;
                }
            }
            for (k, inst) in b.insts.iter().enumerate() {
                let mut err = None;
                inst.op.for_each_use(|v| {
                    if err.is_none() {
                        err = check_val_dom(v, bi, k).err();
                    }
                });
                if let Some(e) = err {
                    return Err(e);
                }
                if let Some(rid) = inst.op.reexec_ref() {
                    check_reexec_dom(rid, bi, k)?;
                }
                if let IrOp::Reexec(rid) = inst.op {
                    let rp = &self.reexecs[rid.index()];
                    for &(_, v) in &rp.regs {
                        check_val_dom(v, bi, k)?;
                    }
                }
            }
            let end_ord = b.insts.len() + 1;
            // A fact may be of a value the block defines.
            for &(v, _) in &b.facts {
                check_val_dom(v, bi, end_ord)?;
            }
            let mut err = None;
            b.term.for_each_use(|v| {
                if err.is_none() {
                    err = check_val_dom(v, bi, end_ord).err();
                }
            });
            if let Some(e) = err {
                return Err(e);
            }
            if let Some(rid) = b.term.reexec_ref() {
                check_reexec_dom(rid, bi, b.insts.len())?;
            }
        }

        // Verify the StateSplit invariant: tracking the active ReexecId along every CFG path,
        // no impure instruction intervenes between a ReexecPoint and a guard referring to it.
        // At every block entry, all predecessors must agree unless the block starts with a new
        // Reexec marker.
        let mut out_reexec: Vec<Option<ReexecId>> = vec![None; n];
        // The fail edge of a block ending in a guard BIF: a failing BIF has built nothing, so
        // that edge leaves with the state from before it.
        let mut fail_out: Vec<Option<ReexecId>> = vec![None; n];
        let mut in_reexec: Vec<Option<ReexecId>> = vec![None; n];
        for b in &self.blocks {
            let bi = b.id.index();
            let mut cur = if bi == 0 {
                None
            } else {
                let mut agreed: Option<ReexecId> = None;
                let mut conflict = false;
                for &p in &preds[bi] {
                    let out = match self.blocks[p.index()].term {
                        Terminator::GuardFailBranch { ok_bb, fail_bb }
                            if fail_bb == b.id && ok_bb != b.id =>
                        {
                            fail_out[p.index()]
                        }
                        _ => out_reexec[p.index()],
                    };
                    if let Some(r) = out {
                        match agreed {
                            None => agreed = Some(r),
                            Some(prev) if prev != r => conflict = true,
                            _ => {}
                        }
                    }
                }
                if conflict { None } else { agreed }
            };
            in_reexec[bi] = cur;
            let mut dirty = false;
            let last = b.insts.len().wrapping_sub(1);
            for (k, inst) in b.insts.iter().enumerate() {
                if k == last && matches!(b.term, Terminator::GuardFailBranch { .. }) {
                    fail_out[bi] = if dirty { None } else { cur };
                }
                match &inst.op {
                    IrOp::Reexec(rid) => {
                        cur = Some(*rid);
                        dirty = false;
                    }
                    op if op.is_impure() => {
                        // A guard on the impure op itself (e.g. GuardBif) executes before the
                        // impure op completes, so check before setting dirty.
                        if let Some(rid) = op.reexec_ref()
                            && (dirty || cur != Some(rid))
                        {
                            return Err(VerifyError::ImpureBetweenReexecAndGuard {
                                reexec: rid,
                                guard_block: b.id,
                                guard_inst: k,
                            });
                        }
                        dirty = true;
                    }
                    op => {
                        if let Some(rid) = op.reexec_ref()
                            && (dirty || cur != Some(rid))
                        {
                            return Err(VerifyError::ImpureBetweenReexecAndGuard {
                                reexec: rid,
                                guard_block: b.id,
                                guard_inst: k,
                            });
                        }
                    }
                }
            }
            if let Some(rid) = b.term.reexec_ref()
                && (dirty || cur != Some(rid))
            {
                return Err(VerifyError::ImpureBetweenReexecAndGuard {
                    reexec: rid,
                    guard_block: b.id,
                    guard_inst: b.insts.len(),
                });
            }
            out_reexec[bi] = if dirty { None } else { cur };
        }

        Ok(())
    }
}
