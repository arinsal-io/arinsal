//! Loop-phi fixpoint propagation, simplification, and CFG cleanup.
// Anchors: V8 `maglev-known-node-aspects.h` and `lib/compiler/src/beam_ssa_type.erl`, OTP-29.1.1.

use super::{
    BlockFacts, FactStats, OperandHint, TestOutcome, apply_op_operand_facts, eval_op_result,
    eval_test, narrow_switch_default, narrow_test, switch_case_fact, try_fold_arith,
    try_fold_mul_add, try_fold_pure_bif, try_fold_switch, try_fold_unary_arith,
};
use crate::liveness::Reads;
use arinsal_opt_ir::{
    BlockId, BsSize, Const, ExitReason, FunctionIr, IrOp, ReexecId, SwitchDefault, Terminator,
    TypeFact, ValueId, ValueInfo, ValueKind,
};
use smallvec::SmallVec;
use std::collections::HashMap;

/// Runs the full type-fact fixpoint analysis, guard elimination, branch/switch folding,
/// constant folding, and CFG cleanup on any [`FunctionIr`] (including hand-built IR in unit
/// tests).
pub fn optimize_ir(func: &mut FunctionIr) -> FactStats {
    let mut stats = FactStats::default();
    for b in &func.blocks {
        for inst in &b.insts {
            if matches!(inst.op, IrOp::Guard { .. }) {
                stats.guards_before += 1;
            }
        }
    }
    run_fixpoint_and_simplify(func, &[], None, &mut stats);
    stats
}

