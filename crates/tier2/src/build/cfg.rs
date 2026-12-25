//! Phase 1 CFG construction, Reverse Post-Order (RPO), loop-header detection,
//! exact backward liveness over X and Y registers, and final IR block RPO ordering.

use super::decode::{Decoded, DecodedBsSize, DecodedOp, Src};
use super::{BuildError, FuncHeader};
use arinsal_opt_ir::Regs;
use smallvec::SmallVec;
use std::collections::HashMap;

pub(super) struct CfgInfo {
    /// The op index of each label of the body: every fail and case label the body uses is one
    /// (`build_cfg` rejects a function with another).
    pub label_to_idx: HashMap<u32, usize>,
    pub has_self_loop: bool,
    pub cfg_blocks: Vec<usize>,
    pub rpo: Vec<usize>,
    pub is_loop_hdr: Vec<bool>,
    pub live: Vec<Regs>,
    pub n_ops: usize,
}

impl CfgInfo {
    pub fn block_of(&self, op_idx: usize) -> usize {
        self.cfg_blocks.partition_point(|&s| s <= op_idx) - 1
    }

    pub fn block_end(&self, cfg_k: usize) -> usize {
        self.cfg_blocks
            .get(cfg_k + 1)
            .copied()
            .unwrap_or(self.n_ops)
    }
}

