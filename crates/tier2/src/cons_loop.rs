//! Beyond erts: body recursion that builds a list, seen as a loop (tail recursion modulo cons).
//!
//! erts runs `f([X | Xs]) -> [g(X) | f(Xs)]` as the compiler wrote it: every element
//! `allocate`s a one-slot frame (`instr_common.cpp` `emit_allocate`: the gc test, then the
//! return address and `y0` = the head on the stack), calls itself (`instr_call.cpp`
//! `emit_i_call`), and on the way back every frame runs `test_heap 2, 1`, `put_list y0, x0`,
//! `deallocate 1` and `return` (`emit_return`: one reduction each). The list is built back to
//! front from n frames.
//!
//! The same list can be built front to back with no frame: each element's cell is allocated
//! when its head is known, and its tail is written when the next cell (or the base clause's
//! value) is. That is the loop this module detects. Whether it is equal to erts on every
//! observable state is the code generator's business: a cell takes the two heap words the
//! frame took from the stack, so erts' `allocate` test decides the same on the same element,
//! and an exit rebuilds the frames erts would have. What this module guarantees is the shape
//! that makes the rebuild possible:
//!
//! - **One body self call** ([`IrOp::CallLocal`] with `is_self`). Two (tree recursion) build a
//!   tree of frames, not a chain; a call through the export (`?MODULE:f`) can change instance
//!   between elements.
//! - **Its continuation is exactly the cons.** The re-execution point after the call holds
//!   `{x0: Result, y0: Head}` in a one-slot frame, and the block continues with `test_heap 2,
//!   1`, `Cell = [Head | Result]`, `deallocate 1`, `return Cell` and nothing else. So every
//!   elided frame is `{return address = the continuation, y0 = Head}`, and its return path is
//!   the same four instructions, which the loop charges at its end.
//! - **The descent is call-free and does not collect.** Every instruction on a path from the
//!   function entry (or the self loop head) to the call is pure, a guard, or the frame's
//!   `allocate 1` with no heap; no heap test, map build or bit-syntax instruction that tests
//!   the heap itself.
//!   An opaque call on the descent (`lists:map_1/2` calls the fun) runs with the elided frames
//!   on erts' stack: its stack size, `max_heap_size` accounting and the roots it collects with
//!   would all differ, so it is not a loop.
//!
//! Paths that do not reach the call are the base clauses (`return V`: `V` closes the list),
//! self tail calls (a back edge to the self loop head: the same hole is filled by the next
//! element), tail calls to other functions (the frames are rebuilt before the jump, and erts'
//! callee returns through them) and paths the region does not cover (they exit, with the
//! frames rebuilt). None of them builds a term: the cells are the only terms above the loop's
//! entry heap top wherever the frames are rebuilt or the list completed.
// Anchors: erts/emulator/beam/jit/x86/instr_common.cpp (emit_allocate, emit_deallocate,
// emit_gc_test) and instr_call.cpp (emit_i_call, emit_return), OTP-29.1.1: the frame per
// element this shape elides. OCaml `lambda/tmc.ml` (tail-modulo-cons: the constructor is
// allocated before the call with a hole, the call writes its result into the hole) and
// Bigot, Gallant, Gourlay "Tail Modulo Cons" (2021, 2.1: the destination-passing form).

use arinsal_opt_ir::{
    Block, BlockId, ConsLoopFrames, FunctionIr, IrInst, IrOp, Phi, ReexecId, ReexecKind,
    ReexecPoint, Terminator, ValueId, Y0,
};
use smallvec::{SmallVec, smallvec};

/// The body self call of a function whose recursion builds a list front to back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsLoop {
    /// Block of the body self call.
    pub call_block: BlockId,
    /// Index of the call in `call_block`.
    pub call_index: usize,
    /// The re-execution point after the call: `{x0: result, y0: head}`. Its baseline PC is the
    /// return address of every elided frame.
    pub cont: ReexecId,
    /// The list cell's head (the frame's `y0`).
    pub head: ValueId,
    /// The call's result, the cell's tail.
    pub result: ValueId,
    /// The cell `[head | result]` the function returns.
    pub cell: ValueId,
}

/// Why a function is not a [`ConsLoop`] (the unit tests name the reason per function).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotConsLoop {
    /// No body self call.
    NoBodySelfCall,
    /// More than one body self call.
    ManySelfCalls,
    /// The continuation after the call is not exactly `test_heap 2, 1; [Head | Result];
    /// deallocate 1; return`.
    Continuation,
    /// An instruction on the descent is impure, or the frame is not a single `allocate 1`.
    Descent,
    /// A base clause builds a term: its terms would sit above the cells on the heap, where
    /// erts has them below the list it builds on return.
    BaseAllocates,
    /// The function also loops through self tail calls whose head does not carry every
    /// argument register in a phi.
    LoopHead,
}