/// Converges per-value and per-block type facts across all blocks (including loop-header phis
/// via widening + one Tarski narrowing pass), then eliminates decided guards/branches/switches,
/// folds constants, writes final facts onto `FunctionIr`, and cleans up dead blocks/edges.
#[inline(never)]
pub(crate) fn run_fixpoint_and_simplify(
    func: &mut FunctionIr,
    hints: &[OperandHint],
    literal_ty: Option<&dyn Fn(i64) -> TypeFact>,
    stats: &mut FactStats,
) {
    let n_blocks = func.blocks.len();
    let n_vals = func.values.len();
    if n_blocks == 0 {
        return;
    }

    // Index operand hints by block for O(1) lookup during transfer.
    let mut block_hints: Vec<SmallVec<[(usize, ValueId, TypeFact); 2]>> =
        vec![SmallVec::new(); n_blocks];
    for h in hints {
        if h.block.index() < n_blocks {
            block_hints[h.block.index()].push((h.inst_idx, h.value, h.fact));
        }
    }

    // Initialize base value types from existing `ValueInfo::ty` and `consts`.
    // `seed_ty` holds the sound pre-existing facts (Type chunk seeds or hand-built IR
    // preconditions) so subsequent fixpoint rounds never lose them.
    let mut seed_ty: Vec<TypeFact> = func.values.iter().map(|v| v.ty).collect();
    for &(v, c) in &func.consts {
        let cf = match c {
            Const::Literal(idx) => literal_ty.map_or(TypeFact::ANY, |f| f(idx)),
            other => TypeFact::from_const(other),
        };
        if v.index() < n_vals {
            seed_ty[v.index()] = seed_ty[v.index()].meet(cf);
        }
    }
    let mut val_ty: Vec<TypeFact> = seed_ty.clone();

    // Precompute CFG predecessors and identify back-edges (`pred >= target` in RPO).
    let mut preds: Vec<SmallVec<[usize; 2]>> = vec![SmallVec::new(); n_blocks];
    for b in &func.blocks {
        let from = b.id.index();
        b.term.for_each_succ(|s| {
            let to = s.index();
            if to < n_blocks && !preds[to].contains(&from) {
                preds[to].push(from);
            }
        });
    }

    let has_loops = func.blocks.iter().any(|b| b.is_loop_header);

    // Per-block incoming facts and per-edge outgoing facts `(pred, target) -> BlockFacts`.
    let mut block_in: Vec<BlockFacts> = vec![BlockFacts::default(); n_blocks];
    let mut edge_facts: HashMap<(usize, usize), BlockFacts> = HashMap::new();

    // Seed entry block with any pre-populated `Block::facts` (e.g. hand-built IR tests).
    for &(v, tf) in &func.blocks[0].facts {
        block_in[0].narrow(v, tf, |id| val_ty[id.index()]);
    }

    let run_one_pass = |round: usize,
                        widen_loops: bool,
                        narrowing: bool,
                        val_ty: &mut [TypeFact],
                        block_in: &mut [BlockFacts],
                        edge_facts: &mut HashMap<(usize, usize), BlockFacts>|
     -> bool {
        let mut changed = false;
        for bi in 0..n_blocks {
            let b = &func.blocks[bi];
            // 1. Compute block-entry `BlockFacts` from incoming edges, with the Type-chunk
            // operand hints of the block's infallible prefix: every entry to `bi`
            // unconditionally reaches those instructions, so their facts hold at its entry.
            // They are part of the entry state the pass compares, or a block whose hint
            // narrows its merged facts would differ from them on every pass.
            let mut next_in = block_in[bi].clone();
            if bi > 0 {
                let mut merged: Option<BlockFacts> = None;
                for &p in &preds[bi] {
                    // On the first pass at a loop header, seed strictly from entry (non-back)
                    // edges.
                    if round == 0 && b.is_loop_header && p >= bi {
                        continue;
                    }
                    let Some(ef) = edge_facts.get(&(p, bi)) else {
                        continue;
                    };
                    merged = Some(match merged {
                        None => ef.clone(),
                        Some(acc) => acc.join(ef, |id| val_ty[id.index()]),
                    });
                }
                if let Some(m) = merged {
                    next_in = if b.is_loop_header && widen_loops && !narrowing && round > 0 {
                        block_in[bi].widen(&m, |id| val_ty[id.index()])
                    } else {
                        m
                    };
                }
            }
            let infallible_prefix_end = b
                .insts
                .iter()
                .position(|inst| {
                    matches!(inst.op, IrOp::Guard { .. })
                        || (inst.op.reexec_ref().is_some()
                            && !matches!(inst.op, IrOp::CheckYield { .. }))
                        || inst.op.is_impure()
                })
                .unwrap_or(b.insts.len());
            for &(hk, hv, htf) in &block_hints[bi] {
                if hk <= infallible_prefix_end {
                    next_in.narrow(hv, htf, |id| val_ty[id.index()]);
                }
            }
            if next_in != block_in[bi] {
                block_in[bi] = next_in;
                changed = true;
            }

            // 2. Evaluate phis at block entry.
            let mut cur_facts = block_in[bi].clone();
            for phi in &b.phis {
                let mut phi_ty: Option<TypeFact> = None;
                for &(pb, pv) in &phi.inputs {
                    let pi = pb.index();
                    if round == 0 && b.is_loop_header && pi >= bi {
                        continue;
                    }
                    // Self-reference (`v = phi [entry: v0, back: v]`) contributes nothing new.
                    if pv == phi.dst {
                        continue;
                    }
                    let input_ty = match edge_facts.get(&(pi, bi)) {
                        Some(ef) => ef.get(pv, |id| val_ty[id.index()]),
                        None => val_ty[pv.index()],
                    };
                    phi_ty = Some(match phi_ty {
                        None => input_ty,
                        Some(acc) => acc.join(input_ty),
                    });
                }
                let computed = phi_ty
                    .unwrap_or(TypeFact::ANY)
                    .meet(seed_ty[phi.dst.index()]);
                let old = val_ty[phi.dst.index()];
                let next_ty = if b.is_loop_header && round > 0 {
                    if narrowing {
                        // Sound Tarski narrowing step: only tighten if `computed <= old`.
                        if computed.is_subtype_of(old) {
                            computed
                        } else {
                            old
                        }
                    } else if widen_loops {
                        old.widen(computed)
                    } else {
                        old.join(computed)
                    }
                } else {
                    computed
                };
                if next_ty != old {
                    val_ty[phi.dst.index()] = next_ty;
                    changed = true;
                }
            }

            // 3. Step through instructions in block `bi`.
            let hints_b = &block_hints[bi];
            let mut hint_cursor = 0usize;
            let is_guard_fail_term = matches!(b.term, Terminator::GuardFailBranch { .. });
            let last_idx = b.insts.len().saturating_sub(1);
            let mut fail_facts: Option<BlockFacts> = None;
            for (k, inst) in b.insts.iter().enumerate() {
                while hint_cursor < hints_b.len() && hints_b[hint_cursor].0 <= k {
                    if hints_b[hint_cursor].0 == k {
                        let (_, hv, htf) = hints_b[hint_cursor];
                        cur_facts.narrow(hv, htf, |id| val_ty[id.index()]);
                    }
                    hint_cursor += 1;
                }
                if is_guard_fail_term && k == last_idx {
                    fail_facts = Some(cur_facts.clone());
                }
                match &inst.op {
                    IrOp::Guard { test, args, .. } => {
                        let (then_f, _) =
                            narrow_test(*test, args, &cur_facts, |id| val_ty[id.index()]);
                        cur_facts = then_f;
                    }
                    op => {
                        if let Some(dst) = inst.dst {
                            let res_ty = eval_op_result(op, &cur_facts, |id| val_ty[id.index()])
                                .meet(seed_ty[dst.index()]);
                            let old = val_ty[dst.index()];
                            let next = if narrowing { res_ty.meet(old) } else { res_ty };
                            if next != old {
                                val_ty[dst.index()] = next;
                                changed = true;
                            }
                        }
                        apply_op_operand_facts(op, &mut cur_facts, |id| val_ty[id.index()]);
                    }
                }
            }
            while hint_cursor < hints_b.len() {
                let (_, hv, htf) = hints_b[hint_cursor];
                cur_facts.narrow(hv, htf, |id| val_ty[id.index()]);
                hint_cursor += 1;
            }

            // 4. Record outgoing edge facts for the block terminator.
            match &b.term {
                Terminator::Jump(t) => {
                    update_edge(edge_facts, bi, t.index(), cur_facts, &mut changed);
                }
                Terminator::Branch {
                    test,
                    args,
                    then_bb,
                    else_bb,
                } => {
                    let outcome = eval_test(*test, args, &cur_facts, |id| val_ty[id.index()]);
                    let (then_f, else_f) =
                        narrow_test(*test, args, &cur_facts, |id| val_ty[id.index()]);
                    if then_bb == else_bb {
                        let joined = then_f.join(&else_f, |id| val_ty[id.index()]);
                        update_edge(edge_facts, bi, then_bb.index(), joined, &mut changed);
                    } else {
                        if outcome != TestOutcome::AlwaysFalse {
                            update_edge(edge_facts, bi, then_bb.index(), then_f, &mut changed);
                        }
                        if outcome != TestOutcome::AlwaysTrue {
                            update_edge(edge_facts, bi, else_bb.index(), else_f, &mut changed);
                        }
                    }
                }
                Terminator::GuardFailBranch { ok_bb, fail_bb } => {
                    let ff = fail_facts.unwrap_or_else(|| cur_facts.clone());
                    // Both ways on to one block are one edge, as for a branch.
                    if ok_bb == fail_bb {
                        let joined = cur_facts.join(&ff, |id| val_ty[id.index()]);
                        update_edge(edge_facts, bi, ok_bb.index(), joined, &mut changed);
                    } else {
                        update_edge(edge_facts, bi, ok_bb.index(), cur_facts, &mut changed);
                        update_edge(edge_facts, bi, fail_bb.index(), ff, &mut changed);
                    }
                }
                Terminator::Switch {
                    src,
                    kind,
                    cases,
                    default,
                } => {
                    // Merge narrowed facts per distinct target block.
                    let mut per_target: SmallVec<[(usize, BlockFacts); 8]> = SmallVec::new();
                    let push_arm = |per_target: &mut SmallVec<[(usize, BlockFacts); 8]>,
                                    ti: usize,
                                    arm_f: BlockFacts,
                                    val_ty: &[TypeFact]| {
                        if let Some((_, existing)) = per_target.iter_mut().find(|(t, _)| *t == ti) {
                            *existing = existing.join(&arm_f, |id| val_ty[id.index()]);
                        } else {
                            per_target.push((ti, arm_f));
                        }
                    };
                    for &(c, target) in cases {
                        let cf = switch_case_fact(*kind, c);
                        let mut arm_f = cur_facts.clone();
                        arm_f.narrow(*src, cf, |id| val_ty[id.index()]);
                        push_arm(&mut per_target, target.index(), arm_f, val_ty);
                    }
                    if let SwitchDefault::Block(def_b) = default {
                        let def_f = narrow_switch_default(*src, *kind, cases, &cur_facts, |id| {
                            val_ty[id.index()]
                        });
                        push_arm(&mut per_target, def_b.index(), def_f, val_ty);
                    }
                    for (ti, arm_f) in per_target {
                        update_edge(edge_facts, bi, ti, arm_f, &mut changed);
                    }
                }
                _ => {}
            }
        }
        changed
    };

    // Phase A: iterate to a sound post-fixpoint. The blocks are in reverse postorder, so one
    // pass settles every block but the loop headers, whose facts widen from the second pass
    // on; one narrowing pass then recovers tight loop bounds (`N = 100; guard N >= 1; N - 1`).
    if has_loops {
        let mut round = 0;
        loop {
            stats.loop_fixpoint_iters += 1;
            let changed = run_one_pass(
                round,
                round >= 1,
                false,
                &mut val_ty,
                &mut block_in,
                &mut edge_facts,
            );
            if round >= 1 && !changed {
                break;
            }
            round += 1;
        }
        run_one_pass(
            round,
            false,
            true,
            &mut val_ty,
            &mut block_in,
            &mut edge_facts,
        );
    } else {
        run_one_pass(0, false, false, &mut val_ty, &mut block_in, &mut edge_facts);
    }
    drop(edge_facts);

    // Phase B: apply guard elimination, branch/switch folding, and constant folding using the
    // converged facts.
    let mut const_map: HashMap<Const, ValueId> = func.consts.iter().map(|&(v, c)| (c, v)).collect();
    let mut subst: HashMap<ValueId, ValueId> = HashMap::new();

    for bi in 0..n_blocks {
        let mut cur_facts = block_in[bi].clone();
        let hints_b = &block_hints[bi];
        let mut hint_cursor = 0usize;
        let old_insts = std::mem::take(&mut func.blocks[bi].insts);
        let mut new_insts = Vec::with_capacity(old_insts.len());
        let mut force_term: Option<Terminator> = None;
        let mut last_folded_ok = false;

        for (k, mut inst) in old_insts.into_iter().enumerate() {
            while hint_cursor < hints_b.len() && hints_b[hint_cursor].0 <= k {
                if hints_b[hint_cursor].0 == k {
                    let (_, hv, htf) = hints_b[hint_cursor];
                    let hv = resolve_subst(&subst, hv);
                    cur_facts.narrow(hv, htf, |id| val_ty[id.index()]);
                }
                hint_cursor += 1;
            }
            inst.op.for_each_use_mut(|v| *v = resolve_subst(&subst, *v));
            last_folded_ok = false;

            match &mut inst.op {
                IrOp::Guard { test, args, reexec } => {
                    match eval_test(*test, args, &cur_facts, |id| val_ty[id.index()]) {
                        TestOutcome::AlwaysTrue => {
                            stats.guards_eliminated += 1;
                            func.blocks[bi].removed_checks += 1;
                            continue;
                        }
                        TestOutcome::AlwaysFalse => {
                            stats.guards_eliminated += 1;
                            func.blocks[bi].removed_checks += 1;
                            force_term = Some(Terminator::ExitToBaseline {
                                reexec: *reexec,
                                reason: ExitReason::FunctionClause,
                            });
                            break;
                        }
                        TestOutcome::Unknown => {
                            let (then_f, _) =
                                narrow_test(*test, args, &cur_facts, |id| val_ty[id.index()]);
                            cur_facts = then_f;
                            new_insts.push(inst);
                        }
                    }
                }
                IrOp::Arith { op, lhs, rhs, .. } => {
                    if let (Some(dst), Some(c)) = (
                        inst.dst,
                        try_fold_arith(*op, *lhs, *rhs, &cur_facts, |id| val_ty[id.index()]),
                    ) {
                        let cv = get_or_add_const(func, &mut val_ty, &mut const_map, c);
                        subst.insert(dst, cv);
                        stats.constants_folded += 1;
                        func.blocks[bi].removed_checks += 1;
                        last_folded_ok = true;
                        continue;
                    }
                    apply_op_operand_facts(&inst.op, &mut cur_facts, |id| val_ty[id.index()]);
                    new_insts.push(inst);
                }
                IrOp::MulAdd {
                    lhs, rhs, addend, ..
                } => {
                    if let (Some(dst), Some(c)) = (
                        inst.dst,
                        try_fold_mul_add(*lhs, *rhs, *addend, &cur_facts, |id| val_ty[id.index()]),
                    ) {
                        let cv = get_or_add_const(func, &mut val_ty, &mut const_map, c);
                        subst.insert(dst, cv);
                        stats.constants_folded += 1;
                        func.blocks[bi].removed_checks += 1;
                        last_folded_ok = true;
                        continue;
                    }
                    apply_op_operand_facts(&inst.op, &mut cur_facts, |id| val_ty[id.index()]);
                    new_insts.push(inst);
                }
                IrOp::UnaryArith { op, src, .. } => {
                    if let (Some(dst), Some(c)) = (
                        inst.dst,
                        try_fold_unary_arith(*op, *src, &cur_facts, |id| val_ty[id.index()]),
                    ) {
                        let cv = get_or_add_const(func, &mut val_ty, &mut const_map, c);
                        subst.insert(dst, cv);
                        stats.constants_folded += 1;
                        func.blocks[bi].removed_checks += 1;
                        last_folded_ok = true;
                        continue;
                    }
                    apply_op_operand_facts(&inst.op, &mut cur_facts, |id| val_ty[id.index()]);
                    new_insts.push(inst);
                }
                IrOp::PureBif { op, args, .. } => {
                    if let (Some(dst), Some(c)) = (
                        inst.dst,
                        try_fold_pure_bif(*op, args, &cur_facts, |id| val_ty[id.index()]),
                    ) {
                        let cv = get_or_add_const(func, &mut val_ty, &mut const_map, c);
                        subst.insert(dst, cv);
                        stats.constants_folded += 1;
                        func.blocks[bi].removed_checks += 1;
                        last_folded_ok = true;
                        continue;
                    }
                    apply_op_operand_facts(&inst.op, &mut cur_facts, |id| val_ty[id.index()]);
                    new_insts.push(inst);
                }
                IrOp::BsEnsureAtLeast {
                    ctx, bits, unit, ..
                } => {
                    if cur_facts.bs_ctx(*ctx).can_satisfy(*bits, *unit) {
                        stats.guards_eliminated += 1;
                        last_folded_ok = true;
                        continue;
                    }
                    apply_op_operand_facts(&inst.op, &mut cur_facts, |id| val_ty[id.index()]);
                    new_insts.push(inst);
                }
                IrOp::BsEnsureExactly { ctx, bits, .. } => {
                    if cur_facts.bs_ctx(*ctx).can_satisfy_exact(*bits) {
                        stats.guards_eliminated += 1;
                        last_folded_ok = true;
                        continue;
                    }
                    apply_op_operand_facts(&inst.op, &mut cur_facts, |id| val_ty[id.index()]);
                    new_insts.push(inst);
                }
                IrOp::BsGetInteger {
                    ctx,
                    size: BsSize::ConstBits(bits),
                    checked,
                    reexec,
                    ..
                }
                | IrOp::BsGetBinary {
                    ctx,
                    size: BsSize::ConstBits(bits),
                    checked,
                    reexec,
                    ..
                }
                | IrOp::BsSkip {
                    ctx,
                    size: BsSize::ConstBits(bits),
                    checked,
                    reexec,
                    ..
                } => {
                    if *checked && cur_facts.bs_ctx(*ctx).can_satisfy(*bits, 1) {
                        *checked = false;
                        *reexec = None;
                        last_folded_ok = true;
                    }
                    apply_op_operand_facts(&inst.op, &mut cur_facts, |id| val_ty[id.index()]);
                    new_insts.push(inst);
                }
                _ => {
                    apply_op_operand_facts(&inst.op, &mut cur_facts, |id| val_ty[id.index()]);
                    new_insts.push(inst);
                }
            }
        }
        func.blocks[bi].insts = new_insts;

        if let Some(term) = force_term {
            func.blocks[bi].term = term;
            continue;
        }

        while hint_cursor < hints_b.len() {
            let (_, hv, htf) = hints_b[hint_cursor];
            let hv = resolve_subst(&subst, hv);
            cur_facts.narrow(hv, htf, |id| val_ty[id.index()]);
            hint_cursor += 1;
        }

        func.blocks[bi]
            .term
            .for_each_use_mut(|v| *v = resolve_subst(&subst, *v));

        match &func.blocks[bi].term {
            Terminator::GuardFailBranch { ok_bb, .. } if last_folded_ok => {
                let target = *ok_bb;
                func.blocks[bi].term = Terminator::Jump(target);
                stats.branches_folded += 1;
            }
            Terminator::Branch {
                test,
                args,
                then_bb,
                else_bb,
            } => {
                let (then_bb, else_bb) = (*then_bb, *else_bb);
                match eval_test(*test, args, &cur_facts, |id| val_ty[id.index()]) {
                    TestOutcome::AlwaysTrue => {
                        func.blocks[bi].term = Terminator::Jump(then_bb);
                        stats.branches_folded += 1;
                        func.blocks[bi].removed_checks += 1;
                    }
                    TestOutcome::AlwaysFalse => {
                        func.blocks[bi].term = Terminator::Jump(else_bb);
                        stats.branches_folded += 1;
                        func.blocks[bi].removed_checks += 1;
                    }
                    TestOutcome::Unknown => {}
                }
            }
            Terminator::Switch {
                src,
                kind,
                cases,
                default,
            } => {
                if let Some(res) =
                    try_fold_switch(*src, *kind, cases, &cur_facts, |id| val_ty[id.index()])
                {
                    let new_term = match res {
                        Ok(target) => Terminator::Jump(target),
                        Err(()) => match *default {
                            SwitchDefault::Block(b) => Terminator::Jump(b),
                            SwitchDefault::Exit(reexec) => Terminator::ExitToBaseline {
                                reexec,
                                reason: ExitReason::FunctionClause,
                            },
                        },
                    };
                    func.blocks[bi].term = new_term;
                    stats.switches_folded += 1;
                    func.blocks[bi].removed_checks += 1;
                }
            }
            _ => {}
        }
    }

    // Every read of a folded value reads the constant.
    if !subst.is_empty() {
        func.for_each_read_mut(|v| *v = resolve_subst(&subst, *v));
    }

    // Persist converged per-value and per-block facts onto `FunctionIr`.
    for (vi, &ty) in val_ty.iter().enumerate() {
        func.values[vi].ty = ty;
    }
    // A block keeps the facts of the values read from there on, and what it knows ahead of the
    // values it computes (the hints of its infallible prefix).
    let live = facts_live_in(func, &preds, &block_in);
    for ((b, facts), live) in func.blocks.iter_mut().zip(&block_in).zip(live) {
        b.facts = facts.of_values(live.into_iter().chain(b.insts.iter().filter_map(|i| i.dst)));
        b.facts.retain(|(v, tf)| *tf != val_ty[v.index()]);
    }

    cleanup_cfg(func);

    // Count final surviving `Guard` instructions.
    stats.guards_after = func
        .blocks
        .iter()
        .flat_map(|b| &b.insts)
        .filter(|i| matches!(i.op, IrOp::Guard { .. }))
        .count();
}

