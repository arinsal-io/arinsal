//! SSA lowering of control flow, moves, frames, lists, and tuples/records.

use super::{RegState, SsaCtx, StepCtx};
use crate::build::BuildError;
use crate::build::cfg::local_fail_target;
use crate::build::decode::DecodedOp;
use crate::facts::{
    BlockFacts, TestOutcome, eval_test, narrow_switch_default, narrow_test, switch_case_fact,
    try_fold_switch,
};
use arinsal_opt_ir::{
    BlockId, Const, ExitReason, IrOp, NIL_WORD, ReexecKind, SwitchDefault, Terminator, TypeFact,
    ValueId, ValueKind,
};
use smallvec::SmallVec;

impl SsaCtx<'_> {
    pub(super) fn lower_data_op(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        terminated: &mut bool,
        step: StepCtx,
        op: &DecodedOp,
    ) -> Result<bool, BuildError> {
        match op {
            DecodedOp::Label(_) | DecodedOp::Nop => {}
            DecodedOp::ClearUniqMap => {
                self.b.emit(*cur_b, None, IrOp::ClearUniqMap, step.pc);
                state.reexec = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::AfterImpure,
                    step.next_pc,
                    0,
                    state,
                    step.live_after,
                )?;
            }
            DecodedOp::Move { src, dst } => {
                let v = self.b.read_src(state, *src)?;
                state.set_reg(*dst, v);
            }
            DecodedOp::MoveTwo { s1, d1, s2, d2 } => {
                let v1 = self.b.read_src(state, *s1)?;
                let v2 = self.b.read_src(state, *s2)?;
                state.set_reg(*d1, v1);
                state.set_reg(*d2, v2);
            }
            DecodedOp::Swap(r1, r2) => {
                let v1 = state.get_reg(*r1);
                let v2 = state.get_reg(*r2);
                if let Some(v) = v2 {
                    state.set_reg(*r1, v);
                }
                if let Some(v) = v1 {
                    state.set_reg(*r2, v);
                }
            }
            DecodedOp::Test { fail, test, args } => {
                let vals: SmallVec<[ValueId; 2]> = args
                    .iter()
                    .map(|&s| self.b.read_src(state, s))
                    .collect::<Result<_, _>>()?;
                if self.leaves_before_test(state, cur_b, step.pc, *test, args, &vals) {
                    *terminated = true;
                    return Ok(true);
                }
                let outcome = {
                    let values = &self.b.func.values;
                    eval_test(*test, &vals, &state.facts, |id| values[id.index()].ty)
                };
                if let Some(fl) = local_fail_target(*fail, self.hdr.func_label) {
                    let ok_cfg = self.cfg.block_of(step.idx + 1);
                    let fail_cfg = self.resolve_cfg_block(fl);
                    let ok_ir = self.cfg_to_ir[ok_cfg].expect("ok");
                    let fail_ir = self.cfg_to_ir[fail_cfg].expect("fail");
                    match outcome {
                        TestOutcome::AlwaysTrue => {
                            self.b.stats.branches_folded += 1;
                            self.b.func.blocks[(*cur_b).index()].removed_checks += 1;
                            self.b.func.blocks[(*cur_b).index()].term = Terminator::Jump(ok_ir);
                            self.record_edge(ok_cfg, *cur_b, state)?;
                        }
                        TestOutcome::AlwaysFalse => {
                            self.b.stats.branches_folded += 1;
                            self.b.func.blocks[(*cur_b).index()].removed_checks += 1;
                            let (way, from) = self.way_if_false(
                                state,
                                *cur_b,
                                step.pc,
                                *test,
                                (args[0], vals[0]),
                                fail_ir,
                            );
                            self.b.func.blocks[(*cur_b).index()].term = Terminator::Jump(way);
                            if let Some(from) = from {
                                self.record_edge(fail_cfg, from, state)?;
                            }
                        }
                        TestOutcome::Unknown => {
                            let (then_f, else_f) = {
                                let values = &self.b.func.values;
                                narrow_test(*test, &vals, &state.facts, |id| values[id.index()].ty)
                            };
                            let mut fail_st = state.clone();
                            fail_st.facts = else_f;
                            let (else_bb, from) = self.way_if_false(
                                &mut fail_st,
                                *cur_b,
                                step.pc,
                                *test,
                                (args[0], vals[0]),
                                fail_ir,
                            );
                            self.b.func.blocks[(*cur_b).index()].term = Terminator::Branch {
                                test: *test,
                                args: vals,
                                then_bb: ok_ir,
                                else_bb,
                            };
                            if ok_cfg == fail_cfg && from == Some(*cur_b) {
                                self.record_edge(ok_cfg, *cur_b, state)?;
                            } else {
                                let mut ok_st = state.clone();
                                ok_st.facts = then_f;
                                self.record_edge(ok_cfg, *cur_b, &ok_st)?;
                                if let Some(from) = from {
                                    self.record_edge(fail_cfg, from, &fail_st)?;
                                }
                            }
                        }
                    }
                    *terminated = true;
                } else {
                    self.b.stats.guards_before += 1;
                    match outcome {
                        TestOutcome::AlwaysTrue => {
                            self.b.stats.guards_eliminated += 1;
                            self.b.func.blocks[(*cur_b).index()].removed_checks += 1;
                        }
                        TestOutcome::AlwaysFalse => {
                            self.b.stats.guards_eliminated += 1;
                            self.b.func.blocks[(*cur_b).index()].removed_checks += 1;
                            self.b.func.blocks[(*cur_b).index()].term =
                                Terminator::ExitToBaseline {
                                    reexec: state.reexec,
                                    reason: ExitReason::FunctionClause,
                                };
                            *terminated = true;
                        }
                        TestOutcome::Unknown => {
                            let (then_f, _) = {
                                let values = &self.b.func.values;
                                narrow_test(*test, &vals, &state.facts, |id| values[id.index()].ty)
                            };
                            self.b.emit(
                                *cur_b,
                                None,
                                IrOp::Guard {
                                    test: *test,
                                    args: vals,
                                    reexec: state.reexec,
                                    reason: ExitReason::FunctionClause,
                                },
                                step.pc,
                            );
                            state.facts = then_f;
                        }
                    }
                }
            }
            DecodedOp::Jump(l) => {
                if *l == self.hdr.func_label {
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::ExitToBaseline {
                        reexec: state.reexec,
                        reason: ExitReason::FunctionClause,
                    };
                } else {
                    let target_cfg = self.resolve_cfg_block(*l);
                    let target_ir = self.cfg_to_ir[target_cfg].expect("jump target");
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::Jump(target_ir);
                    self.record_edge(target_cfg, *cur_b, state)?;
                }
                *terminated = true;
            }
            DecodedOp::Switch {
                src,
                kind,
                fail,
                cases,
            } => {
                let src_v = self.b.read_src(state, *src)?;
                let folded = {
                    let values = &self.b.func.values;
                    try_fold_switch(src_v, *kind, cases, &state.facts, |id| {
                        values[id.index()].ty
                    })
                };
                if let Some(res) = folded {
                    self.b.stats.switches_folded += 1;
                    self.b.func.blocks[(*cur_b).index()].removed_checks += 1;
                    match res {
                        Ok(l) if l == self.hdr.func_label => {
                            self.b.func.blocks[(*cur_b).index()].term =
                                Terminator::ExitToBaseline {
                                    reexec: state.reexec,
                                    reason: ExitReason::FunctionClause,
                                };
                        }
                        Ok(l) => {
                            let tc = self.resolve_cfg_block(l);
                            let ti = self.cfg_to_ir[tc].expect("switch folded target");
                            self.b.func.blocks[(*cur_b).index()].term = Terminator::Jump(ti);
                            self.record_edge(tc, *cur_b, state)?;
                        }
                        Err(()) => match fail {
                            Some(fl) if *fl == self.hdr.func_label => {
                                self.b.func.blocks[(*cur_b).index()].term =
                                    Terminator::ExitToBaseline {
                                        reexec: state.reexec,
                                        reason: ExitReason::FunctionClause,
                                    };
                            }
                            Some(fl) => {
                                let tc = self.resolve_cfg_block(*fl);
                                let ti = self.cfg_to_ir[tc].expect("switch folded default");
                                let (way, from) = self.way_to_default(
                                    state,
                                    *cur_b,
                                    step.pc,
                                    (*kind, cases),
                                    (*src, src_v),
                                    ti,
                                );
                                self.b.func.blocks[(*cur_b).index()].term = Terminator::Jump(way);
                                if let Some(from) = from {
                                    self.record_edge(tc, from, state)?;
                                }
                            }
                            None => {
                                let tc = self.cfg.block_of(step.idx + 1);
                                let ti = self.cfg_to_ir[tc].expect("switch folded fallthrough");
                                let (way, from) = self.way_to_default(
                                    state,
                                    *cur_b,
                                    step.pc,
                                    (*kind, cases),
                                    (*src, src_v),
                                    ti,
                                );
                                self.b.func.blocks[(*cur_b).index()].term = Terminator::Jump(way);
                                if let Some(from) = from {
                                    self.record_edge(tc, from, state)?;
                                }
                            }
                        },
                    }
                    *terminated = true;
                    return Ok(true);
                }

                let mut ir_cases = SmallVec::with_capacity(cases.len());
                let mut per_target: SmallVec<[(usize, BlockFacts); 8]> = SmallVec::new();
                let push_target =
                    |per_target: &mut SmallVec<[(usize, BlockFacts); 8]>,
                     tc: usize,
                     arm_f: BlockFacts,
                     values: &[arinsal_opt_ir::ValueInfo]| {
                        if let Some((_, existing)) = per_target.iter_mut().find(|(t, _)| *t == tc) {
                            *existing = existing.join(&arm_f, |id| values[id.index()].ty);
                        } else {
                            per_target.push((tc, arm_f));
                        }
                    };
                for &(c, l) in cases {
                    if l == self.hdr.func_label {
                        let exit_b = self.b.new_block(None, false);
                        self.b.func.blocks[exit_b.index()].term = Terminator::ExitToBaseline {
                            reexec: state.reexec,
                            reason: ExitReason::FunctionClause,
                        };
                        ir_cases.push((c, exit_b));
                    } else {
                        let tc = self.resolve_cfg_block(l);
                        let ti = self.cfg_to_ir[tc].expect("switch target");
                        ir_cases.push((c, ti));
                        let cf = switch_case_fact(*kind, c);
                        let mut arm_f = state.facts.clone();
                        let values = &self.b.func.values;
                        arm_f.narrow(src_v, cf, |id| values[id.index()].ty);
                        push_target(&mut per_target, tc, arm_f, values);
                    }
                }
                let default = match fail {
                    Some(fl) if *fl == self.hdr.func_label => SwitchDefault::Exit(state.reexec),
                    _ => {
                        // Without a label the default is the next instruction.
                        let tc = match fail {
                            Some(fl) => self.resolve_cfg_block(*fl),
                            None => self.cfg.block_of(step.idx + 1),
                        };
                        let ti = self.cfg_to_ir[tc].expect("switch default");
                        let mut def_st = state.clone();
                        def_st.facts = {
                            let values = &self.b.func.values;
                            narrow_switch_default(src_v, *kind, cases, &state.facts, |id| {
                                values[id.index()].ty
                            })
                        };
                        let (way, from) = self.way_to_default(
                            &mut def_st,
                            *cur_b,
                            step.pc,
                            (*kind, cases),
                            (*src, src_v),
                            ti,
                        );
                        match from {
                            Some(from) if from == *cur_b => {
                                let values = &self.b.func.values;
                                push_target(&mut per_target, tc, def_st.facts, values);
                            }
                            Some(from) => self.record_edge(tc, from, &def_st)?,
                            None => {}
                        }
                        SwitchDefault::Block(way)
                    }
                };
                for (tc, arm_f) in per_target {
                    let mut arm_st = state.clone();
                    arm_st.facts = arm_f;
                    self.record_edge(tc, *cur_b, &arm_st)?;
                }
                self.b.func.blocks[(*cur_b).index()].term = Terminator::Switch {
                    src: src_v,
                    kind: *kind,
                    cases: ir_cases,
                    default,
                };
                *terminated = true;
            }
            DecodedOp::Allocate {
                slots,
                heap_words,
                live: live_n,
            } => {
                self.b.emit(
                    *cur_b,
                    None,
                    IrOp::Allocate {
                        slots: *slots,
                        heap_words: *heap_words,
                        live: *live_n,
                    },
                    step.pc,
                );
                state.clear_y();
                state.frame_size = *slots;
                // A region allocates the frame itself; a re-execution point right after it keeps
                // every exit on one side of the frame change, as after `deallocate` and `trim`.
                let r_new = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::AfterImpure,
                    step.next_pc,
                    0,
                    state,
                    step.live_after,
                )?;
                state.reexec = r_new;
            }
            DecodedOp::Deallocate { slots } => {
                self.b
                    .emit(*cur_b, None, IrOp::Deallocate { slots: *slots }, step.pc);
                state.clear_y();
                // If the dominating ReexecPoint depends on the pre-deallocate frame AND this
                // is not immediately followed by Return / tail-call, establish a post-effect
                // ReexecPoint with frame_size = 0 so no guard can roll back to a popped frame.
                let next_ends = self.decoded.get(step.idx + 1).is_some_and(|nx| {
                    matches!(
                        nx.op,
                        DecodedOp::Return
                            | DecodedOp::TailCallLocal { .. }
                            | DecodedOp::TailCallExt { .. }
                            | DecodedOp::TailCallFun { .. }
                            | DecodedOp::TailApply { .. }
                    )
                });
                if self.b.reexec_frame_sizes[state.reexec.index()] > 0 && !next_ends {
                    let r_new = self.b.add_reexec(
                        *cur_b,
                        ReexecKind::AfterImpure,
                        step.next_pc,
                        0,
                        state,
                        step.live_after,
                    )?;
                    state.reexec = r_new;
                }
            }
            DecodedOp::Trim { slots } => {
                self.b
                    .emit(*cur_b, None, IrOp::Trim { slots: *slots }, step.pc);
                state.trim_y(*slots);
                if self.b.reexec_frame_sizes[state.reexec.index()] > 0 {
                    let r_new = self.b.add_reexec(
                        *cur_b,
                        ReexecKind::AfterImpure,
                        step.next_pc,
                        0,
                        state,
                        step.live_after,
                    )?;
                    state.reexec = r_new;
                }
            }
            DecodedOp::TestHeap { words, live: lv } => {
                // The baseline state a collection at this test sees.
                let regs = (0..*lv)
                    .map(|r| state.defined_reg(r).map(|v| (r, v)))
                    .collect::<Result<_, _>>()?;
                self.b.emit(
                    *cur_b,
                    None,
                    IrOp::TestHeap {
                        words: *words,
                        live: *lv,
                        regs,
                        frame_size: state.frame_size,
                    },
                    step.pc,
                );
            }
            DecodedOp::InitYRegs(regs) => {
                self.b
                    .emit(*cur_b, None, IrOp::InitYRegs(regs.clone()), step.pc);
                let nil = self.b.const_val(Const::Immed(NIL_WORD));
                for &r in regs {
                    state.set_reg(r, nil);
                }
            }
            DecodedOp::GetList { src, hd, tl } => {
                let src_v = self.b.read_src(state, *src)?;
                let hd_v = hd.map(|_| {
                    let v = self.b.fresh_val(ValueKind::Tagged, TypeFact::ANY);
                    self.b
                        .emit_typed(*cur_b, Some(v), IrOp::GetHd(src_v), step.pc, state, true);
                    v
                });
                let tl_v = tl.map(|_| {
                    let v = self.b.fresh_val(ValueKind::Tagged, TypeFact::ANY);
                    self.b
                        .emit_typed(*cur_b, Some(v), IrOp::GetTl(src_v), step.pc, state, true);
                    v
                });
                if let (Some(r), Some(v)) = (hd, hd_v) {
                    state.set_reg(*r, v);
                }
                if let (Some(r), Some(v)) = (tl, tl_v) {
                    state.set_reg(*r, v);
                }
            }
            DecodedOp::PutCons { head, tail } => {
                let h = self.b.read_src(state, *head)?;
                let t = self.b.read_src(state, *tail)?;
                let v = self.b.fresh_val(ValueKind::Tagged, TypeFact::ANY);
                self.b.emit_typed(
                    *cur_b,
                    Some(v),
                    IrOp::MakeCons { head: h, tail: t },
                    step.pc,
                    state,
                    true,
                );
                state.build_heap_words(2);
                state.pending_cons = Some(v);
            }
            DecodedOp::AppendCons { head } => {
                let h = self.b.read_src(state, *head)?;
                let t = state
                    .pending_cons
                    .expect("`put_list2` decodes to `PutCons` first");
                let v = self.b.fresh_val(ValueKind::Tagged, TypeFact::ANY);
                self.b.emit_typed(
                    *cur_b,
                    Some(v),
                    IrOp::MakeCons { head: h, tail: t },
                    step.pc,
                    state,
                    true,
                );
                state.build_heap_words(2);
                state.pending_cons = Some(v);
            }
            DecodedOp::StoreCons { dst } => {
                let v = state
                    .pending_cons
                    .expect("`put_list2` decodes to `PutCons` first");
                state.set_reg(*dst, v);
            }
            #[cfg(target_arch = "aarch64")]
            DecodedOp::PutList { head, tail, dst } => {
                let h = self.b.read_src(state, *head)?;
                let t = self.b.read_src(state, *tail)?;
                let v = self.b.fresh_val(ValueKind::Tagged, TypeFact::ANY);
                self.b.emit_typed(
                    *cur_b,
                    Some(v),
                    IrOp::MakeCons { head: h, tail: t },
                    step.pc,
                    state,
                    true,
                );
                state.build_heap_words(2);
                state.set_reg(*dst, v);
            }
            DecodedOp::GetTupleElement { tuple, index, dst } => {
                let tv = self.b.read_src(state, *tuple)?;
                let v = self.b.fresh_val(ValueKind::Tagged, TypeFact::ANY);
                self.b.emit_typed(
                    *cur_b,
                    Some(v),
                    IrOp::GetTupleElement {
                        tuple: tv,
                        index: *index,
                    },
                    step.pc,
                    state,
                    true,
                );
                state.set_reg(*dst, v);
            }
            DecodedOp::GetTwoTupleElements {
                tuple,
                index,
                dst1,
                dst2,
            } => {
                let tv = self.b.read_src(state, *tuple)?;
                let v1 = self.b.fresh_val(ValueKind::Tagged, TypeFact::ANY);
                self.b.emit_typed(
                    *cur_b,
                    Some(v1),
                    IrOp::GetTupleElement {
                        tuple: tv,
                        index: *index,
                    },
                    step.pc,
                    state,
                    true,
                );
                let v2 = self.b.fresh_val(ValueKind::Tagged, TypeFact::ANY);
                self.b.emit_typed(
                    *cur_b,
                    Some(v2),
                    IrOp::GetTupleElement {
                        tuple: tv,
                        index: *index + 1,
                    },
                    step.pc,
                    state,
                    true,
                );
                state.set_reg(*dst1, v1);
                state.set_reg(*dst2, v2);
            }
            DecodedOp::GetTupleElementSwap {
                tuple,
                index,
                dst,
                other_dst,
            } => {
                let tv = self.b.read_src(state, *tuple)?;
                let old_other = state.get_reg(*other_dst);
                let elem = self.b.fresh_val(ValueKind::Tagged, TypeFact::ANY);
                self.b.emit_typed(
                    *cur_b,
                    Some(elem),
                    IrOp::GetTupleElement {
                        tuple: tv,
                        index: *index,
                    },
                    step.pc,
                    state,
                    true,
                );
                if let Some(old) = old_other {
                    state.set_reg(*dst, old);
                }
                state.set_reg(*other_dst, elem);
            }
            DecodedOp::MakeTuple { dst, elems } => {
                let vals = elems
                    .iter()
                    .map(|&s| self.b.read_src(state, s))
                    .collect::<Result<_, _>>()?;
                let v = self.b.fresh_val(ValueKind::Tagged, TypeFact::ANY);
                let words = 1 + u32::try_from(elems.len()).expect("tuple arity");
                self.b
                    .emit_typed(*cur_b, Some(v), IrOp::MakeTuple(vals), step.pc, state, true);
                state.build_heap_words(words);
                state.set_reg(*dst, v);
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}