impl ConsLoop {
    /// Detects the shape (module documentation) in `func`.
    pub fn detect(func: &FunctionIr) -> Result<ConsLoop, NotConsLoop> {
        let mut calls = func.blocks.iter().flat_map(|b| {
            b.insts.iter().enumerate().filter_map(move |(i, inst)| {
                matches!(inst.op, IrOp::CallLocal { is_self: true, .. }).then_some((b.id, i))
            })
        });
        let (call_block, call_index) = calls.next().ok_or(NotConsLoop::NoBodySelfCall)?;
        if calls.next().is_some() {
            return Err(NotConsLoop::ManySelfCalls);
        }
        let found = continuation(func, call_block, call_index).ok_or(NotConsLoop::Continuation)?;
        let on_descent = descent(func, call_block);
        if !descent_is_call_free(func, &on_descent, call_block, call_index) {
            return Err(NotConsLoop::Descent);
        }
        if !base_is_alloc_free(func, &on_descent, call_block) {
            return Err(NotConsLoop::BaseAllocates);
        }
        if let Some(head) = func.self_loop_head {
            let carried = |r| func.block(head).phis.iter().any(|p| p.reg == Some(r));
            if !(0..func.arity).all(carried) {
                return Err(NotConsLoop::LoopHead);
            }
        }
        Ok(found)
    }

    /// Turns the body self call into a back edge of the self loop (made here when the
    /// function has none): the frame's `allocate` and the re-execution point after it go,
    /// the call and its continuation become a [`IrOp::ConsCell`] and a jump to the loop head,
    /// and [`FunctionIr::cons_loop`] names the frames the cells stand for. A guard that exited
    /// to the point after `allocate` exits to the loop head: the span between is pure, so the
    /// baseline re-executes it from the function entry.
    pub fn into_loop(&self, func: &mut FunctionIr) {
        let return_pc = func.reexec(self.cont).baseline_pc;
        let mut call_block = self.call_block;
        let head = match func.self_loop_head {
            Some(head) => head,
            None => {
                let head = enter_through_preheader(func);
                call_block = BlockId(call_block.0 + 1);
                head
            }
        };
        let head_reexec = func
            .block(head)
            .insts
            .iter()
            .find_map(|i| match i.op {
                IrOp::Reexec(r) => Some(r),
                _ => None,
            })
            .expect("loop head re-execution point");
        // The frame's `allocate` (with the point after it) leaves the descent: on every path to
        // the call there is exactly one ([`descent_is_call_free`]), in any block of the descent.
        let on_descent = descent(func, call_block);
        let mut allocate_pc = None;
        let mut after_allocate = Vec::new();
        for blk in &mut func.blocks {
            if !on_descent[blk.id.index()] {
                continue;
            }
            let Some(k) = blk
                .insts
                .iter()
                .position(|i| matches!(i.op, IrOp::Allocate { .. }))
            else {
                continue;
            };
            allocate_pc.get_or_insert(blk.insts[k].baseline_pc);
            let end = match blk.insts.get(k + 1).map(|i| &i.op) {
                Some(&IrOp::Reexec(r)) => {
                    after_allocate.push(r);
                    k + 2
                }
                _ => k + 1,
            };
            blk.insts.drain(k..end);
        }
        let allocate_pc = allocate_pc.expect("the frame's allocate on the descent");
        if !after_allocate.is_empty() {
            for blk in &mut func.blocks {
                for inst in &mut blk.insts {
                    if let Some(r) = inst.op.reexec_mut().filter(|r| after_allocate.contains(r)) {
                        *r = head_reexec;
                    }
                }
                if let Some(r) = blk.term.reexec_mut().filter(|r| after_allocate.contains(r)) {
                    *r = head_reexec;
                }
            }
        }
        let blk = &mut func.blocks[call_block.index()];
        let call = blk
            .insts
            .iter()
            .position(|i| matches!(i.op, IrOp::CallLocal { is_self: true, .. }))
            .expect("body self call");
        let IrOp::CallLocal { args, .. } = blk.insts[call].op.clone() else {
            unreachable!("body self call");
        };
        let cell_head = match blk.insts[call + 2].op {
            IrOp::TestHeap { .. } => match blk.insts[call + 3].op {
                IrOp::MakeCons { head, .. } => head,
                _ => unreachable!("continuation matched by detect"),
            },
            _ => unreachable!("continuation matched by detect"),
        };
        blk.insts.truncate(call);
        blk.insts.push(IrInst {
            dst: None,
            op: IrOp::ConsCell { head: cell_head },
            baseline_pc: allocate_pc,
        });
        blk.term = Terminator::Jump(head);
        for phi in &mut func.blocks[head.index()].phis {
            let r = phi.reg.expect("argument phi");
            phi.inputs.push((call_block, args[usize::from(r)]));
        }
        func.cons_loop = Some(ConsLoopFrames { return_pc });
        crate::self_loop::sink_loop_carried(func);
    }
}

