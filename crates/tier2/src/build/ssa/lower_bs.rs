//! SSA lowering of binary-matching and opaque binary-construction instructions.

use super::{RegState, SsaCtx, StepCtx};
use crate::build::BuildError;
use crate::build::cfg::local_fail_target;
use crate::build::decode::{
    BUILD_SUB_BITSTRING_HEAP_NEED, DecodedBsSize, DecodedOp, ERL_SUB_BITS_SIZE, bs_int_heap_need,
    extracted_bitstring_size,
};
use crate::facts::apply_op_operand_facts;
use arinsal_opt_ir::{
    BlockId, BsCreateSegment, BsCtxInfo, BsSize, IrOp, ReexecId, ReexecKind, Reg, Terminator,
    TypeFact, ValueId, ValueKind, type_bits,
};

/// `FLOAT_SIZE_OBJECT` (2 words on 64-bit).
const FLOAT_HEAP_NEED: u32 = 2;

/// Heap words a binary segment of `size` builds (`erts_extracted_bitstring_size`, or
/// `BUILD_SUB_BITSTRING_HEAP_NEED` when the size is not known).
fn bs_bin_heap_need(size: BsSize) -> u32 {
    match size {
        BsSize::ConstBits(bits) => extracted_bitstring_size(bits),
        BsSize::Dynamic { .. } => BUILD_SUB_BITSTRING_HEAP_NEED,
    }
}

/// Heap words `op` builds on the heap when it succeeds, for the builder's heap count: a
/// constant-size binary segment (`erts_extracted_bitstring_size`). A join whose paths built
/// different amounts gets a re-execution point, as erts' `HTOP` at a `bs_match` fail label holds
/// the segments the failed match already built on that path only.
fn bs_built_words(op: &IrOp) -> u32 {
    match *op {
        IrOp::BsGetBinary {
            size: BsSize::ConstBits(bits),
            ..
        } => extracted_bitstring_size(bits),
        _ => 0,
    }
}

/// Heap words an integer segment of `size` builds (`BIG_NEED_FOR_BITS`; a dynamic size is
/// tested by the runtime call).
fn bs_int_heap_need_of(size: BsSize) -> u32 {
    match size {
        BsSize::ConstBits(bits) => bs_int_heap_need(bits),
        BsSize::Dynamic { .. } => 0,
    }
}