/// The values live into each block for an operation, a terminator or a phi that reads them where
/// a fact of them arrives: an exit passes its values on without looking at their types.
fn facts_live_in(
    func: &FunctionIr,
    preds: &[SmallVec<[usize; 2]>],
    block_in: &[BlockFacts],
) -> Vec<Vec<ValueId>> {
    let mut reads = Reads::new(func.values.len());
    let known = |v: ValueId, b: usize| block_in[b].entry(v).is_some();
    for (b, blk) in func.blocks.iter().enumerate() {
        for phi in &blk.phis {
            reads.define_phi(phi.dst, b);
            for &(p, v) in &phi.inputs {
                if known(v, p.index()) {
                    reads.read_on_edge(v, p.index());
                }
            }
        }
        let mut read = |v: ValueId| {
            if known(v, b) {
                reads.read(v, b);
            }
        };
        blk.insts.iter().for_each(|i| i.op.for_each_use(&mut read));
        blk.term.for_each_use(&mut read);
        for dst in blk.insts.iter().filter_map(|i| i.dst) {
            reads.define(dst, b);
        }
    }
    reads
        .solve(|b| preds[b].iter().copied(), func.blocks.len())
        .live_in
}

fn update_edge(
    edge_facts: &mut HashMap<(usize, usize), BlockFacts>,
    from: usize,
    to: usize,
    facts: BlockFacts,
    changed: &mut bool,
) {
    match edge_facts.get(&(from, to)) {
        Some(prev) if *prev == facts => {}
        _ => {
            edge_facts.insert((from, to), facts);
            *changed = true;
        }
    }
}

