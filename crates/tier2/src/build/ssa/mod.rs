//! Phase 2 forward RPO SSA construction with minimal Graal-style [`ReexecPoint`] placement.

mod lower_bs;
mod lower_data;
mod lower_ops;

use super::cfg::{CfgInfo, add_x_range};
use super::decode::{Decoded, DecodedOp, Src};
use super::{BuildError, FuncHeader};
use crate::facts::{
    BlockFacts, FactStats, OperandHint, apply_op_operand_facts, cleanup_cfg, eval_op_result,
    run_fixpoint_and_simplify, type_fact_from_arg_type,
};
use crate::image::ModuleImage;
use arinsal_opt_ir::{
    Block, BlockId, Const, ExitReason, FunctionIr, IrInst, IrOp, Phi, ReexecId, ReexecKind,
    ReexecPoint, Reg, Regs, Terminator, TypeFact, ValueId, ValueInfo, ValueKind, Y0,
};
use smallvec::{SmallVec, smallvec};
use std::collections::HashMap;

#[derive(Clone)]
pub(super) struct RegState {
    x: Vec<Option<ValueId>>,
    y: Vec<Option<ValueId>>,
    pub frame_size: u16,
    pub pending_cons: Option<ValueId>,
    pub reexec: ReexecId,
    /// Heap words built (`MakeCons`, `MakeTuple`) since the re-execution point `heap_reexec`. A
    /// region advances `HTOP` only at re-execution points, so paths that meet must have built the
    /// same number of words since their common point.
    pub heap_words: u32,
    pub heap_reexec: ReexecId,
    pub facts: BlockFacts,
}

impl RegState {
    fn new(frame_size: u16, reexec: ReexecId, facts: BlockFacts) -> Self {
        Self {
            x: Vec::new(),
            y: Vec::new(),
            frame_size,
            pending_cons: None,
            reexec,
            heap_words: 0,
            heap_reexec: ReexecId(0),
            facts,
        }
    }

    /// The value of `r`, which every path here defined.
    pub fn defined_reg(&self, r: Reg) -> Result<ValueId, BuildError> {
        self.get_reg(r).ok_or(BuildError::UndefinedRegister(r))
    }

    pub fn get_reg(&self, r: Reg) -> Option<ValueId> {
        let (bank, index) = if r < Y0 {
            (&self.x, r)
        } else {
            (&self.y, r - Y0)
        };
        bank.get(index as usize).copied().flatten()
    }

    pub fn set_reg(&mut self, r: Reg, v: ValueId) {
        let (bank, index) = if r < Y0 {
            (&mut self.x, r)
        } else {
            (&mut self.y, r - Y0)
        };
        Self::set_binding(bank, index, v);
    }

    // Like the SSA bindings in OTP 29.1.1 lib/compiler/src/beam_core_to_ssa.erl (expr),
    // a predecessor only carries bindings that it could have assigned.
    fn set_binding(bank: &mut Vec<Option<ValueId>>, index: u16, value: ValueId) {
        let index = index as usize;
        if index >= bank.len() {
            bank.resize(index + 1, None);
        }
        bank[index] = Some(value);
    }

    /// The facts of the values in `live`, the registers read from here on: the ones a block that
    /// starts here keeps.
    fn live_facts(&self, live: &Regs) -> SmallVec<[(ValueId, TypeFact); 4]> {
        self.facts
            .of_values(live.iter().filter_map(|r| self.get_reg(r)))
    }

    pub fn clear_x(&mut self) {
        self.x.clear();
        self.pending_cons = None;
    }

    pub fn trim_y(&mut self, slots: u16) {
        let k = usize::from(slots).min(self.y.len());
        self.y.copy_within(k.., 0);
        self.y.truncate(self.y.len() - k);
        self.frame_size = self.frame_size.saturating_sub(slots);
    }

    pub fn clear_y(&mut self) {
        self.y.clear();
        self.frame_size = 0;
    }