#[inline(never)]
pub(super) fn build_cfg(decoded: &[Decoded], hdr: &FuncHeader) -> Result<CfgInfo, BuildError> {
    // Map BEAM labels defined in this function to their decoded op index.
    let mut label_to_idx: HashMap<u32, usize> = HashMap::new();
    for (idx, d) in decoded.iter().enumerate() {
        if let DecodedOp::Label(l) = d.op {
            label_to_idx.insert(l, idx);
        }
    }

    // Detect self tail calls (`i_call_only entry_label` or `i_call_last entry_label, D`, and
    // `i_call_ext_only`/`i_call_ext_last` through the function's own export).
    let has_self_loop = decoded.iter().any(|d| {
        matches!(
            d.op,
            DecodedOp::TailCallLocal { target, .. } if target == hdr.entry_label
        ) || matches!(d.op, DecodedOp::Jump(l) if l == hdr.entry_label)
            || is_self_ext_call(&d.op, hdr)
    });

    // Resolve label target -> `Option<usize>` (`None` = func_info, `Some(0)` for self loop).
    let resolve = |l: u32| -> Result<Option<usize>, BuildError> {
        if l == hdr.func_label {
            Ok(None)
        } else if l == hdr.entry_label {
            Ok(Some(0))
        } else {
            label_to_idx
                .get(&l)
                .copied()
                .map(Some)
                .ok_or(BuildError::ForeignLabel(l))
        }
    };

    // A fail label is a label of the body: only a jump or a self call re-enters the function at
    // its entry, where the self loop head charges the reduction the entry's yield test does.
    let resolve_fail = |l: u32| -> Result<Option<usize>, BuildError> {
        if l == hdr.entry_label {
            Err(BuildError::ForeignLabel(l))
        } else {
            resolve(l)
        }
    };

    // Build per-instruction successor lists.
    let n = decoded.len();
    let mut succs: Vec<DecSuccs> = Vec::with_capacity(n);
    for (i, d) in decoded.iter().enumerate() {
        let mut s = DecSuccs::new();
        if dec_falls_through(&d.op) && i + 1 < n {
            s.push(Some(i + 1));
        }
        match &d.op {
            DecodedOp::Test { fail, .. } => {
                s.push(resolve_fail(*fail)?);
            }
            DecodedOp::Jump(l) => {
                s.push(resolve(*l)?);
            }
            DecodedOp::Switch { fail, cases, .. } => {
                for &(_, l) in cases {
                    s.push(resolve_fail(l)?);
                }
                if let Some(fl) = fail {
                    s.push(resolve_fail(*fl)?);
                }
            }
            DecodedOp::Arith { fail, .. }
            | DecodedOp::MulAdd { fail, .. }
            | DecodedOp::UnaryArith { fail, .. }
            | DecodedOp::DivRem { fail, .. }
            | DecodedOp::PureBif { fail, .. }
            | DecodedOp::GuardBif { fail, .. }
            | DecodedOp::BsStartMatch { fail, .. }
            | DecodedOp::BsEnsureAtLeast { fail, .. }
            | DecodedOp::BsEnsureExactly { fail, .. }
            | DecodedOp::BsGetInteger {
                fail,
                in_bs_match: false,
                ..
            }
            | DecodedOp::BsGetBinary {
                fail,
                in_bs_match: false,
                ..
            }
            | DecodedOp::BsGetBinaryAll { fail, .. }
            | DecodedOp::BsGetFloat { fail, .. }
            | DecodedOp::BsSkip {
                fail,
                in_bs_match: false,
                ..
            }
            | DecodedOp::BsMatchEq { fail, .. }
            | DecodedOp::BsMatchString { fail, .. }
            | DecodedOp::BsGetUtf8 { fail, .. }
            | DecodedOp::BsSkipUtf8 { fail, .. }
            | DecodedOp::BsGetUtf16 { fail, .. }
            | DecodedOp::BsSkipUtf16 { fail, .. }
            | DecodedOp::BsValidateUnicodeRetract { fail, .. }
            | DecodedOp::BsCreateBin { fail, .. } => {
                if let Some(fl) = local_fail_target(*fail, hdr.func_label) {
                    s.push(resolve_fail(fl)?);
                } else if *fail == hdr.func_label {
                    s.push(None);
                }
            }
            DecodedOp::TailCallLocal { target, .. } if *target == hdr.entry_label => {
                s.push(Some(0));
            }
            op if is_self_ext_call(op, hdr) => s.push(Some(0)),
            _ => {}
        }
        succs.push(s);
    }

    // Basic block leaders over decoded ops: maximal straight-line blocks (only actual branch
    // targets and instructions after CFG-splitting terminators start a new block).
    let mut leader = vec![false; n + 1];
    leader[0] = true;
    for (i, s) in succs.iter().enumerate() {
        let falls = dec_falls_through(&decoded[i].op);
        let splits_cfg = match &decoded[i].op {
            DecodedOp::Test { fail, .. } => local_fail_target(*fail, hdr.func_label).is_some(),
            DecodedOp::Arith { fail, .. }
            | DecodedOp::MulAdd { fail, .. }
            | DecodedOp::UnaryArith { fail, .. }
            | DecodedOp::DivRem { fail, .. }
            | DecodedOp::PureBif { fail, .. }
            | DecodedOp::GuardBif { fail, .. }
            | DecodedOp::BsStartMatch { fail, .. }
            | DecodedOp::BsEnsureAtLeast { fail, .. }
            | DecodedOp::BsEnsureExactly { fail, .. }
            | DecodedOp::BsGetInteger {
                fail,
                in_bs_match: false,
                ..
            }
            | DecodedOp::BsGetBinary {
                fail,
                in_bs_match: false,
                ..
            }
            | DecodedOp::BsGetBinaryAll { fail, .. }
            | DecodedOp::BsGetFloat { fail, .. }
            | DecodedOp::BsSkip {
                fail,
                in_bs_match: false,
                ..
            }
            | DecodedOp::BsMatchEq { fail, .. }
            | DecodedOp::BsMatchString { fail, .. }
            | DecodedOp::BsGetUtf8 { fail, .. }
            | DecodedOp::BsSkipUtf8 { fail, .. }
            | DecodedOp::BsGetUtf16 { fail, .. }
            | DecodedOp::BsSkipUtf16 { fail, .. }
            | DecodedOp::BsValidateUnicodeRetract { fail, .. }
            | DecodedOp::BsCreateBin { fail, .. } => {
                local_fail_target(*fail, hdr.func_label).is_some()
            }
            _ => !falls || s.len() != 1 || s[0] != Some(i + 1),
        };
        if splits_cfg {
            leader[i + 1] = true;
        }
        for (j, target) in s.iter().enumerate() {
            if let Some(t) = *target {
                let is_plain_fallthrough = j == 0 && falls && t == i + 1;
                if !is_plain_fallthrough {
                    leader[t] = true;
                }
            }
        }
    }
    let cfg_blocks: Vec<usize> = (0..n).filter(|&i| leader[i]).collect();
    let nb = cfg_blocks.len();
    let block_of = |i: usize| cfg_blocks.partition_point(|&s| s <= i) - 1;
    let block_end = |k: usize| cfg_blocks.get(k + 1).copied().unwrap_or(n);

    // Block-level CFG successors (ignoring `None` = func_info).
    let mut blk_succs: Vec<SmallVec<[usize; 2]>> = vec![SmallVec::new(); nb];
    for (k, succ_list) in blk_succs.iter_mut().enumerate() {
        let last = block_end(k) - 1;
        for &t in succs[last].iter().flatten() {
            let tb = block_of(t);
            if !succ_list.contains(&tb) {
                succ_list.push(tb);
            }
        }
    }

    // DFS from block 0 to compute Reverse Post-Order (RPO) and detect intra-function loop headers.
    let mut visited = vec![false; nb];
    let mut on_stack = vec![false; nb];
    let mut is_loop_hdr = vec![false; nb];
    let mut postorder = Vec::with_capacity(nb);
    if has_self_loop {
        is_loop_hdr[0] = true;
    }
    dfs_rpo(
        0,
        &blk_succs,
        &mut visited,
        &mut on_stack,
        &mut is_loop_hdr,
        &mut postorder,
    );
    postorder.reverse();
    let rpo = postorder;

    // Exact backward liveness over X and Y registers.
    let live = compute_liveness(decoded, &succs, &cfg_blocks, hdr.arity);

    Ok(CfgInfo {
        label_to_idx,
        has_self_loop,
        cfg_blocks,
        rpo,
        is_loop_hdr,
        live,
        n_ops: n,
    })
}

