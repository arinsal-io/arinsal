//! SSA lowering of integer arithmetic, pure/guard BIFs, calls (local, external, fun, light
//! BIF), send, apply, yields, returns, and exits.

use super::{RegState, SsaCtx, StepCtx, collect_apply_args, collect_x_args};
use crate::build::BuildError;
use crate::build::cfg::local_fail_target;
use crate::build::decode::DecodedOp;
use crate::facts::{
    apply_op_operand_facts, try_fold_arith, try_fold_mul_add, try_fold_pure_bif,
    try_fold_unary_arith,
};
use arinsal_opt_ir::{
    ArithOp, BlockId, Const, IrOp, PureBifOp, ReexecKind, Terminator, TestOp, TypeFact, ValueId,
    ValueKind,
};
use smallvec::SmallVec;

impl SsaCtx<'_> {
    pub(super) fn lower_compute_op(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        terminated: &mut bool,
        step: StepCtx,
        op: &DecodedOp,
    ) -> Result<(), BuildError> {
        match op {
            DecodedOp::Arith {
                op: aop,
                fail,
                lhs,
                rhs,
                dst,
            } => {
                let lv = self.b.read_src(state, *lhs, *cur_b)?;
                let rv = self.b.read_src(state, *rhs, *cur_b)?;
                let folded = {
                    let values = &self.b.func.values;
                    try_fold_arith(*aop, lv, rv, &state.facts, |id| values[id.index()].ty)
                };
                if let Some(c) = folded {
                    let cv = self.b.const_val(c);
                    self.b.stats.constants_folded += 1;
                    self.b.func.blocks[(*cur_b).index()].removed_checks += 1;
                    state.set_reg(*dst, cv);
                    if local_fail_target(*fail, self.hdr.func_label).is_some() {
                        let ok_cfg = self.cfg.block_of(step.idx + 1);
                        self.b.stats.branches_folded += 1;
                        self.b.func.blocks[(*cur_b).index()].term =
                            Terminator::Jump(self.cfg_to_ir[ok_cfg].expect("ok"));
                        self.record_edge(ok_cfg, *cur_b, state)?;
                        *terminated = true;
                    }
                    return Ok(());
                }
                let v = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                if let Some(fl) = local_fail_target(*fail, self.hdr.func_label) {
                    let op = IrOp::Arith {
                        op: *aop,
                        lhs: lv,
                        rhs: rv,
                        reexec: None,
                        raises: false,
                    };
                    self.b
                        .emit_typed(*cur_b, Some(v), op.clone(), step.pc, state, false);
                    let ok_cfg = self.cfg.block_of(step.idx + 1);
                    let fail_cfg = self.resolve_cfg_block(fl);
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::GuardFailBranch {
                        ok_bb: self.cfg_to_ir[ok_cfg].expect("ok"),
                        fail_bb: self.cfg_to_ir[fail_cfg].expect("fail"),
                    };
                    self.record_edge(fail_cfg, *cur_b, state)?;
                    {
                        let values = &self.b.func.values;
                        apply_op_operand_facts(&op, &mut state.facts, |id| values[id.index()].ty);
                    }
                    state.set_reg(*dst, v);
                    self.record_edge(ok_cfg, *cur_b, state)?;
                    *terminated = true;
                } else {
                    self.b.emit_typed(
                        *cur_b,
                        Some(v),
                        IrOp::Arith {
                            op: *aop,
                            lhs: lv,
                            rhs: rv,
                            reexec: Some(state.reexec),
                            raises: *fail == 0,
                        },
                        step.pc,
                        state,
                        true,
                    );
                    state.set_reg(*dst, v);
                }
            }
            DecodedOp::MulAdd {
                fail,
                lhs,
                rhs,
                addend,
                dst,
            } => {
                let lv = self.b.read_src(state, *lhs, *cur_b)?;
                let rv = self.b.read_src(state, *rhs, *cur_b)?;
                let av = self.b.read_addend(state, *addend, [lv, rv], *cur_b)?;
                let folded = {
                    let values = &self.b.func.values;
                    try_fold_mul_add(lv, rv, av, &state.facts, |id| values[id.index()].ty)
                };
                if let Some(c) = folded {
                    let cv = self.b.const_val(c);
                    self.b.stats.constants_folded += 1;
                    self.b.func.blocks[(*cur_b).index()].removed_checks += 1;
                    state.set_reg(*dst, cv);
                    if local_fail_target(*fail, self.hdr.func_label).is_some() {
                        let ok_cfg = self.cfg.block_of(step.idx + 1);
                        self.b.stats.branches_folded += 1;
                        self.b.func.blocks[(*cur_b).index()].term =
                            Terminator::Jump(self.cfg_to_ir[ok_cfg].expect("ok"));
                        self.record_edge(ok_cfg, *cur_b, state)?;
                        *terminated = true;
                    }
                    return Ok(());
                }
                let v = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                if let Some(fl) = local_fail_target(*fail, self.hdr.func_label) {
                    let op = IrOp::MulAdd {
                        lhs: lv,
                        rhs: rv,
                        addend: av,
                        reexec: None,
                    };
                    self.b
                        .emit_typed(*cur_b, Some(v), op.clone(), step.pc, state, false);
                    let ok_cfg = self.cfg.block_of(step.idx + 1);
                    let fail_cfg = self.resolve_cfg_block(fl);
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::GuardFailBranch {
                        ok_bb: self.cfg_to_ir[ok_cfg].expect("ok"),
                        fail_bb: self.cfg_to_ir[fail_cfg].expect("fail"),
                    };
                    self.record_edge(fail_cfg, *cur_b, state)?;
                    {
                        let values = &self.b.func.values;
                        apply_op_operand_facts(&op, &mut state.facts, |id| values[id.index()].ty);
                    }
                    state.set_reg(*dst, v);
                    self.record_edge(ok_cfg, *cur_b, state)?;
                    *terminated = true;
                } else {
                    self.b.emit_typed(
                        *cur_b,
                        Some(v),
                        IrOp::MulAdd {
                            lhs: lv,
                            rhs: rv,
                            addend: av,
                            reexec: Some(state.reexec),
                        },
                        step.pc,
                        state,
                        true,
                    );
                    state.set_reg(*dst, v);
                }
            }
            DecodedOp::UnaryArith {
                op: uop,
                fail,
                src,
                dst,
            } => {
                let sv = self.b.read_src(state, *src, *cur_b)?;
                let folded = {
                    let values = &self.b.func.values;
                    try_fold_unary_arith(*uop, sv, &state.facts, |id| values[id.index()].ty)
                };
                if let Some(c) = folded {
                    let cv = self.b.const_val(c);
                    self.b.stats.constants_folded += 1;
                    self.b.func.blocks[(*cur_b).index()].removed_checks += 1;
                    state.set_reg(*dst, cv);
                    if local_fail_target(*fail, self.hdr.func_label).is_some() {
                        let ok_cfg = self.cfg.block_of(step.idx + 1);
                        self.b.stats.branches_folded += 1;
                        self.b.func.blocks[(*cur_b).index()].term =
                            Terminator::Jump(self.cfg_to_ir[ok_cfg].expect("ok"));
                        self.record_edge(ok_cfg, *cur_b, state)?;
                        *terminated = true;
                    }
                    return Ok(());
                }
                let v = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                if let Some(fl) = local_fail_target(*fail, self.hdr.func_label) {
                    let op = IrOp::UnaryArith {
                        op: *uop,
                        src: sv,
                        reexec: None,
                        raises: false,
                    };
                    self.b
                        .emit_typed(*cur_b, Some(v), op.clone(), step.pc, state, false);
                    let ok_cfg = self.cfg.block_of(step.idx + 1);
                    let fail_cfg = self.resolve_cfg_block(fl);
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::GuardFailBranch {
                        ok_bb: self.cfg_to_ir[ok_cfg].expect("ok"),
                        fail_bb: self.cfg_to_ir[fail_cfg].expect("fail"),
                    };
                    self.record_edge(fail_cfg, *cur_b, state)?;
                    {
                        let values = &self.b.func.values;
                        apply_op_operand_facts(&op, &mut state.facts, |id| values[id.index()].ty);
                    }
                    state.set_reg(*dst, v);
                    self.record_edge(ok_cfg, *cur_b, state)?;
                    *terminated = true;
                } else {
                    self.b.emit_typed(
                        *cur_b,
                        Some(v),
                        IrOp::UnaryArith {
                            op: *uop,
                            src: sv,
                            reexec: Some(state.reexec),
                            raises: *fail == 0,
                        },
                        step.pc,
                        state,
                        true,
                    );
                    state.set_reg(*dst, v);
                }
            }
            DecodedOp::DivRem {
                first,
                fail,
                lhs,
                rhs,
                quo,
                rem,
            } => {
                let lv = self.b.read_src(state, *lhs, *cur_b)?;
                let rv = self.b.read_src(state, *rhs, *cur_b)?;
                let folded = {
                    let values = &self.b.func.values;
                    let q = try_fold_arith(ArithOp::IntDiv, lv, rv, &state.facts, |id| {
                        values[id.index()].ty
                    });
                    let m = try_fold_arith(ArithOp::Rem, lv, rv, &state.facts, |id| {
                        values[id.index()].ty
                    });
                    q.zip(m)
                };
                if let Some((qc, mc)) = folded {
                    let qv = self.b.const_val(qc);
                    let mv = self.b.const_val(mc);
                    self.b.stats.constants_folded += 2;
                    self.b.func.blocks[(*cur_b).index()].removed_checks += 1;
                    state.set_reg(*quo, qv);
                    state.set_reg(*rem, mv);
                    if local_fail_target(*fail, self.hdr.func_label).is_some() {
                        let ok_cfg = self.cfg.block_of(step.idx + 1);
                        self.b.stats.branches_folded += 1;
                        self.b.func.blocks[(*cur_b).index()].term =
                            Terminator::Jump(self.cfg_to_ir[ok_cfg].expect("ok"));
                        self.record_edge(ok_cfg, *cur_b, state)?;
                        *terminated = true;
                    }
                    return Ok(());
                }
                let qv = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::INTEGER);
                let mv = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::INTEGER);
                // The first of the two is the one that fails.
                let [(op1, v1), (op2, v2)] = match first {
                    ArithOp::Rem => [(ArithOp::Rem, mv), (ArithOp::IntDiv, qv)],
                    _ => [(ArithOp::IntDiv, qv), (ArithOp::Rem, mv)],
                };
                if let Some(fl) = local_fail_target(*fail, self.hdr.func_label) {
                    let op = IrOp::Arith {
                        op: op1,
                        lhs: lv,
                        rhs: rv,
                        reexec: None,
                        raises: false,
                    };
                    self.b
                        .emit_typed(*cur_b, Some(v1), op.clone(), step.pc, state, false);
                    let ok_cfg = self.cfg.block_of(step.idx + 1);
                    let fail_cfg = self.resolve_cfg_block(fl);
                    let rem_b = self.b.new_block(None, false);
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::GuardFailBranch {
                        ok_bb: rem_b,
                        fail_bb: self.cfg_to_ir[fail_cfg].expect("fail"),
                    };
                    self.record_edge(fail_cfg, *cur_b, state)?;
                    {
                        let values = &self.b.func.values;
                        apply_op_operand_facts(&op, &mut state.facts, |id| values[id.index()].ty);
                    }
                    self.b.emit_typed(
                        rem_b,
                        Some(v2),
                        IrOp::Arith {
                            op: op2,
                            lhs: lv,
                            rhs: rv,
                            reexec: None,
                            raises: false,
                        },
                        step.pc,
                        state,
                        true,
                    );
                    self.b.func.blocks[rem_b.index()].term =
                        Terminator::Jump(self.cfg_to_ir[ok_cfg].expect("ok"));
                    state.set_reg(*quo, qv);
                    state.set_reg(*rem, mv);
                    self.record_edge(ok_cfg, rem_b, state)?;
                    *terminated = true;
                } else {
                    self.b.emit_typed(
                        *cur_b,
                        Some(v1),
                        IrOp::Arith {
                            op: op1,
                            lhs: lv,
                            rhs: rv,
                            reexec: Some(state.reexec),
                            raises: *fail == 0,
                        },
                        step.pc,
                        state,
                        true,
                    );
                    self.b.emit_typed(
                        *cur_b,
                        Some(v2),
                        IrOp::Arith {
                            op: op2,
                            lhs: lv,
                            rhs: rv,
                            reexec: None,
                            raises: false,
                        },
                        step.pc,
                        state,
                        true,
                    );
                    state.set_reg(*quo, qv);
                    state.set_reg(*rem, mv);
                }
            }
            DecodedOp::PureBif {
                op: bop,
                fail,
                args,
                dst,
            } => {
                let av: SmallVec<[ValueId; 3]> = args
                    .iter()
                    .map(|&s| self.b.read_src(state, s, *cur_b))
                    .collect::<Result<_, _>>()?;
                let folded = {
                    let values = &self.b.func.values;
                    try_fold_pure_bif(*bop, &av, &state.facts, |id| values[id.index()].ty)
                };
                if let Some(c) = folded {
                    let cv = self.b.const_val(c);
                    self.b.stats.constants_folded += 1;
                    self.b.func.blocks[(*cur_b).index()].removed_checks += 1;
                    state.set_reg(*dst, cv);
                    if local_fail_target(*fail, self.hdr.func_label).is_some() {
                        let ok_cfg = self.cfg.block_of(step.idx + 1);
                        self.b.stats.branches_folded += 1;
                        self.b.func.blocks[(*cur_b).index()].term =
                            Terminator::Jump(self.cfg_to_ir[ok_cfg].expect("ok"));
                        self.record_edge(ok_cfg, *cur_b, state)?;
                        *terminated = true;
                    }
                    return Ok(());
                }
                let v = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                let infallible = matches!(
                    bop,
                    PureBifOp::Min
                        | PureBifOp::Max
                        | PureBifOp::Hd
                        | PureBifOp::Tl
                        | PureBifOp::Node0
                        | PureBifOp::SelfPid
                        | PureBifOp::IsEqExact
                        | PureBifOp::IsNeExact
                        | PureBifOp::IsGe
                        | PureBifOp::IsLt
                );
                if let Some(fl) = local_fail_target(*fail, self.hdr.func_label) {
                    let op = IrOp::PureBif {
                        op: *bop,
                        args: av,
                        reexec: None,
                    };
                    self.b
                        .emit_typed(*cur_b, Some(v), op.clone(), step.pc, state, false);
                    let ok_cfg = self.cfg.block_of(step.idx + 1);
                    let fail_cfg = self.resolve_cfg_block(fl);
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::GuardFailBranch {
                        ok_bb: self.cfg_to_ir[ok_cfg].expect("ok"),
                        fail_bb: self.cfg_to_ir[fail_cfg].expect("fail"),
                    };
                    self.record_edge(fail_cfg, *cur_b, state)?;
                    {
                        let values = &self.b.func.values;
                        apply_op_operand_facts(&op, &mut state.facts, |id| values[id.index()].ty);
                    }
                    state.set_reg(*dst, v);
                    self.record_edge(ok_cfg, *cur_b, state)?;
                    *terminated = true;
                } else {
                    self.b.emit_typed(
                        *cur_b,
                        Some(v),
                        IrOp::PureBif {
                            op: *bop,
                            args: av,
                            reexec: (!infallible).then_some(state.reexec),
                        },
                        step.pc,
                        state,
                        true,
                    );
                    state.set_reg(*dst, v);
                }
            }
            DecodedOp::GuardBif {
                bif_fn,
                fail,
                args,
                dst,
            } => {
                let av: SmallVec<[ValueId; 3]> = args
                    .iter()
                    .map(|&s| self.b.read_src(state, s, *cur_b))
                    .collect::<Result<_, _>>()?;
                let v = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                // A BIF that returns a value may have built it in a heap fragment: the region
                // re-executes from after it (an `AfterImpure` point), never runs it twice. One
                // that fails has built nothing, so its fail edge keeps the point before it.
                if let Some(fl) = local_fail_target(*fail, self.hdr.func_label) {
                    self.b.emit_typed(
                        *cur_b,
                        Some(v),
                        IrOp::GuardBif {
                            bif_fn: *bif_fn,
                            args: av,
                            reexec: None,
                        },
                        step.pc,
                        state,
                        false,
                    );
                    let ok_cfg = self.cfg.block_of(step.idx + 1);
                    let fail_cfg = self.resolve_cfg_block(fl);
                    let ok_step = self.b.new_block(None, false);
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::GuardFailBranch {
                        ok_bb: ok_step,
                        fail_bb: self.cfg_to_ir[fail_cfg].expect("fail"),
                    };
                    self.record_edge(fail_cfg, *cur_b, state)?;
                    state.set_reg(*dst, v);
                    let r_ok = self.b.add_reexec(
                        ok_step,
                        ReexecKind::AfterImpure,
                        step.next_pc,
                        0,
                        state,
                        step.live_after,
                    )?;
                    state.reexec = r_ok;
                    self.b.func.blocks[ok_step.index()].term =
                        Terminator::Jump(self.cfg_to_ir[ok_cfg].expect("ok"));
                    self.record_edge(ok_cfg, ok_step, state)?;
                    *terminated = true;
                } else {
                    self.b.emit_typed(
                        *cur_b,
                        Some(v),
                        IrOp::GuardBif {
                            bif_fn: *bif_fn,
                            args: av,
                            reexec: Some(state.reexec),
                        },
                        step.pc,
                        state,
                        false,
                    );
                    state.set_reg(*dst, v);
                    let r_after = self.b.add_reexec(
                        *cur_b,
                        ReexecKind::AfterImpure,
                        step.next_pc,
                        0,
                        state,
                        step.live_after,
                    )?;
                    state.reexec = r_after;
                }
            }

            // --- Impure instructions (establish AfterImpure ReexecPoint right after) ---
            DecodedOp::CallLocal { target, arity } => {
                let args = collect_x_args(state, *arity)?;
                let ret = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                self.b.emit(
                    *cur_b,
                    Some(ret),
                    IrOp::CallLocal {
                        target_label: *target,
                        is_self: *target == self.hdr.entry_label,
                        args,
                    },
                    step.pc,
                );
                state.clear_x();
                state.set_reg(0, ret);
                let r_after = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::AfterImpure,
                    step.next_pc,
                    0,
                    state,
                    step.live_after,
                )?;
                state.reexec = r_after;
            }
            DecodedOp::CallExt { export, arity } => {
                let args = collect_x_args(state, *arity)?;
                let ret = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                self.b.emit(
                    *cur_b,
                    Some(ret),
                    IrOp::CallExt {
                        export: *export,
                        is_self: Some(*export) == self.hdr.self_import,
                        args,
                    },
                    step.pc,
                );
                state.clear_x();
                state.set_reg(0, ret);
                let r_after = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::AfterImpure,
                    step.next_pc,
                    0,
                    state,
                    step.live_after,
                )?;
                state.reexec = r_after;
            }
            DecodedOp::CallLightBif {
                bif_fn,
                export,
                arity,
            } => {
                // The baseline state the call runs from: the region writes it to the baseline
                // registers and calls with the baseline frame.
                let r_at = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::BeforeOpaque,
                    step.pc,
                    0,
                    state,
                    self.cfg.live[step.idx],
                )?;
                state.reexec = r_at;
                let args = collect_x_args(state, *arity)?;
                let ret = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                self.b.emit(
                    *cur_b,
                    Some(ret),
                    IrOp::CallLightBif {
                        bif_fn: *bif_fn,
                        export: *export,
                        args,
                    },
                    step.pc,
                );
                state.clear_x();
                state.set_reg(0, ret);
                let r_after = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::AfterImpure,
                    step.next_pc,
                    0,
                    state,
                    step.live_after,
                )?;
                state.reexec = r_after;
            }
            DecodedOp::CallFun {
                arity,
                fun_reg,
                tag,
                ..
            } => {
                let args = collect_x_args(state, *arity)?;
                let (f_reg, f_ti) = fun_reg.unwrap_or((*arity, 0));
                let fun_val = self.b.read_typed_reg(state, f_reg, f_ti, *cur_b)?;
                let ret = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                self.b.emit(
                    *cur_b,
                    Some(ret),
                    IrOp::CallFun {
                        fun_val,
                        args,
                        tag: *tag,
                    },
                    step.pc,
                );
                state.clear_x();
                state.set_reg(0, ret);
                let r_after = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::AfterImpure,
                    step.next_pc,
                    0,
                    state,
                    step.live_after,
                )?;
                state.reexec = r_after;
            }
            DecodedOp::Apply {
                arity,
                fixed_arity,
                has_module,
            } => {
                let super::ApplyArgs {
                    args,
                    module,
                    function,
                } = collect_apply_args(state, *arity, *fixed_arity, *has_module)?;
                let ret = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                self.b.emit(
                    *cur_b,
                    Some(ret),
                    IrOp::Apply {
                        args,
                        module,
                        function,
                    },
                    step.pc,
                );
                state.clear_x();
                state.set_reg(0, ret);
                let r_after = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::AfterImpure,
                    step.next_pc,
                    0,
                    state,
                    step.live_after,
                )?;
                state.reexec = r_after;
            }
            DecodedOp::Send => {
                let dest = state.defined_reg(0)?;
                let msg = state.defined_reg(1)?;
                let ret = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::ANY);
                self.b
                    .emit(*cur_b, Some(ret), IrOp::Send { dest, msg }, step.pc);
                state.clear_x();
                state.set_reg(0, ret);
                let r_after = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::AfterImpure,
                    step.next_pc,
                    0,
                    state,
                    step.live_after,
                )?;
                state.reexec = r_after;
            }

            DecodedOp::Yield => {
                // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_i_yield): the
                // process is scheduled out and resumes with `x0 = true`.
                self.b.emit(*cur_b, None, IrOp::Yield, step.pc);
                state.clear_x();
                state.set_reg(0, self.b.const_val(Const::Immed(arinsal_opt_ir::TRUE_WORD)));
                let r_after = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::AfterImpure,
                    step.next_pc,
                    0,
                    state,
                    step.live_after,
                )?;
                state.reexec = r_after;
            }

            // --- Terminators ---
            DecodedOp::TailCallLocal {
                target,
                arity,
                dealloc,
            } => {
                if let Some(slots) = dealloc {
                    self.b
                        .emit(*cur_b, None, IrOp::Deallocate { slots: *slots }, step.pc);
                    state.clear_y();
                }
                if *target == self.hdr.entry_label {
                    // Self tail call -> loop back-edge to LoopHead!
                    let loop_head = self.cfg_to_ir[0].expect("loop head");
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::Jump(loop_head);
                    self.record_edge(0, *cur_b, state)?;
                } else {
                    let args = collect_x_args(state, *arity)?;
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::TailCallLocal {
                        target_label: *target,
                        recursive: self.hdr.recursive_tail_targets.contains(target),
                        args,
                    };
                }
                *terminated = true;
            }
            DecodedOp::TailCallExt {
                export,
                arity,
                dealloc,
            } if Some(*export) == self.hdr.self_import => {
                // Self tail call through the export: a back edge to the loop head while the
                // export's active address is this function's entry, else the call itself (traced,
                // reloaded or save_calls).
                if let Some(slots) = dealloc {
                    self.b
                        .emit(*cur_b, None, IrOp::Deallocate { slots: *slots }, step.pc);
                    state.clear_y();
                }
                let back_b = self.b.new_block(None, false);
                let call_b = self.b.new_block(None, false);
                self.b.func.blocks[(*cur_b).index()].term = Terminator::Branch {
                    test: TestOp::IsSelfExport { export: *export },
                    args: SmallVec::new(),
                    then_bb: back_b,
                    else_bb: call_b,
                };
                let loop_head = self.cfg_to_ir[0].expect("loop head");
                self.b.func.blocks[back_b.index()].term = Terminator::Jump(loop_head);
                self.record_edge(0, back_b, state)?;
                let args = collect_x_args(state, *arity)?;
                self.b.func.blocks[call_b.index()].term = Terminator::TailCallExt {
                    export: *export,
                    args,
                };
                *terminated = true;
            }
            DecodedOp::TailCallExt {
                export,
                arity,
                dealloc,
            } => {
                let args = collect_x_args(state, *arity)?;
                if let Some(slots) = dealloc {
                    self.b
                        .emit(*cur_b, None, IrOp::Deallocate { slots: *slots }, step.pc);
                }
                self.b.func.blocks[(*cur_b).index()].term = Terminator::TailCallExt {
                    export: *export,
                    args,
                };
                *terminated = true;
            }
            DecodedOp::TailCallBifMfa {
                module,
                function,
                arity,
            } => {
                let args = collect_x_args(state, *arity)?;
                self.b.func.blocks[(*cur_b).index()].term = Terminator::TailCallBifMfa {
                    module: *module,
                    function: *function,
                    arity: *arity,
                    args,
                };
                *terminated = true;
            }
            DecodedOp::TailCallFun {
                arity,
                fun_reg,
                tag,
                dealloc,
            } => {
                let args = collect_x_args(state, *arity)?;
                let (f_reg, f_ti) = fun_reg.unwrap_or((*arity, 0));
                let fun_val = self.b.read_typed_reg(state, f_reg, f_ti, *cur_b)?;
                if let Some(slots) = dealloc {
                    self.b
                        .emit(*cur_b, None, IrOp::Deallocate { slots: *slots }, step.pc);
                }
                self.b.func.blocks[(*cur_b).index()].term = Terminator::TailCallFun {
                    fun_val,
                    args,
                    tag: *tag,
                };
                *terminated = true;
            }
            DecodedOp::TailApply {
                arity,
                fixed_arity,
                has_module,
                dealloc,
            } => {
                let super::ApplyArgs {
                    args,
                    module,
                    function,
                } = collect_apply_args(state, *arity, *fixed_arity, *has_module)?;
                if let Some(slots) = dealloc {
                    self.b
                        .emit(*cur_b, None, IrOp::Deallocate { slots: *slots }, step.pc);
                }
                self.b.func.blocks[(*cur_b).index()].term = Terminator::TailApply {
                    args,
                    module,
                    function,
                };
                *terminated = true;
            }
            DecodedOp::Return => {
                let ret = state.defined_reg(0)?;
                self.b.func.blocks[(*cur_b).index()].term = Terminator::Return(ret);
                *terminated = true;
            }
            DecodedOp::Exit { reason, .. } => {
                self.b.func.blocks[(*cur_b).index()].term = Terminator::ExitToBaseline {
                    reexec: state.reexec,
                    reason: *reason,
                };
                *terminated = true;
            }

            _ => unreachable!("handled by lower_data_op"),
        }
        Ok(())
    }
}