fn resolve_subst(subst: &HashMap<ValueId, ValueId>, mut v: ValueId) -> ValueId {
    while let Some(&next) = subst.get(&v) {
        if next == v {
            break;
        }
        v = next;
    }
    v
}

fn get_or_add_const(
    func: &mut FunctionIr,
    val_ty: &mut Vec<TypeFact>,
    const_map: &mut HashMap<Const, ValueId>,
    c: Const,
) -> ValueId {
    if let Some(&v) = const_map.get(&c) {
        return v;
    }
    let ty = TypeFact::from_const(c);
    let v = ValueId(func.values.len() as u32);
    func.values.push(ValueInfo {
        kind: ValueKind::Tagged,
        type_index: 0,
        ty,
    });
    val_ty.push(ty);
    func.consts.push((v, c));
    const_map.insert(c, v);
    v
}

/// Drops unreachable blocks, reorders blocks into exact RPO, prunes stale phi inputs from
/// removed edges, and compacts `FunctionIr::reexecs` if any unreachable block owned a
/// `ReexecPoint`.
pub(crate) fn cleanup_cfg(func: &mut FunctionIr) {
    let n = func.blocks.len();
    if n == 0 {
        return;
    }

    // 1. Reachability DFS and RPO order.
    let mut visited = vec![false; n];
    let mut post = Vec::with_capacity(n);
    // An explicit stack keeps a deep CFG off the compiler thread's stack.
    let succs_of = |u: usize| {
        let mut succs: SmallVec<[usize; 4]> = SmallVec::new();
        func.blocks[u].term.for_each_succ(|s| succs.push(s.index()));
        succs
    };
    visited[0] = true;
    let mut path = vec![(0usize, succs_of(0), 0usize)];
    while let Some((u, succs, next)) = path.last_mut() {
        match succs.get(*next).copied() {
            Some(s) => {
                *next += 1;
                if s < n && !visited[s] {
                    visited[s] = true;
                    path.push((s, succs_of(s), 0));
                }
            }
            None => {
                post.push(*u);
                path.pop();
            }
        }
    }
    post.reverse();

    let mut old_to_new = vec![BlockId(u32::MAX); n];
    for (new_idx, &old_idx) in post.iter().enumerate() {
        old_to_new[old_idx] = BlockId(new_idx as u32);
    }
    let remap = |b: BlockId| old_to_new[b.index()];

    // 2. Rebuild live blocks with remapped BlockIds.
    let mut new_blocks = Vec::with_capacity(post.len());
    for (new_idx, &old_idx) in post.iter().enumerate() {
        let mut blk = func.blocks[old_idx].clone();
        blk.id = BlockId(new_idx as u32);
        match &mut blk.term {
            Terminator::Jump(t) => *t = remap(*t),
            Terminator::Branch {
                then_bb, else_bb, ..
            } => {
                *then_bb = remap(*then_bb);
                *else_bb = remap(*else_bb);
            }
            Terminator::GuardFailBranch { ok_bb, fail_bb } => {
                *ok_bb = remap(*ok_bb);
                *fail_bb = remap(*fail_bb);
            }
            Terminator::Switch { cases, default, .. } => {
                for (_, t) in cases {
                    *t = remap(*t);
                }
                if let SwitchDefault::Block(t) = default {
                    *t = remap(*t);
                }
            }
            _ => {}
        }
        new_blocks.push(blk);
    }

    // 3. Compute actual live predecessor sets and prune/remap phi inputs.
    let m = new_blocks.len();
    let mut live_preds: Vec<SmallVec<[BlockId; 4]>> = vec![SmallVec::new(); m];
    for b in &new_blocks {
        b.term.for_each_succ(|s| {
            let si = s.index();
            if si < m && !live_preds[si].contains(&b.id) {
                live_preds[si].push(b.id);
            }
        });
    }
    for (bi, blk) in new_blocks.iter_mut().enumerate() {
        for phi in &mut blk.phis {
            let mut new_inputs = SmallVec::with_capacity(live_preds[bi].len());
            for &(pb, pv) in &phi.inputs {
                let np = old_to_new[pb.index()];
                if np != BlockId(u32::MAX)
                    && live_preds[bi].contains(&np)
                    && !new_inputs.iter().any(|&(ep, _)| ep == np)
                {
                    new_inputs.push((np, pv));
                }
            }
            phi.inputs = new_inputs;
        }
    }

    // 4. Compact `reexecs` if any reexec point belonged to a dropped block.
    let mut old_to_new_r = vec![ReexecId(u32::MAX); func.reexecs.len()];
    let mut new_reexecs = Vec::with_capacity(func.reexecs.len());
    let mut reexec_remapped = false;
    for (old_r, rp) in func.reexecs.iter().enumerate() {
        let nb = old_to_new[rp.block.index()];
        if nb != BlockId(u32::MAX) {
            let nr = ReexecId(new_reexecs.len() as u32);
            old_to_new_r[old_r] = nr;
            if nr.0 != old_r as u32 {
                reexec_remapped = true;
            }
            let mut nrp = rp.clone();
            nrp.id = nr;
            nrp.block = nb;
            new_reexecs.push(nrp);
        } else {
            reexec_remapped = true;
        }
    }
    if reexec_remapped {
        let map_r = |r: &mut ReexecId| *r = old_to_new_r[r.index()];
        for blk in &mut new_blocks {
            for inst in &mut blk.insts {
                // Every op that carries a point, as the IR itself lists them (the binary
                // matching ops among them), and the marker that establishes one.
                match &mut inst.op {
                    IrOp::Reexec(r) => map_r(r),
                    op => {
                        if let Some(r) = op.reexec_mut() {
                            map_r(r);
                        }
                    }
                }
            }
            if let Some(r) = blk.term.reexec_mut() {
                map_r(r);
            }
        }
    }
    func.reexecs = new_reexecs;

    if let Some(lh) = func.self_loop_head {
        let nl = old_to_new[lh.index()];
        func.self_loop_head = (nl != BlockId(u32::MAX)).then_some(nl);
    }
    func.blocks = new_blocks;
}