/// Whether `op` tail-calls this function through its own export: a back edge to the loop head while
/// the export's active address is the function's entry.
pub(super) fn is_self_ext_call(op: &DecodedOp, hdr: &FuncHeader) -> bool {
    matches!(op, DecodedOp::TailCallExt { export, .. } if Some(*export) == hdr.self_import)
}

/// Normal successor of a decoded op: `Some(idx)` another op in this function, `None` func_info.
type DecSuccs = SmallVec<[Option<usize>; 2]>;

pub(super) fn local_fail_target(fail: u32, func_label: u32) -> Option<u32> {
    (fail != 0 && fail != func_label).then_some(fail)
}

fn dec_falls_through(op: &DecodedOp) -> bool {
    match op {
        DecodedOp::Jump(_)
        | DecodedOp::Return
        | DecodedOp::TailCallLocal { .. }
        | DecodedOp::TailCallExt { .. }
        | DecodedOp::TailCallBifMfa { .. }
        | DecodedOp::TailCallFun { .. }
        | DecodedOp::TailApply { .. }
        | DecodedOp::Exit { .. } => false,
        DecodedOp::Switch { fail, .. } => fail.is_none(),
        _ => true,
    }
}

fn add_src(set: &mut Regs, src: Src) {
    if let Some(r) = src.reg() {
        set.add(r);
    }
}

pub(super) fn add_x_range(set: &mut Regs, arity: u16) {
    for r in 0..arity {
        set.add(r);
    }
}