/// Makes the function entry the self loop head: a new entry block (the region entry, which
/// charges nothing) jumps to the old one, whose entry point becomes the loop head's (the
/// function entry with the reduction `i_test_yield` charges given back), and whose argument
/// registers become phis. Returns the head.
fn enter_through_preheader(func: &mut FunctionIr) -> BlockId {
    for blk in &mut func.blocks {
        blk.id = BlockId(blk.id.0 + 1);
        blk.term.for_each_succ_mut(|s| *s = BlockId(s.0 + 1));
        for phi in &mut blk.phis {
            for (from, _) in &mut phi.inputs {
                *from = BlockId(from.0 + 1);
            }
        }
    }
    for r in &mut func.reexecs {
        r.block = BlockId(r.block.0 + 1);
    }
    let head = BlockId(1);
    let entry_reexec = func.blocks[0]
        .insts
        .iter()
        .find_map(|i| match i.op {
            IrOp::Reexec(r) => Some(r),
            _ => None,
        })
        .expect("region entry point");
    let entry = func.reexec(entry_reexec).clone();
    // Each argument register gets a phi; every use in the loop reads it.
    let mut renamed: Vec<(ValueId, ValueId)> = Vec::new();
    let mut phis = Vec::new();
    for &(reg, v) in &func.params {
        let q = ValueId(u32::try_from(func.values.len()).expect("value count"));
        func.values.push(func.values[v.index()]);
        renamed.push((v, q));
        phis.push(Phi {
            dst: q,
            reg: Some(reg),
            inputs: smallvec![(func.entry, v)],
        });
    }
    let rename = |v: &mut ValueId| {
        if let Some(&(_, q)) = renamed.iter().find(|(p, _)| p == v) {
            *v = q;
        }
    };
    for blk in &mut func.blocks {
        for phi in &mut blk.phis {
            for (_, v) in &mut phi.inputs {
                rename(v);
            }
        }
        for inst in &mut blk.insts {
            inst.op.for_each_use_mut(rename);
        }
        blk.term.for_each_use_mut(rename);
        for (v, _) in &mut blk.facts {
            rename(v);
        }
    }
    for r in &mut func.reexecs {
        for (_, v) in &mut r.regs {
            rename(v);
        }
    }
    let point = &mut func.reexecs[entry_reexec.index()];
    point.kind = ReexecKind::LoopHead;
    let pre = ReexecId(u32::try_from(func.reexecs.len()).expect("reexec count"));
    func.reexecs.push(ReexecPoint {
        id: pre,
        kind: ReexecKind::RegionEntry,
        block: func.entry,
        fcalls_delta: entry.fcalls_delta - 1,
        ..entry
    });
    let old_entry = &mut func.blocks[0];
    old_entry.phis = phis;
    old_entry.is_loop_header = true;
    func.blocks.insert(
        0,
        Block {
            id: func.entry,
            beam_label: None,
            is_loop_header: false,
            facts: SmallVec::new(),
            phis: Vec::new(),
            insts: vec![IrInst {
                dst: None,
                op: IrOp::Reexec(pre),
                baseline_pc: 0,
            }],
            term: Terminator::Jump(head),
            removed_checks: 0,
        },
    );
    func.self_loop_head = Some(head);
    head
}

/// Matches `call; reexec {x0: R, y0: H}; test_heap 2, 1; C = [H | R]; deallocate 1; return C`.
fn continuation(func: &FunctionIr, call_block: BlockId, call_index: usize) -> Option<ConsLoop> {
    let blk = func.block(call_block);
    let result = blk.insts[call_index].dst?;
    let [reexec, test, cons, dealloc] = blk.insts.get(call_index + 1..)? else {
        return None;
    };
    let IrOp::Reexec(cont) = reexec.op else {
        return None;
    };
    let point = func.reexec(cont);
    let [(0, r), (y, head)] = point.regs[..] else {
        return None;
    };
    let shape = r == result
        && y == Y0
        && point.frame_size == 1
        && matches!(
            test.op,
            IrOp::TestHeap {
                words: 2,
                live: 1,
                frame_size: 1,
                ..
            }
        )
        && cons.op == (IrOp::MakeCons { head, tail: result })
        && dealloc.op == (IrOp::Deallocate { slots: 1 });
    let cell = cons.dst?;
    (shape && blk.term == Terminator::Return(cell)).then_some(ConsLoop {
        call_block,
        call_index,
        cont,
        head,
        result,
        cell,
    })
}

