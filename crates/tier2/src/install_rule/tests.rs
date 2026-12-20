use super::*;
use arinsal_opt_ir::{Block, BlockId, FunctionIr, Terminator};

/// A function of `n` blocks with `term` per block; block 1 is the self loop head when `looped`.
fn ir(terms: Vec<Terminator>, looped: bool) -> FunctionIr {
    let blocks = terms
        .into_iter()
        .enumerate()
        .map(|(i, term)| Block {
            id: BlockId(i as u32),
            beam_label: None,
            is_loop_header: false,
            facts: Default::default(),
            phis: Vec::new(),
            insts: Vec::new(),
            term,
            removed_checks: 0,
        })
        .collect();
    FunctionIr {
        module: 0,
        function: 0,
        arity: 0,
        func_label: 1,
        entry_label: 2,
        entry: BlockId(0),
        self_loop_head: looped.then_some(BlockId(1)),
        cons_loop: None,
        params: Vec::new(),
        consts: Vec::new(),
        values: Vec::new(),
        reexecs: Vec::new(),
        blocks,
    }
}

fn block(end: PathEnd, removed: u32, commits: bool, succs: &[usize]) -> PathBlock {
    PathBlock {
        end,
        removed,
        added: 0,
        commits,
        succs: succs.iter().copied().collect(),
    }
}

fn records(blocks: Vec<PathBlock>, back_edge_removed: u32) -> PathRecords {
    PathRecords {
        order: (0..blocks.len()).collect(),
        blocks,
        entry_added: 1,
        back_edge_removed,
    }
}

const EXIT: Terminator = Terminator::ExitToBaseline {
    reexec: arinsal_opt_ir::ReexecId(0),
    reason: arinsal_opt_ir::ExitReason::FunctionClause,
};

/// preheader 0 -> head 1 -> {2 (body), 3 (done)}; 2 -> 1.
fn loop_ir(body_term: Terminator) -> FunctionIr {
    ir(
        vec![
            Terminator::Jump(BlockId(1)),
            Terminator::Branch {
                test: arinsal_opt_ir::TestOp::IsNonemptyList,
                args: Default::default(),
                then_bb: BlockId(2),
                else_bb: BlockId(3),
            },
            body_term,
            EXIT,
        ],
        true,
    )
}

#[test]
fn an_iteration_that_stays_installs_on_its_back_edge_alone() {
    let ir = loop_ir(Terminator::Jump(BlockId(1)));
    let rec = records(
        vec![
            block(PathEnd::Edges, 0, true, &[1]),
            block(PathEnd::Edges, 0, true, &[2, 3]),
            block(PathEnd::Edges, 0, false, &[1]),
            block(PathEnd::Leave { recursive: false }, 5, false, &[]),
        ],
        1,
    );
    let v = verdict(&ir, &rec);
    // The return path's removals are not on the hot path.
    assert_eq!(
        v,
        PathVerdict {
            hot_paths: 1,
            best_removed: 1,
            losing_paths: 0
        }
    );
    assert!(v.admits());
}

#[test]
fn an_iteration_that_exits_loses_what_it_removed_since_the_head() {
    // The body block exits to the head's re-execution point; in the IR it continues to the
    // back edge (the baseline runs the rest of the iteration).
    let mut ir = loop_ir(Terminator::Jump(BlockId(1)));
    ir.blocks.push(ir.blocks[2].clone());
    let rec = records(
        vec![
            block(PathEnd::Edges, 3, true, &[1]),
            block(PathEnd::Edges, 2, true, &[2, 3]),
            block(PathEnd::Exit, 4, false, &[]),
            block(PathEnd::Leave { recursive: false }, 0, false, &[]),
            block(PathEnd::NotEmitted, 0, false, &[]),
        ],
        2,
    );
    let v = verdict(&ir, &rec);
    assert_eq!(
        v,
        PathVerdict {
            hot_paths: 1,
            best_removed: 0,
            losing_paths: 1
        }
    );
    assert!(!v.admits());
}

#[test]
fn removals_before_a_reexecution_point_are_kept_by_a_later_exit() {
    // No loop, no recursion: entry 0 -> 1 (commits) -> exit. The entry's check is paid.
    let ir = ir(vec![Terminator::Jump(BlockId(1)), EXIT], false);
    let rec = records(
        vec![
            block(PathEnd::Edges, 2, true, &[1]),
            block(PathEnd::Exit, 7, true, &[]),
        ],
        0,
    );
    assert_eq!(
        verdict(&ir, &rec),
        PathVerdict {
            hot_paths: 1,
            best_removed: 1,
            losing_paths: 0
        }
    );
}