    /// Heap words built since the current re-execution point.
    pub fn heap_words_since_reexec(&self) -> u32 {
        if self.heap_reexec == self.reexec {
            self.heap_words
        } else {
            0
        }
    }

    /// Records `words` heap words built at the current point.
    pub fn build_heap_words(&mut self, words: u32) {
        self.heap_words = self.heap_words_since_reexec() + words;
        self.heap_reexec = self.reexec;
    }
}

pub(super) struct IrBuilder<'a> {
    pub func: FunctionIr,
    pub image: &'a ModuleImage,
    const_map: HashMap<Const, ValueId>,
    pub reexec_frame_sizes: Vec<u16>,
    pub stats: FactStats,
    pub hints: Vec<OperandHint>,
}

impl<'a> IrBuilder<'a> {
    pub fn new(hdr: &FuncHeader, image: &'a ModuleImage) -> Self {
        Self {
            func: FunctionIr {
                module: hdr.module,
                function: hdr.function,
                arity: hdr.arity,
                func_label: hdr.func_label,
                entry_label: hdr.entry_label,
                entry: BlockId(0),
                self_loop_head: None,
                cons_loop: None,
                params: Vec::with_capacity(hdr.arity as usize),
                consts: Vec::new(),
                values: Vec::new(),
                reexecs: Vec::new(),
                blocks: Vec::new(),
            },
            image,
            const_map: HashMap::new(),
            reexec_frame_sizes: Vec::new(),
            stats: FactStats::default(),
            hints: Vec::new(),
        }
    }

    pub fn fresh_val(&mut self, kind: ValueKind, type_index: u32, ty: TypeFact) -> ValueId {
        let id = ValueId(self.func.values.len() as u32);
        self.func.values.push(ValueInfo {
            kind,
            type_index,
            ty,
        });
        id
    }

    pub fn const_val(&mut self, c: Const) -> ValueId {
        if let Some(&v) = self.const_map.get(&c) {
            return v;
        }
        let ty = match c {
            Const::Literal(idx) => self.image.literal_type(idx),
            other => TypeFact::from_const(other),
        };
        let v = self.fresh_val(ValueKind::Tagged, 0, ty);
        self.func.consts.push((v, c));
        self.const_map.insert(c, v);
        v
    }

    fn apply_type_hint(
        &mut self,
        state: &mut RegState,
        v: ValueId,
        type_index: u32,
        cur_b: BlockId,
    ) {
        if type_index == 0 {
            return;
        }
        let tf = type_fact_from_arg_type(&self.image.type_entry(type_index));
        if tf.is_any() {
            return;
        }
        self.stats.type_chunk_facts += 1;
        let blk = &self.func.blocks[cur_b.index()];
        let inst_idx = blk.insts.len();
        let in_infallible_prefix = blk.insts.iter().all(|inst| {
            !matches!(inst.op, IrOp::Guard { .. })
                && (inst.op.reexec_ref().is_none() || matches!(inst.op, IrOp::CheckYield { .. }))
                && !inst.op.is_impure()
        });
        self.hints.push(OperandHint {
            block: cur_b,
            inst_idx,
            value: v,
            fact: tf,
        });
        // If `cur_b` is the entry block (before any guard/fallible/impure op), this Type-chunk
        // fact dominates the entire function: refine `ValueInfo` directly.
        if cur_b == BlockId(0) && in_infallible_prefix {
            let info = &mut self.func.values[v.index()];
            info.ty = info.ty.meet(tf);
            if info.type_index == 0 {
                info.type_index = type_index;
            }
        } else if in_infallible_prefix {
            // Every entry to `cur_b` unconditionally reaches this instruction, so the fact
            // holds at `cur_b` entry too.
            let values = &self.func.values;
            let base = values[v.index()].ty;
            let narrowed = state.facts.get(v, |id| values[id.index()].ty).meet(tf);
            if narrowed != base {
                let bf = &mut self.func.blocks[cur_b.index()].facts;
                match bf.binary_search_by_key(&v, |&(id, _)| id) {
                    Ok(pos) => bf[pos].1 = bf[pos].1.meet(narrowed),
                    Err(pos) => bf.insert(pos, (v, narrowed)),
                }
            }
        }
        let values = &self.func.values;
        state.facts.narrow(v, tf, |id| values[id.index()].ty);
    }

