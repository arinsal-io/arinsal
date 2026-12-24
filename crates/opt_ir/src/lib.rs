//! Beyond erts: the IR of the optimizing JIT tier.
//!
//! erts runs the code the compiler emitted; the facts the compiler had (liveness, types) reach
//! the loader only in part (the `Type` chunk, `Live` operands). The tier rebuilds a function as
//! value-level SSA whose guards and fallible ops re-execute the baseline code on failure
//! (`region`), the type facts its analyses derive over it (`facts`), and the X and Y register
//! model the re-execution points map values to (`Reg`, `Regs`).
// Anchors: lib/compiler/src/beam_ssa.erl and lib/compiler/src/beam_validator.erl (the register
// model), OTP-29.1.1.

#![forbid(unsafe_code)]

mod dominators;
pub mod facts;
pub mod ir;
mod reg;
mod verify;

pub use dominators::Dominators;
pub use facts::{
    AtomInfo, BsCtxInfo, ConsTail, FALSE_WORD, IntRange, MAX_TUPLE_ARITY, NIL_WORD, TRUE_WORD,
    TupleInfo, TypeFact, is_small_int, type_bits,
};
pub use ir::{
    ArithOp, BSF_ALIGNED, BSF_EXACT, BSF_LITTLE, BSF_NATIVE, BSF_SIGNED, Block, BlockId,
    BsCreateSegment, BsSize, ConsLoopFrames, Const, ExitReason, FunctionIr, IrInst, IrOp, Phi,
    PureBifOp, ReexecId, ReexecKind, ReexecPoint, SwitchDefault, SwitchKind, Terminator, TestOp,
    UnaryArithOp, ValueId, ValueInfo, ValueKind,
};
pub use reg::{REGS, Reg, Regs, Y0};
pub use verify::VerifyError;