fn dec_live_in(op: &DecodedOp, mut fall: Regs, branch: Regs) -> Regs {
    let mut uses = Regs::EMPTY;
    match op {
        DecodedOp::Label(_) | DecodedOp::Nop | DecodedOp::ClearUniqMap | DecodedOp::Jump(_) => {}
        // emit_gc_test (jit/{x86,arm}/instr_common.cpp, OTP-29.1.1) makes X[0..Live)
        // roots even when the instructions after the collection never read them. So does every
        // instruction below that collects itself: the region may leave to it or run it as the
        // baseline does, with whatever it left in a register it took for dead.
        DecodedOp::TestHeap { live, .. } => add_x_range(&mut uses, *live),
        DecodedOp::Allocate { live, .. } => {
            add_x_range(&mut uses, *live);
            fall.clear_y();
        }
        DecodedOp::Deallocate { .. } => {
            fall.clear_y();
        }
        DecodedOp::Trim { slots } => {
            fall = fall.untrim(*slots);
        }
        DecodedOp::InitYRegs(ys) => {
            for &y in ys {
                fall.remove(y);
            }
        }
        DecodedOp::Move { src, dst } => {
            fall.remove(*dst);
            add_src(&mut uses, *src);
        }
        DecodedOp::MoveTwo { s1, d1, s2, d2 } => {
            fall.remove(*d1);
            fall.remove(*d2);
            add_src(&mut uses, *s1);
            add_src(&mut uses, *s2);
        }
        DecodedOp::Swap(a, b) => {
            let live_a = fall.has(*a);
            let live_b = fall.has(*b);
            fall.remove(*a);
            fall.remove(*b);
            if live_a {
                uses.add(*b);
            }
            if live_b {
                uses.add(*a);
            }
        }
        DecodedOp::Test { args, .. } => {
            for &s in args {
                add_src(&mut uses, s);
            }
        }
        DecodedOp::Switch { src, .. } => add_src(&mut uses, *src),
        DecodedOp::GetList { src, hd, tl } => {
            if let Some(r) = hd {
                fall.remove(*r);
            }
            if let Some(r) = tl {
                fall.remove(*r);
            }
            add_src(&mut uses, *src);
        }
        DecodedOp::PutCons { head, tail } => {
            add_src(&mut uses, *head);
            add_src(&mut uses, *tail);
        }
        DecodedOp::AppendCons { head } => add_src(&mut uses, *head),
        DecodedOp::StoreCons { dst } => fall.remove(*dst),
        #[cfg(target_arch = "aarch64")]
        DecodedOp::PutList { head, tail, dst } => {
            fall.remove(*dst);
            add_src(&mut uses, *head);
            add_src(&mut uses, *tail);
        }
        DecodedOp::GetTupleElement { tuple, dst, .. } => {
            fall.remove(*dst);
            add_src(&mut uses, *tuple);
        }
        DecodedOp::GetTwoTupleElements {
            tuple, dst1, dst2, ..
        } => {
            fall.remove(*dst1);
            fall.remove(*dst2);
            add_src(&mut uses, *tuple);
        }
        DecodedOp::GetTupleElementSwap {
            tuple,
            dst,
            other_dst,
            ..
        } => {
            let live_dst = fall.has(*dst);
            fall.remove(*dst);
            fall.remove(*other_dst);
            add_src(&mut uses, *tuple);
            if live_dst {
                uses.add(*other_dst);
            }
        }
        DecodedOp::MakeTuple { dst, elems } => {
            fall.remove(*dst);
            for &e in elems {
                add_src(&mut uses, e);
            }
        }
        DecodedOp::Arith { lhs, rhs, dst, .. } => {
            fall.remove(*dst);
            add_src(&mut uses, *lhs);
            add_src(&mut uses, *rhs);
        }
        DecodedOp::MulAdd {
            lhs,
            rhs,
            addend,
            dst,
            ..
        } => {
            fall.remove(*dst);
            add_src(&mut uses, *lhs);
            add_src(&mut uses, *rhs);
            add_src(&mut uses, *addend);
        }
        DecodedOp::UnaryArith { src, dst, .. } => {
            fall.remove(*dst);
            add_src(&mut uses, *src);
        }
        DecodedOp::DivRem {
            lhs, rhs, quo, rem, ..
        } => {
            fall.remove(*quo);
            fall.remove(*rem);
            add_src(&mut uses, *lhs);
            add_src(&mut uses, *rhs);
        }
        DecodedOp::PureBif { args, dst, .. } | DecodedOp::GuardBif { args, dst, .. } => {
            fall.remove(*dst);
            for &s in args {
                add_src(&mut uses, s);
            }
        }
        DecodedOp::BsStartMatch {
            src,
            live,
            fail: _,
            dst,
        } => {
            fall.remove(*dst);
            uses.add(src.0);
            add_x_range(&mut uses, *live);
        }
        DecodedOp::BsEnsureAtLeast { ctx, .. }
        | DecodedOp::BsEnsureExactly { ctx, .. }
        | DecodedOp::BsMatchEq { ctx, .. }
        | DecodedOp::BsMatchString { ctx, .. }
        | DecodedOp::BsSkipUtf8 { ctx, .. }
        | DecodedOp::BsSkipUtf16 { ctx, .. } => {
            uses.add(ctx.0);
        }
        DecodedOp::BsGetInteger {
            ctx,
            live,
            size,
            dst,
            in_bs_match,
            ..
        }
        | DecodedOp::BsGetBinary {
            ctx,
            live,
            size,
            dst,
            in_bs_match,
            ..
        } => {
            fall.remove(*dst);
            uses.add(ctx.0);
            // The heap test of a `bs_match` is an operation of its own.
            if !in_bs_match {
                add_x_range(&mut uses, *live);
            }
            if let DecodedBsSize::Dynamic { size: sz, .. } = size {
                add_src(&mut uses, *sz);
            }
        }
        DecodedOp::BsGetFloat {
            ctx,
            live,
            size,
            dst,
            ..
        } => {
            fall.remove(*dst);
            uses.add(ctx.0);
            add_x_range(&mut uses, *live);
            if let DecodedBsSize::Dynamic { size: sz, .. } = size {
                add_src(&mut uses, *sz);
            }
        }
        DecodedOp::BsGetBinaryAll { ctx, live, dst, .. }
        | DecodedOp::BsGetTail { ctx, live, dst } => {
            fall.remove(*dst);
            uses.add(ctx.0);
            add_x_range(&mut uses, *live);
        }
        DecodedOp::BsGetPosition { ctx, dst }
        | DecodedOp::BsGetUtf8 { ctx, dst, .. }
        | DecodedOp::BsGetUtf16 { ctx, dst, .. } => {
            fall.remove(*dst);
            uses.add(ctx.0);
        }
        DecodedOp::BsSkip { ctx, size, .. } => {
            uses.add(ctx.0);
            if let DecodedBsSize::Dynamic { size: sz, .. } = size {
                add_src(&mut uses, *sz);
            }
        }
        DecodedOp::BsSetPosition { ctx, pos } => {
            uses.add(ctx.0);
            uses.add(pos.0);
        }
        DecodedOp::BsValidateUnicodeRetract { val, ctx, .. } => {
            add_src(&mut uses, *val);
            uses.add(ctx.0);
        }
        DecodedOp::BsCreateBin {
            live,
            dst,
            segments,
            ..
        } => {
            fall.remove(*dst);
            add_x_range(&mut uses, *live);
            for seg in segments {
                if let Some(s) = seg.src {
                    add_src(&mut uses, s);
                }
                if let Some(sz) = seg.size {
                    add_src(&mut uses, sz);
                }
            }
        }
        DecodedOp::BsInitWritable => {
            fall.remove(0);
            uses.add(0);
        }
        DecodedOp::CallLocal { arity, .. } => {
            fall.clear_x();
            add_x_range(&mut uses, *arity);
        }
        DecodedOp::TailCallLocal { arity, .. } => {
            fall = Regs::EMPTY;
            add_x_range(&mut uses, *arity);
        }
        DecodedOp::CallExt { arity, .. } | DecodedOp::CallLightBif { arity, .. } => {
            fall.clear_x();
            add_x_range(&mut uses, *arity);
        }
        DecodedOp::TailCallExt { arity, .. } => {
            fall = Regs::EMPTY;
            add_x_range(&mut uses, *arity);
        }
        DecodedOp::TailCallBifMfa { arity, .. } => {
            fall = Regs::EMPTY;
            add_x_range(&mut uses, *arity);
        }
        DecodedOp::CallFun {
            arity,
            fun_reg,
            linear_slot,
            ..
        } => {
            fall.clear_x();
            add_x_range(&mut uses, *arity);
            match fun_reg {
                Some((r, _)) => uses.add(*r),
                None => uses.add(*arity),
            }
            if let Some(slot) = linear_slot {
                uses.add(*slot);
            }
        }
        DecodedOp::TailCallFun { arity, fun_reg, .. } => {
            fall = Regs::EMPTY;
            add_x_range(&mut uses, *arity);
            match fun_reg {
                Some((r, _)) => uses.add(*r),
                None => uses.add(*arity),
            }
        }
        DecodedOp::Apply {
            arity, fixed_arity, ..
        } => {
            fall.clear_x();
            let count = if *fixed_arity { *arity + 2 } else { *arity };
            add_x_range(&mut uses, count);
        }
        DecodedOp::TailApply {
            arity, fixed_arity, ..
        } => {
            fall = Regs::EMPTY;
            let count = if *fixed_arity { *arity + 2 } else { *arity };
            add_x_range(&mut uses, count);
        }
        DecodedOp::Send => {
            fall.clear_x();
            uses.add(0);
            uses.add(1);
        }
        DecodedOp::Yield => {
            fall.clear_x();
        }
        DecodedOp::Return => {
            fall = Regs::EMPTY;
            uses.add(0);
        }
        DecodedOp::Exit { uses: op_uses, .. } => {
            fall = Regs::EMPTY;
            for &s in op_uses {
                add_src(&mut uses, s);
            }
        }
    }
    fall.union(&uses);
    fall.union(&branch);
    fall
}

