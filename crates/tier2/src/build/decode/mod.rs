//! Phase 1 decoding of massaged BeamAsm specific instructions into normalized [`DecodedOp`]s.
// Anchors: erts/emulator/beam/jit/asm_load.c (beam_load_emit_op) and
// erts/emulator/beam/jit/{x86,arm}/ops.tab, OTP-29.1.1.

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
pub(crate) use arm::arith_operand_args;
mod basic;
mod bs;
pub(crate) use bs::{
    BUILD_SUB_BITSTRING_HEAP_NEED, ERL_SUB_BITS_SIZE, bs_int_heap_need, extracted_bitstring_size,
};
mod calls_bifs;
pub(crate) use calls_bifs::range_checked_args;
#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
pub(crate) use x86::arith_operand_args;

use super::BuildError;
use crate::image::{ImageOp, ModuleImage};
use arinsal_beamasm::common::args::{ArgVal, REG_MASK, Type};
use arinsal_opt_ir::{
    ArithOp, Const, ExitReason, NIL_WORD, PureBifOp, REGS, Reg, SwitchKind, TestOp, UnaryArithOp,
    Y0,
};
use smallvec::SmallVec;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub(crate) enum Src {
    /// Register operand and its index in the BEAM `Type` chunk (`0` = untyped), which only says
    /// what the baseline relies on: it may be wrong ([`crate::facts`]).
    Reg(Reg, u32),
    Const(Const),
}