    pub fn read_src(
        &mut self,
        state: &mut RegState,
        src: Src,
        cur_b: BlockId,
    ) -> Result<ValueId, BuildError> {
        match src {
            Src::Const(c) => Ok(self.const_val(c)),
            Src::Reg(reg, type_index) => self.read_typed_reg(state, reg, type_index, cur_b),
        }
    }

    /// The addend of a fused multiply and add. The loader joins the two `gc_bif`s into one
    /// `i_mul_add`, but the type erlc annotates the addend with holds at the addition: when the
    /// addend is also a factor, the annotation says what the multiplication proved by not
    /// raising. The fused operation has yet to prove it, so it is no fact before it.
    // Anchors: lib/compiler/src/beam_ssa_type.erl (infer_success_type),
    // erts/emulator/beam/jit/x86/ops.tab (i_mul_add), OTP-29.1.1.
    pub fn read_addend(
        &mut self,
        state: &mut RegState,
        src: Src,
        factors: [ValueId; 2],
        cur_b: BlockId,
    ) -> Result<ValueId, BuildError> {
        match src {
            Src::Reg(reg, _) if factors.contains(&state.defined_reg(reg)?) => {
                state.defined_reg(reg)
            }
            src => self.read_src(state, src, cur_b),
        }
    }

    pub fn read_typed_reg(
        &mut self,
        state: &mut RegState,
        reg: Reg,
        type_index: u32,
        cur_b: BlockId,
    ) -> Result<ValueId, BuildError> {
        let v = state.defined_reg(reg)?;
        self.apply_type_hint(state, v, type_index, cur_b);
        Ok(v)
    }

    pub fn new_block(&mut self, beam_label: Option<u32>, is_loop_header: bool) -> BlockId {
        let id = BlockId(self.func.blocks.len() as u32);
        self.func.blocks.push(Block {
            id,
            beam_label,
            is_loop_header,
            facts: SmallVec::new(),
            phis: Vec::new(),
            insts: Vec::new(),
            term: Terminator::Jump(id),
            removed_checks: 0,
        });
        id
    }

    pub fn emit(&mut self, block: BlockId, dst: Option<ValueId>, op: IrOp, baseline_pc: u32) {
        self.func.blocks[block.index()].insts.push(IrInst {
            dst,
            op,
            baseline_pc,
        });
    }

    /// Emits `op`, computes its result `TypeFact` on `dst`, and (when `narrow_operands` is
    /// true) narrows `state.facts` with the operand facts proven by `op` succeeding.
    pub fn emit_typed(
        &mut self,
        block: BlockId,
        dst: Option<ValueId>,
        op: IrOp,
        baseline_pc: u32,
        state: &mut RegState,
        narrow_operands: bool,
    ) {
        if let Some(d) = dst {
            let res_ty = eval_op_result(&op, &state.facts, |id| self.func.values[id.index()].ty);
            self.func.values[d.index()].ty = res_ty;
        }
        if narrow_operands {
            let values = &self.func.values;
            apply_op_operand_facts(&op, &mut state.facts, |id| values[id.index()].ty);
        }
        self.emit(block, dst, op, baseline_pc);
    }

    pub fn add_reexec(
        &mut self,
        block: BlockId,
        kind: ReexecKind,
        baseline_pc: u32,
        fcalls_delta: i32,
        state: &RegState,
        live: Regs,
    ) -> Result<ReexecId, BuildError> {
        let id = ReexecId(self.func.reexecs.len() as u32);
        let mut regs = SmallVec::new();
        for r in live.iter() {
            // The baseline reads or scans every one of them from here.
            regs.push((r, state.defined_reg(r)?));
        }
        self.reexec_frame_sizes.push(state.frame_size);
        self.func.reexecs.push(ReexecPoint {
            id,
            kind,
            block,
            baseline_pc,
            fcalls_delta,
            frame_size: state.frame_size,
            regs,
            cached: self.image.cached_at(baseline_pc).iter().copied().collect(),
        });
        self.emit(block, None, IrOp::Reexec(id), baseline_pc);
        Ok(id)
    }
}

