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
    /// An instruction that collects with its own live count scans an X register that the point
    /// it runs from does not name: whatever the region left there.
    UnnamedRoot {
        reexec: ReexecId,
        reg: Reg,
    },
}

impl FunctionIr {
    /// Verifies structural integrity, SSA dominance, re-execution point dominance, that no loop
    /// reads what only its entry may read, and that no impure instruction intervenes between a
    /// re-execution point and any guard referring to it. Every pass is followed by it, in every
    /// build: a broken function keeps its baseline code.
    #[inline(never)]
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

        let dom = self.dominators();
        // The heads through which each value enters a loop as the input of a head phi. Past the
        // head the register the phi stands for holds another value in each iteration, so the
        // value itself is out of reach of the baseline code there. Dominance does not see this:
        // what is defined before the loop dominates all of it.
        let mut enters: Vec<(ValueId, usize)> = Vec::new();
        for b in self.blocks.iter().filter(|b| !b.phis.is_empty()) {
            let h = b.id.index();
            let back = |p: usize| dom.dominates(h, p);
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
                if dom.dominates(h, use_b) {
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
                dom.dominates(def_b, use_b)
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
                    dom.dominates(rb, use_b)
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
            let mut point = None;
            for (k, inst) in b.insts.iter().enumerate() {
                if let IrOp::Reexec(rid) = inst.op {
                    point = Some(rid);
                }
                if let (&IrOp::BsCreateBin { live, .. }, Some(reexec)) = (&inst.op, point) {
                    let regs = &self.reexecs[reexec.index()].regs;
                    if let Some(reg) = (0..live).find(|&x| regs.iter().all(|&(r, _)| r != x)) {
                        return Err(VerifyError::UnnamedRoot { reexec, reg });
                    }
                }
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

        self.verify_points(&preds)
    }

    /// The point a block leaves with on its ordinary edges, and on the fail edge of a block
    /// ending in a guard BIF: a failing BIF has built nothing, so that edge leaves with the
    /// state from before it. `None`: something impure ran since the last point.
    fn points_after(
        &self,
        block: usize,
        mut cur: Option<ReexecId>,
    ) -> (Option<ReexecId>, Option<ReexecId>) {
        let b = &self.blocks[block];
        let mut before_last = cur;
        for inst in &b.insts {
            before_last = cur;
            match &inst.op {
                IrOp::Reexec(rid) => cur = Some(*rid),
                op if op.is_impure() => cur = None,
                _ => {}
            }
        }
        (cur, before_last)
    }

    /// Verifies the StateSplit invariant: on every path to a guard, the last impure instruction
    /// comes before the re-execution point the guard refers to. A block is entered with a point
    /// only if every edge into it, back edges included, brings that point.
    fn verify_points(&self, preds: &[Vec<BlockId>]) -> Result<(), VerifyError> {
        let n = self.blocks.len();
        // `None`: no path to the block was seen yet.
        let mut entry: Vec<Option<Option<ReexecId>>> = vec![None; n];
        entry[0] = Some(None);
        let mut out: Vec<Option<(Option<ReexecId>, Option<ReexecId>)>> = vec![None; n];
        out[0] = Some(self.points_after(0, None));
        // Every entry only goes from unseen to a point to no point, so this ends.
        loop {
            let mut changed = false;
            for bi in 1..n {
                let mut agreed: Option<Option<ReexecId>> = None;
                for &p in &preds[bi] {
                    let Some((end, fail)) = out[p.index()] else {
                        continue;
                    };
                    let brings = match self.blocks[p.index()].term {
                        Terminator::GuardFailBranch { ok_bb, fail_bb }
                            if fail_bb.index() == bi && ok_bb.index() != bi =>
                        {
                            fail
                        }
                        _ => end,
                    };
                    agreed = Some(match agreed {
                        Some(prev) if prev != brings => None,
                        _ => brings,
                    });
                }
                if agreed != entry[bi] {
                    entry[bi] = agreed;
                    out[bi] = agreed.map(|cur| self.points_after(bi, cur));
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for b in &self.blocks {
            // No path leads to the block: it has no state to rebuild.
            let Some(mut cur) = entry[b.id.index()] else {
                continue;
            };
            let check = |cur: Option<ReexecId>, rid: ReexecId, guard_inst: usize| {
                if cur == Some(rid) {
                    return Ok(());
                }
                Err(VerifyError::ImpureBetweenReexecAndGuard {
                    reexec: rid,
                    guard_block: b.id,
                    guard_inst,
                })
            };
            for (k, inst) in b.insts.iter().enumerate() {
                if let IrOp::Reexec(rid) = inst.op {
                    cur = Some(rid);
                    continue;
                }
                // A guard on an impure op itself (e.g. GuardBif) exits before the op completes.
                if let Some(rid) = inst.op.reexec_ref() {
                    check(cur, rid, k)?;
                }
                if inst.op.is_impure() {
                    cur = None;
                }
            }
            if let Some(rid) = b.term.reexec_ref() {
                check(cur, rid, b.insts.len())?;
            }
        }
        Ok(())
    }
}