impl Src {
    pub(crate) fn reg(self) -> Option<Reg> {
        match self {
            Self::Reg(reg, _) => Some(reg),
            Self::Const(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum DecodedBsSize {
    ConstBits(u64),
    Dynamic { size: Src, unit: u16 },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DecodedBsCreateSegment {
    pub kind_atom: u64,
    pub unit: u16,
    pub flags: u8,
    pub src: Option<Src>,
    pub size: Option<Src>,
}

#[derive(Clone, Debug)]
pub(crate) struct Decoded {
    pub op: DecodedOp,
    pub pc: u32,
    pub end_pc: u32,
}

#[derive(Clone, Debug)]
pub(crate) enum DecodedOp {
    Label(u32),
    Nop,
    ClearUniqMap,
    Move {
        src: Src,
        dst: Reg,
    },
    MoveTwo {
        s1: Src,
        d1: Reg,
        s2: Src,
        d2: Reg,
    },
    Swap(Reg, Reg),
    Test {
        fail: u32,
        test: TestOp,
        args: SmallVec<[Src; 2]>,
    },
    Jump(u32),
    Switch {
        src: Src,
        kind: SwitchKind,
        /// `Some(l)` jumps to `l` (or `func_label`); `None` falls through (`NIL`).
        fail: Option<u32>,
        cases: SmallVec<[(Const, u32); 8]>,
    },
    Allocate {
        slots: u16,
        heap_words: u32,
        live: u16,
    },
    Deallocate {
        slots: u16,
    },
    Trim {
        slots: u16,
    },
    TestHeap {
        words: u32,
        live: u16,
    },
    InitYRegs(SmallVec<[Reg; 4]>),
    GetList {
        src: Src,
        hd: Option<Reg>,
        tl: Option<Reg>,
    },
    PutCons {
        head: Src,
        tail: Src,
    },
    AppendCons {
        head: Src,
    },
    StoreCons {
        dst: Reg,
    },
    #[cfg(target_arch = "aarch64")]
    PutList {
        head: Src,
        tail: Src,
        dst: Reg,
    },
    GetTupleElement {
        tuple: Src,
        index: u32,
        dst: Reg,
    },
    GetTwoTupleElements {
        tuple: Src,
        index: u32,
        dst1: Reg,
        dst2: Reg,
    },
    GetTupleElementSwap {
        tuple: Src,
        index: u32,
        dst: Reg,
        other_dst: Reg,
    },
    MakeTuple {
        dst: Reg,
        elems: SmallVec<[Src; 4]>,
    },
    Arith {
        op: ArithOp,
        fail: u32,
        lhs: Src,
        rhs: Src,
        dst: Reg,
    },
    MulAdd {
        fail: u32,
        lhs: Src,
        rhs: Src,
        addend: Src,
        dst: Reg,
    },
    UnaryArith {
        op: UnaryArithOp,
        fail: u32,
        src: Src,
        dst: Reg,
    },
    /// `i_div_rem` / `i_rem_div`: both results, `first` being the operation erts raises for.
    DivRem {
        first: ArithOp,
        fail: u32,
        lhs: Src,
        rhs: Src,
        quo: Reg,
        rem: Reg,
    },
    PureBif {
        op: PureBifOp,
        fail: u32,
        args: SmallVec<[Src; 3]>,
        dst: Reg,
    },
    GuardBif {
        bif_fn: u64,
        fail: u32,
        args: SmallVec<[Src; 3]>,
        dst: Reg,
    },
    // Impure & terminators
    CallLocal {
        target: u32,
        arity: u16,
    },
    TailCallLocal {
        target: u32,
        arity: u16,
        dealloc: Option<u16>,
    },
    CallExt {
        export: u32,
        arity: u16,
    },
    TailCallExt {
        export: u32,
        arity: u16,
        dealloc: Option<u16>,
    },
    CallLightBif {
        bif_fn: u64,
        export: u32,
        arity: u16,
    },
    TailCallBifMfa {
        module: u64,
        function: u64,
        arity: u16,
    },
    CallFun {
        arity: u16,
        fun_reg: Option<Reg>,
        tag: Option<Const>,
        /// Caller Y slot the installed map threading site reads.
        linear_slot: Option<Reg>,
    },
    TailCallFun {
        arity: u16,
        fun_reg: Option<Reg>,
        tag: Option<Const>,
        dealloc: Option<u16>,
    },
    Apply {
        arity: u16,
        /// `false` for `i_apply` (X0=Mod, X1=Fun, X2=ArgList) or `i_apply_fun` (X0=Fun, X1=ArgList).
        fixed_arity: bool,
        has_module: bool,
    },
    TailApply {
        arity: u16,
        fixed_arity: bool,
        has_module: bool,
        dealloc: Option<u16>,
    },
    Send,
    /// `i_yield` (`erlang:yield/0`): schedules out, then `x0 := true`.
    Yield,
    // Binary matching & opaque binary construction
    BsStartMatch {
        src: Reg,
        live: u16,
        fail: u32,
        dst: Reg,
    },
    BsEnsureAtLeast {
        fail: u32,
        ctx: Reg,
        bits: u64,
        unit: u16,
    },
    BsEnsureExactly {
        fail: u32,
        ctx: Reg,
        bits: u64,
    },
    BsGetInteger {
        fail: u32,
        ctx: Reg,
        live: u16,
        size: DecodedBsSize,
        flags: u8,
        dst: Reg,
        in_bs_match: bool,
    },
    BsGetBinary {
        fail: u32,
        ctx: Reg,
        live: u16,
        size: DecodedBsSize,
        unit: u16,
        dst: Reg,
        in_bs_match: bool,
    },
    BsGetBinaryAll {
        fail: u32,
        ctx: Reg,
        live: u16,
        unit: u16,
        dst: Reg,
    },
    BsGetTail {
        ctx: Reg,
        live: u16,
        dst: Reg,
    },
    BsGetFloat {
        fail: u32,
        ctx: Reg,
        live: u16,
        size: DecodedBsSize,
        flags: u8,
        dst: Reg,
    },
    BsSkip {
        fail: u32,
        ctx: Reg,
        size: DecodedBsSize,
        in_bs_match: bool,
    },
    BsMatchEq {
        fail: u32,
        ctx: Reg,
        bits: u64,
        value: u64,
    },
    BsMatchString {
        fail: u32,
        ctx: Reg,
        bits: u64,
        str_offset: u64,
    },
    BsGetPosition {
        ctx: Reg,
        dst: Reg,
    },
    BsSetPosition {
        ctx: Reg,
        pos: Reg,
    },
    BsGetUtf8 {
        fail: u32,
        ctx: Reg,
        dst: Reg,
    },
    BsSkipUtf8 {
        fail: u32,
        ctx: Reg,
    },
    BsGetUtf16 {
        fail: u32,
        ctx: Reg,
        flags: u8,
        dst: Reg,
    },
    BsSkipUtf16 {
        fail: u32,
        ctx: Reg,
        flags: u8,
    },
    BsValidateUnicodeRetract {
        fail: u32,
        val: Src,
        ctx: Reg,
    },
    BsCreateBin {
        fail: u32,
        alloc: u32,
        live: u16,
        dst: Reg,
        segments: Box<[DecodedBsCreateSegment]>,
    },
    BsInitWritable,
    Return,
    Exit {
        reason: ExitReason,
        uses: SmallVec<[Src; 2]>,
    },
}

pub(super) fn op_name(specific: u16) -> &'static str {
    arinsal_beamops::specific_op(specific)
        .map(|(n, _)| n)
        .unwrap_or("<unknown>")
}

pub(super) fn decode_reg(arg: ArgVal, op: &ImageOp, idx: usize) -> Result<Reg, BuildError> {
    match arg.ty {
        Type::XReg => {
            let r = (arg.val as u32) & REG_MASK;
            if u64::from(r) >= REGS {
                return Err(BuildError::TooManyRegs);
            }
            Ok(r as Reg)
        }
        Type::YReg => {
            let r = (arg.val as u32) & REG_MASK;
            if u64::from(r) >= REGS {
                return Err(BuildError::TooManyRegs);
            }
            Ok(Y0 + r as Reg)
        }
        _ => Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        }),
    }
}

pub(super) fn decode_src(arg: ArgVal, op: &ImageOp, idx: usize) -> Result<Src, BuildError> {
    match arg.ty {
        Type::XReg => {
            let r = (arg.val as u32) & REG_MASK;
            if u64::from(r) >= REGS {
                return Err(BuildError::TooManyRegs);
            }
            Ok(Src::Reg(r as Reg, arg.type_index()))
        }
        Type::YReg => {
            let r = (arg.val as u32) & REG_MASK;
            if u64::from(r) >= REGS {
                return Err(BuildError::TooManyRegs);
            }
            Ok(Src::Reg(Y0 + r as Reg, arg.type_index()))
        }
        Type::Immediate => Ok(Src::Const(Const::Immed(arg.val))),
        Type::Literal => Ok(Src::Const(Const::Literal(arg.val as i64))),
        Type::Word => Ok(Src::Const(Const::Word(arg.val))),
        Type::Export => Ok(Src::Const(Const::Export(arg.val as u32))),
        Type::FunEntry => Ok(Src::Const(Const::FunEntry(arg.val as u32))),
        _ => Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        }),
    }
}