/// Blocks from which the call block is reachable (it included): the descent.
fn descent(func: &FunctionIr, call_block: BlockId) -> Vec<bool> {
    let n = func.blocks.len();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for b in &func.blocks {
        b.term
            .for_each_succ(|s| preds[s.index()].push(b.id.index()));
    }
    let mut on_descent = vec![false; n];
    let mut work = vec![call_block.index()];
    while let Some(b) = work.pop() {
        if !std::mem::replace(&mut on_descent[b], true) {
            work.extend(preds[b].iter().copied());
        }
    }
    on_descent
}

/// Whether no block that leads to a `return` or a tail call without passing the descent builds
/// a term or has an effect: the region commits its heap there, and the cells must be the only
/// terms above the loop's entry heap top where the list is completed or the frames rebuilt.
/// (A path that ends in an exit drops what it built: the exit returns to the loop head.)
fn base_is_alloc_free(func: &FunctionIr, on_descent: &[bool], call_block: BlockId) -> bool {
    let n = func.blocks.len();
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
    for b in &func.blocks {
        b.term
            .for_each_succ(|s| preds[s.index()].push(b.id.index()));
    }
    let mut base = vec![false; n];
    let mut work: Vec<usize> = func
        .blocks
        .iter()
        .filter(|b| {
            b.id != call_block
                && matches!(
                    b.term,
                    Terminator::Return(_)
                        | Terminator::TailCallLocal { .. }
                        | Terminator::TailCallExt { .. }
                )
        })
        .map(|b| b.id.index())
        .collect();
    while let Some(b) = work.pop() {
        if !on_descent[b] && !std::mem::replace(&mut base[b], true) {
            work.extend(preds[b].iter().copied());
        }
    }
    func.blocks.iter().filter(|b| base[b.id.index()]).all(|b| {
        b.insts.iter().all(|i| {
            !i.op.is_impure()
                && !is_frame_or_heap_op(&i.op)
                && !matches!(i.op, IrOp::MakeCons { .. } | IrOp::MakeTuple(_))
        })
    })
}

/// Whether every instruction on a path from the entry to the call is pure, a guard or the
/// frame's `allocate 1` (no heap), and that `allocate` happens exactly once on every path.
fn descent_is_call_free(
    func: &FunctionIr,
    on_descent: &[bool],
    call_block: BlockId,
    call_index: usize,
) -> bool {
    let n = func.blocks.len();
    // Frames allocated on entry to each descent block: 0 at the entry, the same over every
    // predecessor on the descent, 1 at the call.
    let mut frame_in: Vec<Option<u16>> = vec![None; n];
    frame_in[func.entry.index()] = Some(0);
    for b in &func.blocks {
        let i = b.id.index();
        if !on_descent[i] {
            continue;
        }
        let Some(mut frame) = frame_in[i] else {
            return false;
        };
        let end = if b.id == call_block {
            call_index
        } else {
            b.insts.len()
        };
        for inst in &b.insts[..end] {
            match inst.op {
                IrOp::Allocate {
                    slots: 1,
                    heap_words: 0,
                    ..
                } if frame == 0 => frame = 1,
                ref op if is_frame_or_heap_op(op) || op.is_impure() => return false,
                _ => {}
            }
        }
        if b.id == call_block {
            if frame != 1 {
                return false;
            }
            continue;
        }
        // Blocks are in reverse post-order, so every forward edge is seen before its target;
        // a back edge (to the self loop head) only checks the frame it carries.
        let mut consistent = true;
        b.term.for_each_succ(|s| {
            if on_descent[s.index()] {
                consistent &= *frame_in[s.index()].get_or_insert(frame) == frame;
            }
        });
        if !consistent {
            return false;
        }
    }
    true
}

/// Frame operations other than the frame's `allocate`, and every operation that may collect
/// (a heap test, or an instruction that tests the heap itself with its `Live`): erts runs a
/// collection there with the elided frames as roots and in its heap size, and a second frame
/// changes what the loop's per-element test reproduces.
fn is_frame_or_heap_op(op: &IrOp) -> bool {
    matches!(
        op,
        IrOp::Allocate { .. }
            | IrOp::Deallocate { .. }
            | IrOp::Trim { .. }
            | IrOp::InitYRegs(_)
            | IrOp::TestHeap { .. }
            | IrOp::BsStartMatch { .. }
            | IrOp::BsGetInteger { .. }
            | IrOp::BsGetBinary { .. }
            | IrOp::BsGetBinaryAll { .. }
            | IrOp::BsGetTail { .. }
            | IrOp::BsGetFloat { .. }
            | IrOp::BsCreateBin { .. }
    )
}