fn compute_liveness(
    decoded: &[Decoded],
    succs: &[DecSuccs],
    blocks: &[usize],
    arity: u16,
) -> Vec<Regs> {
    let n = decoded.len();
    let mut live = vec![Regs::EMPTY; n];
    if n == 0 {
        return live;
    }
    let mut args = Regs::EMPTY;
    add_x_range(&mut args, arity);

    let nb = blocks.len();
    let block_of = |i: usize| blocks.partition_point(|&s| s <= i) - 1;
    let block_end = |k: usize| blocks.get(k + 1).copied().unwrap_or(n);

    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
    for k in 0..nb {
        let last = block_end(k) - 1;
        for &t in succs[last].iter().flatten() {
            preds[block_of(t)].push(k);
        }
    }

    let mut work: Vec<usize> = (0..nb).collect();
    let mut queued = vec![true; nb];
    while let Some(k) = work.pop() {
        queued[k] = false;
        let (start, end) = (blocks[k], block_end(k));
        let old = live[start];
        for i in (start..end).rev() {
            let mut fall = Regs::EMPTY;
            let mut branch = Regs::EMPTY;
            let falls = dec_falls_through(&decoded[i].op);
            for (j, s) in succs[i].iter().enumerate() {
                let set = match s {
                    Some(t) => live[*t],
                    None => args,
                };
                if j == 0 && falls && *s == Some(i + 1) {
                    fall = set;
                } else {
                    branch.union(&set);
                }
            }
            live[i] = dec_live_in(&decoded[i].op, fall, branch);
        }
        if live[start] != old {
            for &p in &preds[k] {
                if !queued[p] {
                    queued[p] = true;
                    work.push(p);
                }
            }
        }
    }
    live
}

/// Depth-first walk from `entry`: the postorder, and as loop headers the targets of edges back
/// to a block on the walk's path. An explicit stack keeps a deep CFG off the compiler thread's
/// stack.
fn dfs_rpo(
    entry: usize,
    succs: &[SmallVec<[usize; 2]>],
    visited: &mut [bool],
    on_stack: &mut [bool],
    is_loop_hdr: &mut [bool],
    postorder: &mut Vec<usize>,
) {
    visited[entry] = true;
    on_stack[entry] = true;
    let mut path = vec![(entry, 0usize)];
    while let Some(top) = path.last_mut() {
        let (u, next) = *top;
        if let Some(&v) = succs[u].get(next) {
            top.1 += 1;
            if !visited[v] {
                visited[v] = true;
                on_stack[v] = true;
                path.push((v, 0));
            } else if on_stack[v] {
                is_loop_hdr[v] = true;
            }
        } else {
            on_stack[u] = false;
            postorder.push(u);
            path.pop();
        }
    }
}