#[cfg(test)]
mod tests {
    use super::cleanup_cfg;
    use arinsal_opt_ir::{
        Block, BlockId, FunctionIr, IrInst, IrOp, ReexecId, ReexecKind, ReexecPoint, Terminator,
        TypeFact, ValueId, ValueInfo, ValueKind,
    };
    use smallvec::{SmallVec, smallvec};

    fn point(id: u32, block: u32, baseline_pc: u32) -> ReexecPoint {
        ReexecPoint {
            id: ReexecId(id),
            kind: ReexecKind::RegionEntry,
            block: BlockId(block),
            baseline_pc,
            fcalls_delta: 0,
            frame_size: 0,
            regs: smallvec![(0, ValueId(0))],
            cached: SmallVec::new(),
        }
    }

    fn block(id: u32, insts: Vec<IrInst>) -> Block {
        Block {
            id: BlockId(id),
            beam_label: None,
            is_loop_header: false,
            facts: SmallVec::new(),
            phis: Vec::new(),
            insts,
            term: Terminator::Return(ValueId(0)),
            removed_checks: 0,
        }
    }

    /// A dropped block's re-execution point renumbers the points after it: a binary matching
    /// op that exits to one of those must follow it to its new id, or it leaves the region
    /// with another point's state.
    #[test]
    fn cleanup_renumbers_the_point_of_a_binary_matching_op() {
        let ctx = ValueId(0);
        // Point 0 belongs to block 1, which nothing reaches; point 1 to the entry block.
        let entry = block(
            0,
            vec![
                IrInst {
                    dst: None,
                    op: IrOp::Reexec(ReexecId(1)),
                    baseline_pc: 32,
                },
                IrInst {
                    dst: None,
                    op: IrOp::BsEnsureAtLeast {
                        ctx,
                        cursor: None,
                        bits: 8,
                        unit: 1,
                        reexec: Some(ReexecId(1)),
                    },
                    baseline_pc: 32,
                },
            ],
        );
        let dead = block(
            1,
            vec![IrInst {
                dst: None,
                op: IrOp::Reexec(ReexecId(0)),
                baseline_pc: 16,
            }],
        );
        let mut ir = FunctionIr {
            module: 0,
            function: 0,
            arity: 1,
            func_label: 1,
            entry_label: 2,
            entry: BlockId(0),
            self_loop_head: None,
            cons_loop: None,
            params: vec![(0, ctx)],
            consts: Vec::new(),
            values: vec![ValueInfo {
                kind: ValueKind::Tagged,
                type_index: 0,
                ty: TypeFact::ANY,
            }],
            reexecs: vec![point(0, 1, 16), point(1, 0, 32)],
            blocks: vec![entry, dead],
        };
        cleanup_cfg(&mut ir);
        assert_eq!(ir.blocks.len(), 1);
        assert_eq!(ir.reexecs.len(), 1);
        assert_eq!(ir.reexecs[0].baseline_pc, 32);
        let ops: Vec<_> = ir.blocks[0].insts.iter().map(|i| i.op.clone()).collect();
        assert!(matches!(ops[0], IrOp::Reexec(ReexecId(0))), "{:?}", ops[0]);
        assert!(
            matches!(
                ops[1],
                IrOp::BsEnsureAtLeast {
                    reexec: Some(ReexecId(0)),
                    ..
                }
            ),
            "{:?}",
            ops[1]
        );
        assert_eq!(ir.verify(), Ok(()));
    }
}