pub(super) fn decode_const(arg: ArgVal, op: &ImageOp, idx: usize) -> Result<Const, BuildError> {
    match arg.ty {
        Type::Immediate => Ok(Const::Immed(arg.val)),
        Type::Literal => Ok(Const::Literal(arg.val as i64)),
        Type::Word => Ok(Const::Word(arg.val)),
        Type::Export => Ok(Const::Export(arg.val as u32)),
        Type::FunEntry => Ok(Const::FunEntry(arg.val as u32)),
        _ => Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        }),
    }
}

pub(super) fn decode_label(arg: ArgVal, op: &ImageOp, idx: usize) -> Result<u32, BuildError> {
    if arg.ty != Type::Label {
        return Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        });
    }
    Ok(arg.val as u32)
}

pub(super) fn decode_opt_label(
    arg: ArgVal,
    op: &ImageOp,
    idx: usize,
) -> Result<Option<u32>, BuildError> {
    match arg.ty {
        Type::Label => Ok(Some(arg.val as u32)),
        Type::Immediate if arg.val == NIL_WORD => Ok(None),
        _ => Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        }),
    }
}

pub(super) fn decode_word(arg: ArgVal, op: &ImageOp, idx: usize) -> Result<u64, BuildError> {
    if arg.ty != Type::Word {
        return Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        });
    }
    Ok(arg.val)
}

pub(super) fn decode_slots(arg: ArgVal, op: &ImageOp, idx: usize) -> Result<u16, BuildError> {
    let w = decode_word(arg, op, idx)?;
    if w >= REGS {
        return Err(BuildError::TooManyRegs);
    }
    Ok(w as u16)
}

pub(super) fn decode_tuple_pos(arg: ArgVal, op: &ImageOp, idx: usize) -> Result<u32, BuildError> {
    let bytes = decode_word(arg, op, idx)?;
    if bytes < 8 || !bytes.is_multiple_of(8) {
        return Err(BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        });
    }
    Ok((bytes / 8 - 1) as u32)
}

pub(super) fn decode_import_arity(
    import_arities: &[u16],
    export: u32,
    op: &ImageOp,
    idx: usize,
) -> Result<u16, BuildError> {
    let arity = import_arities
        .get(export as usize)
        .copied()
        .ok_or_else(|| BuildError::MalformedOperand {
            specific: op.specific,
            name: op_name(op.specific),
            op_index: idx,
        })?;
    if u64::from(arity) >= REGS {
        return Err(BuildError::TooManyRegs);
    }
    Ok(arity)
}

#[inline(never)]
pub(super) fn decode_body(
    ops: &[ImageOp],
    local_arities: &HashMap<u32, u16>,
    image: &ModuleImage,
) -> Result<Vec<Decoded>, BuildError> {
    let import_arities = &image.import_arities;
    let mut out = Vec::with_capacity(ops.len());
    let mut i = 0usize;
    while i < ops.len() {
        let op = &ops[i];
        if !basic::decode_basic_op(op, i, &mut out)?
            && !bs::decode_bs_op(op, i, image, &mut out)?
            && !calls_bifs::decode_ext_op(
                op,
                i,
                local_arities,
                import_arities,
                &image.exit_imports,
                &mut out,
            )?
        {
            #[cfg(target_arch = "x86_64")]
            x86::decode_arch_op(op, i, local_arities, import_arities, &mut out)?;
            #[cfg(target_arch = "aarch64")]
            arm::decode_arch_op(op, i, local_arities, import_arities, &mut out)?;
        }
        i += 1;
    }
    Ok(out)
}

/// `bif_table[id].f`, the operand the x86 `i_bif1`/`i_bif2` carry for the same BIF
/// (`stp->bif_imports[i]->f`, erts/emulator/beam/jit/asm_load.c `beam_load_emit_op` case 'b').
pub(super) fn bif_fn(id: u16) -> u64 {
    arinsal_beamops::bif_table[usize::from(id)].f as usize as u64
}