#[derive(Clone, Copy)]
struct LoopPhi {
    phi_idx: usize,
    reg: Reg,
}

#[derive(Clone, Copy)]
pub(super) struct StepCtx {
    pub idx: usize,
    pub pc: u32,
    pub next_pc: u32,
    pub live_after: Regs,
}

pub(super) struct SsaCtx<'a> {
    pub hdr: &'a FuncHeader,
    pub decoded: &'a [Decoded],
    pub cfg: &'a CfgInfo,
    pub b: IrBuilder<'a>,
    pub cfg_to_ir: Vec<Option<BlockId>>,
    pub incoming: Vec<Vec<(BlockId, RegState)>>,
    loop_phis: Vec<Vec<LoopPhi>>,
}

impl SsaCtx<'_> {
    pub fn resolve_cfg_block(&self, label: u32) -> usize {
        let op_idx = if label == self.hdr.entry_label {
            0
        } else {
            self.cfg.label_to_idx[&label]
        };
        self.cfg.block_of(op_idx)
    }

    pub fn record_edge(
        &mut self,
        target_cfg: usize,
        from_ir: BlockId,
        st: &RegState,
    ) -> Result<(), BuildError> {
        if !self.loop_phis[target_cfg].is_empty() {
            let target_ir = self.cfg_to_ir[target_cfg].expect("target");
            for lp in &self.loop_phis[target_cfg] {
                let v = st.defined_reg(lp.reg)?;
                self.b.func.blocks[target_ir.index()].phis[lp.phi_idx]
                    .inputs
                    .push((from_ir, v));
            }
        } else {
            self.incoming[target_cfg].push((from_ir, st.clone()));
        }
        Ok(())
    }
}