impl SsaCtx<'_> {
    fn lower_bs_size(
        &mut self,
        state: &mut RegState,
        sz: DecodedBsSize,
        cur_b: BlockId,
    ) -> Result<BsSize, BuildError> {
        Ok(match sz {
            DecodedBsSize::ConstBits(bits) => BsSize::ConstBits(bits),
            DecodedBsSize::Dynamic { size, unit } => BsSize::Dynamic {
                size: self.b.read_src(state, size, cur_b)?,
                unit,
            },
        })
    }

    /// Emits a pure fallible binary-matching instruction with exact `GuardFailBranch` / `ReexecId`
    /// handling.
    #[allow(clippy::too_many_arguments)]
    fn emit_fallible_bs(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        terminated: &mut bool,
        step: StepCtx,
        fail: u32,
        can_fail_when_no_local: bool,
        dst: Option<(Reg, ValueId)>,
        make_op: impl FnOnce(Option<ReexecId>) -> IrOp,
    ) -> Result<(), BuildError> {
        let dst_val = dst.map(|(_, v)| v);
        if let Some(fl) = local_fail_target(fail, self.hdr.func_label) {
            let op = make_op(None);
            self.b
                .emit_typed(*cur_b, dst_val, op.clone(), step.pc, state, false);
            let ok_cfg = self.cfg.block_of(step.idx + 1);
            let fail_cfg = self.resolve_cfg_block(fl);
            self.b.func.blocks[(*cur_b).index()].term = Terminator::GuardFailBranch {
                ok_bb: self.cfg_to_ir[ok_cfg].expect("ok"),
                fail_bb: self.cfg_to_ir[fail_cfg].expect("fail"),
            };
            self.record_edge(fail_cfg, *cur_b, state)?;
            state.build_heap_words(bs_built_words(&op));
            {
                let values = &self.b.func.values;
                apply_op_operand_facts(&op, &mut state.facts, |id| values[id.index()].ty);
            }
            if let Some((r, v)) = dst {
                state.set_reg(r, v);
            }
            self.record_edge(ok_cfg, *cur_b, state)?;
            *terminated = true;
        } else {
            let reexec = can_fail_when_no_local.then_some(state.reexec);
            let op = make_op(reexec);
            state.build_heap_words(bs_built_words(&op));
            self.b.emit_typed(*cur_b, dst_val, op, step.pc, state, true);
            if let Some((r, v)) = dst {
                state.set_reg(r, v);
            }
        }
        Ok(())
    }

    /// Folds a local-fail branch to its `ok` successor when dominating facts prove an op cannot
    /// fail.
    fn fold_ok_branch(
        &mut self,
        state: &RegState,
        cur_b: &mut BlockId,
        terminated: &mut bool,
        step: StepCtx,
        fail: u32,
    ) -> Result<(), BuildError> {
        if local_fail_target(fail, self.hdr.func_label).is_some() {
            let ok_cfg = self.cfg.block_of(step.idx + 1);
            self.b.stats.branches_folded += 1;
            self.b.func.blocks[(*cur_b).index()].term =
                Terminator::Jump(self.cfg_to_ir[ok_cfg].expect("ok"));
            self.record_edge(ok_cfg, *cur_b, state)?;
            *terminated = true;
        }
        Ok(())
    }

    pub(super) fn lower_bs_op(
        &mut self,
        state: &mut RegState,
        cur_b: &mut BlockId,
        terminated: &mut bool,
        step: StepCtx,
        op: &DecodedOp,
    ) -> Result<bool, BuildError> {
        match op {
            DecodedOp::BsStartMatch {
                src,
                live,
                fail,
                dst,
            } => {
                let sv = self.b.read_typed_reg(state, src.0, src.1, *cur_b)?;
                let src_unit = {
                    let values = &self.b.func.values;
                    let sf = state.facts.get(sv, |id| values[id.index()].ty);
                    if sf.bits & type_bits::BITSTRING != 0 {
                        sf.bitstring_unit
                    } else {
                        1
                    }
                };
                let v = self
                    .b
                    .fresh_val(ValueKind::MatchCtx, 0, TypeFact::bitstring(src_unit));
                state.facts.set_bs_ctx(v, BsCtxInfo::start(src_unit));
                // `bs_start_match3 {f,0}` never fails (`instr_bs.cpp`: compiler proves bitstring/ctx).
                let can_fail = *fail != 0;
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    can_fail,
                    Some((*dst, v)),
                    |reexec| IrOp::BsStartMatch {
                        src: sv,
                        live: *live,
                        heap_need: ERL_SUB_BITS_SIZE,
                        reexec,
                    },
                )?;
            }
            DecodedOp::BsEnsureAtLeast {
                fail,
                ctx,
                bits,
                unit,
            } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                if state.facts.bs_ctx(cv).can_satisfy(*bits, *unit) {
                    self.b.stats.guards_eliminated += 1;
                    self.fold_ok_branch(state, cur_b, terminated, step, *fail)?;
                    return Ok(true);
                }
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    None,
                    |reexec| IrOp::BsEnsureAtLeast {
                        cursor: None,
                        ctx: cv,
                        bits: *bits,
                        unit: *unit,
                        reexec,
                    },
                )?;
            }
            DecodedOp::BsEnsureExactly { fail, ctx, bits } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                if state.facts.bs_ctx(cv).can_satisfy_exact(*bits) {
                    self.b.stats.guards_eliminated += 1;
                    self.fold_ok_branch(state, cur_b, terminated, step, *fail)?;
                    return Ok(true);
                }
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    None,
                    |reexec| IrOp::BsEnsureExactly {
                        cursor: None,
                        ctx: cv,
                        bits: *bits,
                        reexec,
                    },
                )?;
            }
            DecodedOp::BsGetInteger {
                fail,
                ctx,
                live,
                size,
                flags,
                dst,
                in_bs_match,
            } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                let ir_size = self.lower_bs_size(state, *size, *cur_b)?;
                let heap_need = bs_int_heap_need_of(ir_size);
                let dominated = match ir_size {
                    BsSize::ConstBits(bits) => state.facts.bs_ctx(cv).can_satisfy(bits, 1),
                    BsSize::Dynamic { .. } => false,
                };
                let checked = !*in_bs_match && !dominated;
                let v = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::INTEGER);
                if !checked {
                    self.b.emit_typed(
                        *cur_b,
                        Some(v),
                        IrOp::BsGetInteger {
                            cursor: None,
                            ctx: cv,
                            size: ir_size,
                            flags: *flags,
                            live: *live,
                            heap_need,
                            checked: false,
                            reexec: None,
                        },
                        step.pc,
                        state,
                        true,
                    );
                    state.set_reg(*dst, v);
                    if !*in_bs_match {
                        self.fold_ok_branch(state, cur_b, terminated, step, *fail)?;
                    }
                } else {
                    self.emit_fallible_bs(
                        state,
                        cur_b,
                        terminated,
                        step,
                        *fail,
                        true,
                        Some((*dst, v)),
                        |reexec| IrOp::BsGetInteger {
                            cursor: None,
                            ctx: cv,
                            size: ir_size,
                            flags: *flags,
                            live: *live,
                            heap_need,
                            checked: true,
                            reexec,
                        },
                    )?;
                }
            }
            DecodedOp::BsGetBinary {
                fail,
                ctx,
                live,
                size,
                unit,
                dst,
                in_bs_match,
            } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                let ir_size = self.lower_bs_size(state, *size, *cur_b)?;
                let heap_need = bs_bin_heap_need(ir_size);
                let dominated = match ir_size {
                    BsSize::ConstBits(bits) => state.facts.bs_ctx(cv).can_satisfy(bits, 1),
                    BsSize::Dynamic { .. } => false,
                };
                let checked = !*in_bs_match && !dominated;
                let v = self
                    .b
                    .fresh_val(ValueKind::Tagged, 0, TypeFact::bitstring(*unit));
                if !checked {
                    self.b.emit_typed(
                        *cur_b,
                        Some(v),
                        IrOp::BsGetBinary {
                            cursor: None,
                            ctx: cv,
                            size: ir_size,
                            unit: *unit,
                            live: *live,
                            heap_need,
                            checked: false,
                            reexec: None,
                        },
                        step.pc,
                        state,
                        true,
                    );
                    state.set_reg(*dst, v);
                    if let BsSize::ConstBits(bits) = ir_size {
                        state.build_heap_words(extracted_bitstring_size(bits));
                    }
                    if !*in_bs_match {
                        self.fold_ok_branch(state, cur_b, terminated, step, *fail)?;
                    }
                } else {
                    self.emit_fallible_bs(
                        state,
                        cur_b,
                        terminated,
                        step,
                        *fail,
                        true,
                        Some((*dst, v)),
                        |reexec| IrOp::BsGetBinary {
                            cursor: None,
                            ctx: cv,
                            size: ir_size,
                            unit: *unit,
                            live: *live,
                            heap_need,
                            checked: true,
                            reexec,
                        },
                    )?;
                }
            }
            DecodedOp::BsGetBinaryAll {
                fail,
                ctx,
                live,
                unit,
                dst,
            } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                let v = self
                    .b
                    .fresh_val(ValueKind::Tagged, 0, TypeFact::bitstring(*unit));
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    Some((*dst, v)),
                    |reexec| IrOp::BsGetBinaryAll {
                        cursor: None,
                        ctx: cv,
                        unit: *unit,
                        live: *live,
                        heap_need: BUILD_SUB_BITSTRING_HEAP_NEED,
                        reexec,
                    },
                )?;
            }
            DecodedOp::BsGetTail { ctx, live, dst } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                let unit = state.facts.bs_ctx(cv).remaining_unit;
                let v = self
                    .b
                    .fresh_val(ValueKind::Tagged, 0, TypeFact::bitstring(unit));
                self.b.emit_typed(
                    *cur_b,
                    Some(v),
                    IrOp::BsGetTail {
                        cursor: None,
                        ctx: cv,
                        live: *live,
                        heap_need: BUILD_SUB_BITSTRING_HEAP_NEED,
                    },
                    step.pc,
                    state,
                    true,
                );
                state.set_reg(*dst, v);
            }
            DecodedOp::BsGetFloat {
                fail,
                ctx,
                live,
                size,
                flags,
                dst,
            } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                let ir_size = self.lower_bs_size(state, *size, *cur_b)?;
                let v = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::FLOAT);
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    Some((*dst, v)),
                    |reexec| IrOp::BsGetFloat {
                        cursor: None,
                        ctx: cv,
                        size: ir_size,
                        flags: *flags,
                        live: *live,
                        heap_need: FLOAT_HEAP_NEED,
                        reexec,
                    },
                )?;
            }
            DecodedOp::BsSkip {
                fail,
                ctx,
                size,
                in_bs_match,
            } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                let ir_size = self.lower_bs_size(state, *size, *cur_b)?;
                let dominated = match ir_size {
                    BsSize::ConstBits(bits) => state.facts.bs_ctx(cv).can_satisfy(bits, 1),
                    BsSize::Dynamic { .. } => false,
                };
                let checked = !*in_bs_match && !dominated;
                if !checked {
                    self.b.emit_typed(
                        *cur_b,
                        None,
                        IrOp::BsSkip {
                            cursor: None,
                            ctx: cv,
                            size: ir_size,
                            checked: false,
                            reexec: None,
                        },
                        step.pc,
                        state,
                        true,
                    );
                    if !*in_bs_match {
                        self.fold_ok_branch(state, cur_b, terminated, step, *fail)?;
                    }
                } else {
                    self.emit_fallible_bs(
                        state,
                        cur_b,
                        terminated,
                        step,
                        *fail,
                        true,
                        None,
                        |reexec| IrOp::BsSkip {
                            cursor: None,
                            ctx: cv,
                            size: ir_size,
                            checked: true,
                            reexec,
                        },
                    )?;
                }
            }
            DecodedOp::BsMatchEq {
                fail,
                ctx,
                bits,
                value,
            } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    None,
                    |reexec| IrOp::BsMatchEq {
                        cursor: None,
                        ctx: cv,
                        bits: *bits,
                        value: *value,
                        reexec,
                    },
                )?;
            }
            DecodedOp::BsMatchString {
                fail,
                ctx,
                bits,
                str_offset,
            } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    None,
                    |reexec| IrOp::BsMatchString {
                        cursor: None,
                        ctx: cv,
                        bits: *bits,
                        str_offset: *str_offset,
                        reexec,
                    },
                )?;
            }
            DecodedOp::BsGetPosition { ctx, dst } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                let v = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::SMALL_ANY);
                self.b.emit_typed(
                    *cur_b,
                    Some(v),
                    IrOp::BsGetPosition {
                        ctx: cv,
                        cursor: None,
                    },
                    step.pc,
                    state,
                    true,
                );
                state.set_reg(*dst, v);
            }
            DecodedOp::BsSetPosition { ctx, pos } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                let pv = self.b.read_typed_reg(state, pos.0, pos.1, *cur_b)?;
                self.b.emit_typed(
                    *cur_b,
                    None,
                    IrOp::BsSetPosition {
                        ctx: cv,
                        pos: pv,
                        cursor: None,
                    },
                    step.pc,
                    state,
                    true,
                );
            }
            DecodedOp::BsGetUtf8 { fail, ctx, dst } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                let v = self
                    .b
                    .fresh_val(ValueKind::Tagged, 0, TypeFact::small(0, 0x10_FFFF));
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    Some((*dst, v)),
                    |reexec| IrOp::BsGetUtf8 {
                        ctx: cv,
                        reexec,
                        cursor: None,
                    },
                )?;
            }
            DecodedOp::BsSkipUtf8 { fail, ctx } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    None,
                    |reexec| IrOp::BsSkipUtf8 {
                        ctx: cv,
                        reexec,
                        cursor: None,
                    },
                )?;
            }
            DecodedOp::BsGetUtf16 {
                fail,
                ctx,
                flags,
                dst,
            } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                let v = self
                    .b
                    .fresh_val(ValueKind::Tagged, 0, TypeFact::small(0, 0x10_FFFF));
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    Some((*dst, v)),
                    |reexec| IrOp::BsGetUtf16 {
                        cursor: None,
                        ctx: cv,
                        flags: *flags,
                        reexec,
                    },
                )?;
            }
            DecodedOp::BsSkipUtf16 { fail, ctx, flags } => {
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    None,
                    |reexec| IrOp::BsSkipUtf16 {
                        cursor: None,
                        ctx: cv,
                        flags: *flags,
                        reexec,
                    },
                )?;
            }
            DecodedOp::BsValidateUnicodeRetract { fail, val, ctx } => {
                let vv = self.b.read_src(state, *val, *cur_b)?;
                let cv = self.b.read_typed_reg(state, ctx.0, ctx.1, *cur_b)?;
                self.emit_fallible_bs(
                    state,
                    cur_b,
                    terminated,
                    step,
                    *fail,
                    true,
                    None,
                    |reexec| IrOp::BsValidateUnicodeRetract {
                        cursor: None,
                        val: vv,
                        ctx: cv,
                        reexec,
                    },
                )?;
            }
            DecodedOp::BsCreateBin {
                fail,
                alloc,
                live,
                dst,
                segments,
            } => {
                // The baseline state the instruction runs from: the region writes it to the
                // baseline registers, runs the baseline emitter, and reloads after it.
                let r_at = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::BeforeOpaque,
                    step.pc,
                    0,
                    state,
                    self.cfg.live[step.idx],
                )?;
                state.reexec = r_at;
                let ir_segs: Box<[BsCreateSegment]> = segments
                    .iter()
                    .map(|seg| {
                        Ok(BsCreateSegment {
                            kind_atom: seg.kind_atom,
                            unit: seg.unit,
                            flags: seg.flags,
                            src: seg
                                .src
                                .map(|s| self.b.read_src(state, s, *cur_b))
                                .transpose()?,
                            size: seg
                                .size
                                .map(|sz| self.b.read_src(state, sz, *cur_b))
                                .transpose()?,
                        })
                    })
                    .collect::<Result<_, BuildError>>()?;
                let v = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::BITSTRING);
                if let Some(fl) = local_fail_target(*fail, self.hdr.func_label) {
                    let op = IrOp::BsCreateBin {
                        alloc: *alloc,
                        live: *live,
                        segments: ir_segs,
                        reexec: None,
                    };
                    self.b.emit(*cur_b, Some(v), op, step.pc);
                    let ok_cfg = self.cfg.block_of(step.idx + 1);
                    // `build_cfg` resolved the fail label to an op of the body.
                    let fail_op = self.cfg.label_to_idx[&fl];
                    let fail_cfg = self.cfg.block_of(fail_op);
                    let ok_step = self.b.new_block(None, false);
                    let fail_step = self.b.new_block(None, false);
                    self.b.func.blocks[(*cur_b).index()].term = Terminator::GuardFailBranch {
                        ok_bb: ok_step,
                        fail_bb: fail_step,
                    };
                    let mut fail_st = state.clone();
                    let r_fail = self.b.add_reexec(
                        fail_step,
                        ReexecKind::AfterImpure,
                        self.decoded[fail_op].pc,
                        0,
                        &fail_st,
                        self.cfg.live[fail_op],
                    )?;
                    fail_st.reexec = r_fail;
                    self.b.func.blocks[fail_step.index()].term =
                        Terminator::Jump(self.cfg_to_ir[fail_cfg].expect("fail"));
                    self.record_edge(fail_cfg, fail_step, &fail_st)?;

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
                        IrOp::BsCreateBin {
                            alloc: *alloc,
                            live: *live,
                            segments: ir_segs,
                            reexec: Some(state.reexec),
                        },
                        step.pc,
                        state,
                        true,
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
            DecodedOp::BsInitWritable => {
                let r_at = self.b.add_reexec(
                    *cur_b,
                    ReexecKind::BeforeOpaque,
                    step.pc,
                    0,
                    state,
                    self.cfg.live[step.idx],
                )?;
                state.reexec = r_at;
                let sz = self.b.read_typed_reg(state, 0, 0, *cur_b)?;
                let v = self.b.fresh_val(ValueKind::Tagged, 0, TypeFact::BINARY);
                self.b.emit_typed(
                    *cur_b,
                    Some(v),
                    IrOp::BsInitWritable { size: sz },
                    step.pc,
                    state,
                    true,
                );
                state.set_reg(0, v);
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
            _ => return Ok(false),
        }
        Ok(true)
    }
}