#[test]
fn raising_paths_are_on_no_hot_path() {
    let ir = ir(
        vec![
            Terminator::Branch {
                test: arinsal_opt_ir::TestOp::IsSmall,
                args: Default::default(),
                then_bb: BlockId(1),
                else_bb: BlockId(2),
            },
            Terminator::Return(arinsal_opt_ir::ValueId(0)),
            EXIT,
        ],
        false,
    );
    let rec = records(
        vec![
            block(PathEnd::Edges, 2, true, &[1, 2]),
            block(PathEnd::Leave { recursive: false }, 0, false, &[]),
            block(PathEnd::Raise, 0, false, &[]),
        ],
        0,
    );
    let v = verdict(&ir, &rec);
    assert_eq!(
        v,
        PathVerdict {
            hot_paths: 1,
            best_removed: 1,
            losing_paths: 0
        }
    );
    assert!(v.admits());
}

#[test]
fn a_recursion_through_sibling_functions_pays_the_entry_on_every_round() {
    // The loop's iteration stays in the region, but another path tail-calls a sibling that
    // calls this function back: every round of that recursion enters here and pays the entry.
    let mut ir = loop_ir(Terminator::Jump(BlockId(1)));
    ir.blocks[3].term = Terminator::TailCallLocal {
        target_label: 7,
        recursive: true,
        args: Default::default(),
    };
    let rec = records(
        vec![
            block(PathEnd::Edges, 0, true, &[1]),
            block(PathEnd::Edges, 0, true, &[2, 3]),
            block(PathEnd::Edges, 0, false, &[1]),
            block(PathEnd::Leave { recursive: true }, 0, false, &[]),
        ],
        6,
    );
    let v = verdict(&ir, &rec);
    // Head walk: the back edge (6) and the tail call (0); entry walk: the first iteration
    // (6 - 1) and the tail call (-1).
    assert_eq!(
        v,
        PathVerdict {
            hot_paths: 4,
            best_removed: 6,
            losing_paths: 1
        }
    );
    assert!(!v.admits());
    // Without the recursion the tail call is the loop's way out, run once per call.
    let mut ir = ir;
    ir.blocks[3].term = Terminator::TailCallLocal {
        target_label: 7,
        recursive: false,
        args: Default::default(),
    };
    let mut rec = rec;
    rec.blocks[3].end = PathEnd::Leave { recursive: false };
    assert_eq!(
        verdict(&ir, &rec),
        PathVerdict {
            hot_paths: 1,
            best_removed: 6,
            losing_paths: 0
        }
    );
}

/// The IR-level rule rejects only what no path can pay for: a straight function with fewer
/// foldable checks than its entry adds, never a self loop.
#[test]
fn may_remove_work_bounds_every_path_from_the_ir() {
    let ret = || Terminator::Return(arinsal_opt_ir::ValueId(0));
    // Nothing foldable and the entry adds 3: rejected.
    assert!(!may_remove_work(&ir(vec![ret()], false), 3));
    // Checks the builder removed outweigh the entry.
    let mut f = ir(vec![ret()], false);
    f.blocks[0].removed_checks = 4;
    assert!(may_remove_work(&f, 3));
    assert!(!may_remove_work(&f, 4));
    // A self loop's back edge removes the self call's jump: never rejected from the IR.
    assert!(may_remove_work(&loop_ir(Terminator::Jump(BlockId(1))), 3));
}

#[test]
fn what_a_block_adds_is_charged_against_its_removals() {
    // The iteration removes 2 position accesses in the body but adds a cursor load there, and
    // keeps the back edge's 1: net 2.
    let ir = loop_ir(Terminator::Jump(BlockId(1)));
    let mut body = block(PathEnd::Edges, 2, false, &[1]);
    body.added = 1;
    let rec = records(
        vec![
            block(PathEnd::Edges, 0, true, &[1]),
            block(PathEnd::Edges, 0, true, &[2, 3]),
            body,
            block(PathEnd::Leave { recursive: false }, 0, false, &[]),
        ],
        1,
    );
    assert_eq!(verdict(&ir, &rec).best_removed, 2);
}

#[test]
fn may_remove_work_counts_heap_tests_and_match_positions() {
    use arinsal_opt_ir::{IrInst, IrOp, ValueId};
    let ret = || Terminator::Return(ValueId(0));
    let inst = |op: IrOp, baseline_pc: u32| IrInst {
        dst: None,
        op,
        baseline_pc,
    };
    // Heap tests a combined test may cover: 3 against an entry of 3 remove nothing; 4 pay.
    let heap = |n: usize| {
        let mut f = ir(vec![ret()], false);
        for k in 0..n {
            f.blocks[0].insts.push(inst(
                IrOp::TestHeap {
                    words: 2,
                    live: 1,
                    regs: Default::default(),
                    frame_size: 0,
                },
                k as u32,
            ));
        }
        f
    };
    assert!(!may_remove_work(&heap(3), 3));
    assert!(may_remove_work(&heap(4), 3));
    // Two ops of one binary-matching instruction share its position load and store.
    let mut f = ir(vec![ret()], false);
    for _ in 0..2 {
        f.blocks[0].insts.push(inst(
            IrOp::BsSkip {
                ctx: ValueId(0),
                cursor: None,
                size: arinsal_opt_ir::BsSize::ConstBits(8),
                checked: true,
                reexec: None,
            },
            7,
        ));
    }
    assert!(!may_remove_work(&f, 2));
    assert!(may_remove_work(&f, 1));
}