#[inline(never)]
pub(super) fn build_ssa(
    hdr: &FuncHeader,
    decoded: &[Decoded],
    cfg: &CfgInfo,
    image: &ModuleImage,
) -> Result<(FunctionIr, FactStats, Vec<OperandHint>), BuildError> {
    let nb = cfg.cfg_blocks.len();
    let n = cfg.n_ops;
    let has_self_loop = cfg.has_self_loop;
    let mut b = IrBuilder::new(hdr, image);

    // Create entry parameters.
    let mut entry_state = RegState::new(0, ReexecId(0), BlockFacts::default());
    for r in 0..hdr.arity {
        let v = b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
        b.func.params.push((r, v));
        entry_state.set_reg(r, v);
    }

    let entry_pc = hdr.yield_pc.unwrap_or(decoded[0].pc);

    let mut args_live = Regs::EMPTY;
    add_x_range(&mut args_live, hdr.arity);
    let mut entry_live = cfg.live[0];
    entry_live.union(&args_live);

    // Pre-allocate IrBlockIds for reachable cfg_blocks in RPO order!
    // When `has_self_loop`, `BlockId(0)` is the entry preheader, and `rpo[0]` (cfg block 0) is
    // `BlockId(1)` (`LoopHead`).
    let mut cfg_to_ir: Vec<Option<BlockId>> = vec![None; nb];
    let preheader_id = if has_self_loop {
        let pre = b.new_block(None, false);
        let r0 = b.add_reexec(
            pre,
            ReexecKind::RegionEntry,
            entry_pc,
            0,
            &entry_state,
            args_live,
        )?;
        entry_state.reexec = r0;
        Some(pre)
    } else {
        None
    };

    for &cfg_k in &cfg.rpo {
        let start = cfg.cfg_blocks[cfg_k];
        let beam_label = if cfg_k == 0 {
            Some(hdr.entry_label)
        } else if let DecodedOp::Label(l) = decoded[start].op {
            Some(l)
        } else {
            None
        };
        let ir_b = b.new_block(beam_label, cfg.is_loop_hdr[cfg_k]);
        cfg_to_ir[cfg_k] = Some(ir_b);
    }

    if let Some(pre) = preheader_id {
        let loop_head = cfg_to_ir[0].expect("entry block");
        b.func.self_loop_head = Some(loop_head);
        b.func.blocks[pre.index()].term = Terminator::Jump(loop_head);
    }

    // Track incoming `(pred_ir_block, RegState)` per reachable cfg block.
    let mut ctx = SsaCtx {
        hdr,
        decoded,
        cfg,
        b,
        cfg_to_ir,
        incoming: vec![Vec::new(); nb],
        loop_phis: vec![Vec::new(); nb],
    };

    for &cfg_k in &cfg.rpo {
        let ir_b = ctx.cfg_to_ir[cfg_k].expect("reachable");
        let start = cfg.cfg_blocks[cfg_k];
        let end = cfg.block_end(cfg_k);
        let first_pc = decoded[start].pc;

        // 1. Construct block entry RegState & Phis + ReexecPoint if entry/loop/merge-after-effect.
        let mut state = if cfg_k == 0 && !has_self_loop {
            let mut st = entry_state.clone();
            let fcalls_delta = if hdr.yield_pc.is_some() { 1 } else { 0 };
            let r0 = ctx.b.add_reexec(
                ir_b,
                ReexecKind::RegionEntry,
                entry_pc,
                fcalls_delta,
                &st,
                entry_live,
            )?;
            st.reexec = r0;
            if hdr.yield_pc.is_some() {
                ctx.b.emit(
                    ir_b,
                    None,
                    IrOp::CheckYield {
                        cost: 1,
                        reexec: r0,
                    },
                    entry_pc,
                );
            }
            st
        } else if cfg_k == 0 && has_self_loop {
            // Self tail-call loop header: create loop Phis for X[0..arity] conservatively at ANY
            // during initial SSA construction; the post-build loop fixpoint converges them.
            let mut st = RegState::new(0, ReexecId(0), BlockFacts::default());
            let pre = preheader_id.expect("preheader");
            for r in 0..hdr.arity {
                let phi_val = ctx.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                let init_val = entry_state.get_reg(r).expect("param");
                let phi_idx = ctx.b.func.blocks[ir_b.index()].phis.len();
                ctx.b.func.blocks[ir_b.index()].phis.push(Phi {
                    dst: phi_val,
                    reg: Some(r),
                    inputs: smallvec![(pre, init_val)],
                });
                ctx.loop_phis[0].push(LoopPhi { phi_idx, reg: r });
                st.set_reg(r, phi_val);
            }
            let fcalls_delta = if hdr.yield_pc.is_some() { 1 } else { 0 };
            let r_loop = ctx.b.add_reexec(
                ir_b,
                ReexecKind::LoopHead,
                entry_pc,
                fcalls_delta,
                &st,
                entry_live,
            )?;
            st.reexec = r_loop;
            if hdr.yield_pc.is_some() {
                ctx.b.emit(
                    ir_b,
                    None,
                    IrOp::CheckYield {
                        cost: 1,
                        reexec: r_loop,
                    },
                    entry_pc,
                );
            }
            st
        } else if cfg.is_loop_hdr[cfg_k] {
            // Intra-function CFG loop header: create open Phis for all live regs & LoopHead ReexecPoint.
            if ctx.incoming[cfg_k].is_empty() {
                continue;
            }
            let preds = std::mem::take(&mut ctx.incoming[cfg_k]);
            let mut st = RegState::new(preds[0].1.frame_size, ReexecId(0), BlockFacts::default());
            for r in cfg.live[start].iter() {
                let phi_val = ctx.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                let mut inputs = SmallVec::with_capacity(preds.len() + 1);
                for (pb, ps) in &preds {
                    inputs.push((*pb, ps.defined_reg(r)?));
                }
                let phi_idx = ctx.b.func.blocks[ir_b.index()].phis.len();
                ctx.b.func.blocks[ir_b.index()].phis.push(Phi {
                    dst: phi_val,
                    reg: Some(r),
                    inputs,
                });
                ctx.loop_phis[cfg_k].push(LoopPhi { phi_idx, reg: r });
                st.set_reg(r, phi_val);
            }
            let r_loop = ctx.b.add_reexec(
                ir_b,
                ReexecKind::LoopHead,
                first_pc,
                0,
                &st,
                cfg.live[start],
            )?;
            st.reexec = r_loop;
            st
        } else {
            // Acyclic single-pred or merge block.
            if ctx.incoming[cfg_k].is_empty() {
                // Every incoming edge was folded away: dead block, dropped by `cleanup_cfg`.
                continue;
            }
            let mut preds = std::mem::take(&mut ctx.incoming[cfg_k]);
            if preds.len() == 1 {
                let (_, st) = preds.pop().expect("single incoming edge");
                ctx.b.func.blocks[ir_b.index()].facts = st.live_facts(&cfg.live[start]);
                st
            } else {
                let merged_facts = {
                    let values = &ctx.b.func.values;
                    let mut acc = preds[0].1.facts.clone();
                    for (_, ps) in &preds[1..] {
                        acc = acc.join(&ps.facts, |id| values[id.index()].ty);
                    }
                    acc
                };
                let first = &preds[0].1;
                let mut st = RegState::new(first.frame_size, first.reexec, merged_facts);
                for r in cfg.live[start].iter() {
                    let first_v = preds[0].1.defined_reg(r)?;
                    let all_same = preds[1..]
                        .iter()
                        .all(|(_, ps)| ps.get_reg(r) == Some(first_v));
                    if all_same {
                        st.set_reg(r, first_v);
                    } else {
                        let mut inputs = SmallVec::with_capacity(preds.len());
                        let mut phi_ty = TypeFact::NONE;
                        for (pb, ps) in &preds {
                            let v = ps.defined_reg(r)?;
                            let v_ty = ps.facts.get(v, |id| ctx.b.func.values[id.index()].ty);
                            phi_ty = phi_ty.join(v_ty);
                            inputs.push((*pb, v));
                        }
                        if phi_ty.is_none() {
                            phi_ty = TypeFact::ANY;
                        }
                        let phi_val = ctx.b.fresh_val(ValueKind::Tagged, 0, phi_ty);
                        ctx.b.func.blocks[ir_b.index()].phis.push(Phi {
                            dst: phi_val,
                            reg: Some(r),
                            inputs,
                        });
                        st.set_reg(r, phi_val);
                    }
                }
                ctx.b.func.blocks[ir_b.index()].facts = st.live_facts(&cfg.live[start]);
                // Check whether all predecessors share the same dominating ReexecId.
                let first_r = preds[0].1.reexec;
                let first_heap = preds[0].1.heap_words_since_reexec();
                let same_reexec = preds[1..].iter().all(|(_, ps)| {
                    ps.reexec == first_r && ps.heap_words_since_reexec() == first_heap
                });
                if same_reexec {
                    st.heap_words = first_heap;
                    st.heap_reexec = first_r;
                } else {
                    let r_merge = ctx.b.add_reexec(
                        ir_b,
                        ReexecKind::MergeAfterEffect,
                        first_pc,
                        0,
                        &st,
                        cfg.live[start],
                    )?;
                    st.reexec = r_merge;
                }
                st
            }
        };

        // 2. Lower every decoded instruction in this block.
        let mut cur_b = ir_b;
        let mut terminated = false;
        for idx in start..end {
            if terminated {
                break;
            }
            let d = &decoded[idx];
            let step = StepCtx {
                idx,
                pc: d.pc,
                next_pc: decoded.get(idx + 1).map_or(d.end_pc, |next| next.pc),
                live_after: cfg.live.get(idx + 1).copied().unwrap_or(Regs::EMPTY),
            };
            if !ctx.lower_data_op(&mut state, &mut cur_b, &mut terminated, step, &d.op)?
                && !ctx.lower_bs_op(&mut state, &mut cur_b, &mut terminated, step, &d.op)?
            {
                ctx.lower_compute_op(&mut state, &mut cur_b, &mut terminated, step, &d.op)?;
            }
        }

        if !terminated {
            if end < n {
                let next_cfg = cfg.block_of(end);
                let next_ir = ctx.cfg_to_ir[next_cfg].expect("fallthrough");
                ctx.b.func.blocks[cur_b.index()].term = Terminator::Jump(next_ir);
                ctx.record_edge(next_cfg, cur_b, &state)?;
            } else {
                ctx.b.func.blocks[cur_b.index()].term = Terminator::ExitToBaseline {
                    reexec: state.reexec,
                    reason: ExitReason::FunctionClause,
                };
            }
        }
    }

    // The lowering of an instruction adds blocks after the ones of the CFG (a guard's
    // success step, a split exit), out of the reverse postorder every later pass relies on
    // (the fact fixpoint visits blocks in index order, `FunctionIr::dominators`).
    let mut func = ctx.b.func;
    let mut hints = ctx.b.hints;
    let new_of = func.renumber_rpo();
    for hint in &mut hints {
        hint.block = new_of[hint.block.index()];
    }
    Ok((func, ctx.b.stats, hints))
}

