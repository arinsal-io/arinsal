//! Beyond erts: heap tests of a region combined per re-execution span.
//!
//! BeamAsm emits every `test_heap` / `allocate` where the compiler put it
//! (`instr_common.cpp` `emit_gc_test`, `emit_allocate_heap`). A region writes its terms at
//! `HTOP + pending` and commits `HTOP` only at re-execution points, so between two such points
//! it may test once for everything the span builds: the first test on each path asks for the
//! most any path from there needs before the next re-execution point, and the tests that check
//! then covers emit nothing. This is OCaml's `comballoc.ml` (one allocation test per
//! straight-line run) extended over the span's branches.
//!
//! A combined test only decides that no baseline test of the span can fail. When it fails, the
//! region does what the baseline would from the same state: the GC stub (lowering) collects
//! only if the baseline's own test at that point fails, and otherwise exits to the dominating
//! re-execution point, where the baseline runs every test of the span itself. Collections
//! therefore happen at the baseline's points with the baseline's need and `Live`.
// Anchors: erts/emulator/beam/jit/x86/instr_common.cpp (emit_gc_test, emit_allocate_heap),
// OTP-29.1.1; OCaml asmcomp/comballoc.ml (allocation combining over a straight-line run).

use crate::codegen::CodegenError;
use crate::codegen::homes::{HomePlan, heap_bytes};
use arinsal_opt_ir::{FunctionIr, IrOp};

/// Words a covered instruction takes from the free space between the heap top and the stack:
/// the terms it builds, and the stack slots `allocate` pushes (the frame grows towards the
/// heap, which is why BeamAsm's test of `allocate` counts them).
fn consumed_words(op: &IrOp) -> u32 {
    match op {
        IrOp::Allocate { slots, .. } => u32::from(*slots),
        op => u32::try_from(heap_bytes(op) / 8).expect("heap words"),
    }
}

/// Words the baseline test of `op` asks for, if `op` is a heap test.
fn test_words(op: &IrOp) -> Option<u32> {
    match op {
        IrOp::TestHeap { words, .. } => Some(*words),
        IrOp::Allocate {
            slots, heap_words, ..
        } => Some(u32::from(*slots) + heap_words),
        _ => None,
    }
}

/// The heap tests a region emits: `checks[b][i]` is the words the inline test of instruction
/// `i` of block `b` asks for, or `None` when an earlier test of its span already guarantees
/// them (or the instruction is no heap test).
#[derive(Debug, Default)]
pub(crate) struct HeapPlan {
    pub checks: Vec<Vec<Option<u32>>>,
}

impl HeapPlan {
    /// Places the tests of `ir`'s covered code (`plan`'s reachable blocks up to their stops).
    pub(crate) fn build(ir: &FunctionIr, plan: &HomePlan) -> Result<Self, CodegenError> {
        let nb = ir.blocks.len();
        let limit = |b: usize| plan.block_stop[b].unwrap_or(ir.blocks[b].insts.len());
        let mut succs: Vec<Vec<usize>> = vec![Vec::new(); nb];
        for (b, preds) in plan.preds.iter().enumerate() {
            for p in preds {
                succs[p.index()].push(b);
            }
        }

        // Backward: `req_in[b]` is the most a path from the entry of `b` needs before its next
        // re-execution point: over the path's tests, the words consumed before the test plus
        // what the test asks for; `None` when no test follows on any path. A test asking for
        // no words still tests (`emit_gc_test` checks `S_RESERVED` above the need). A span is
        // acyclic (a loop head starts with a re-execution point).
        let req_at =
            |b: usize, req_in: &[Option<u32>], out: &mut Option<&mut Vec<u32>>| -> Option<u32> {
                let mut r = succs[b].iter().filter_map(|&s| req_in[s]).max();
                let insts = &ir.blocks[b].insts[..limit(b)];
                if let Some(out) = out.as_deref_mut() {
                    out.clear();
                    out.resize(insts.len(), 0);
                }
                for (i, inst) in insts.iter().enumerate().rev() {
                    if matches!(inst.op, IrOp::Reexec(_)) {
                        r = None;
                        continue;
                    }
                    let consumed = consumed_words(&inst.op);
                    r = r.map(|r| r + consumed);
                    if let Some(w) = test_words(&inst.op) {
                        let need = r.map_or(w, |r| r.max(w));
                        r = Some(need);
                        if let Some(out) = out.as_deref_mut() {
                            out[i] = need;
                        }
                    }
                }
                r
            };
        // In postorder every successor but a back edge's target is final before its block; a
        // back edge enters a loop head, whose re-execution point cuts the requirement, so one
        // sweep is exact and a second one changes nothing. A change would be a cycle without a
        // re-execution point, which the builder never makes (it places one at every loop
        // header): its requirement has no bound, the region is rejected.
        let order = reverse_postorder(plan.entry, &succs, &plan.reachable);
        let mut req_in: Vec<Option<u32>> = vec![None; nb];
        for sweep in 0..2 {
            for &b in order.iter().rev() {
                let r = req_at(b, &req_in, &mut None);
                if r != req_in[b] {
                    if sweep == 1 {
                        return Err(CodegenError::HeapSpanCycle(ir.blocks[b].id));
                    }
                    req_in[b] = r;
                }
            }
        }

        // Forward in reverse postorder: `avail` is the words a dominating test guaranteed and
        // the span has not consumed yet, `None` where no test of the span dominates (the
        // span's start, a join with such a path); a test it covers emits nothing.
        let mut avail_out: Vec<Option<u32>> = vec![None; nb];
        let mut checks: Vec<Vec<Option<u32>>> = vec![Vec::new(); nb];
        let mut req = Vec::new();
        for &b in &order {
            req_at(b, &req_in, &mut Some(&mut req));
            let mut avail = plan.preds[b]
                .iter()
                .map(|p| avail_out[p.index()])
                .min()
                .flatten();
            let insts = &ir.blocks[b].insts[..limit(b)];
            checks[b] = vec![None; insts.len()];
            for (i, inst) in insts.iter().enumerate() {
                if matches!(inst.op, IrOp::Reexec(_)) {
                    avail = None;
                    continue;
                }
                if let Some(w) = test_words(&inst.op)
                    && !avail.is_some_and(|a| a >= w)
                {
                    checks[b][i] = Some(req[i]);
                    avail = Some(req[i]);
                }
                avail = avail.and_then(|a| a.checked_sub(consumed_words(&inst.op)));
            }
            avail_out[b] = avail;
        }
        Ok(Self { checks })
    }
}

/// Reverse postorder of the blocks `reachable` marks, from `entry` over `succs`.
fn reverse_postorder(entry: usize, succs: &[Vec<usize>], reachable: &[bool]) -> Vec<usize> {
    let mut seen = vec![false; succs.len()];
    let mut post = Vec::with_capacity(succs.len());
    let mut stack = vec![(entry, 0usize)];
    seen[entry] = true;
    while let Some((b, k)) = stack.last_mut() {
        let b = *b;
        if let Some(&s) = succs[b].get(*k) {
            *k += 1;
            if reachable[s] && !seen[s] {
                seen[s] = true;
                stack.push((s, 0));
            }
        } else {
            post.push(b);
            stack.pop();
        }
    }
    post.reverse();
    post
}