// OTP 29.1.1 lib/compiler/src/beam_ssa_type.erl (opt_bs) operates on the SSA blocks.
// The decoded BEAM operations and register states used to construct them are now dead.
#[inline(never)]
pub(super) fn finish_ssa(
    mut func: FunctionIr,
    mut stats: FactStats,
    hints: &[OperandHint],
    image: &ModuleImage,
) -> (FunctionIr, FactStats) {
    let has_loops = func.blocks.iter().any(|blk| blk.is_loop_header);
    if has_loops {
        // Converge loop-header phis and propagate loop facts to a fixed point, then clean up.
        run_fixpoint_and_simplify(
            &mut func,
            hints,
            Some(&|idx| image.literal_type(idx)),
            &mut stats,
        );
    } else {
        cleanup_cfg(&mut func);
        stats.guards_after = func
            .blocks
            .iter()
            .flat_map(|blk| &blk.insts)
            .filter(|i| matches!(i.op, IrOp::Guard { .. }))
            .count();
    }
    // Loop-carried values defined after the iteration's exits.
    crate::self_loop::sink_loop_carried(&mut func);
    (func, stats)
}

pub(super) fn collect_x_args(
    state: &RegState,
    arity: u16,
) -> Result<SmallVec<[ValueId; 4]>, BuildError> {
    (0..arity).map(|r| state.defined_reg(r)).collect()
}

/// The operands of an `apply`: the arguments (or the argument list), the module unless the
/// call is a fun apply, and the function.
pub(super) struct ApplyArgs {
    pub args: SmallVec<[ValueId; 4]>,
    pub module: Option<ValueId>,
    pub function: ValueId,
}

pub(super) fn collect_apply_args(
    state: &RegState,
    arity: u16,
    fixed_arity: bool,
    has_module: bool,
) -> Result<ApplyArgs, BuildError> {
    let get = |r: Reg| state.defined_reg(r);
    Ok(if fixed_arity {
        ApplyArgs {
            args: collect_x_args(state, arity)?,
            module: Some(get(arity)?),
            function: get(arity + 1)?,
        }
    } else if has_module {
        ApplyArgs {
            module: Some(get(0)?),
            function: get(1)?,
            args: smallvec![get(2)?],
        }
    } else {
        ApplyArgs {
            function: get(0)?,
            args: smallvec![get(1)?],
            module: None,
        }
    })
}
