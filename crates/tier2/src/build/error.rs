//! Errors returned by the tier-2 SSA IR builder.

use arinsal_opt_ir::ir::fmt_reg;
use arinsal_opt_ir::{REGS, Reg};
use std::fmt;

/// Why a function image was not lowered into a [`FunctionIr`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildError {
    /// Missing `i_func_info` or entry label in the function image.
    MalformedHeader,
    /// A specific instruction is outside the currently modelled set.
    UnsupportedOp {
        specific: u16,
        name: &'static str,
        op_index: usize,
    },
    /// Register index, frame size, or arity >= 64.
    TooManyRegs,
    /// Branch target label not defined inside this function's body: another function's, or the
    /// entry label as a fail or case target.
    ForeignLabel(u32),
    /// An operand did not match the expected massaged `ArgVal` shape.
    MalformedOperand {
        specific: u16,
        name: &'static str,
        op_index: usize,
    },
    /// An instruction reads, or a merge carries, a register no path to it defined: code the
    /// compiler's validator would reject (the loader runs none).
    UndefinedRegister(Reg),
}

impl fmt::Display for BuildError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedHeader => write!(f, "malformed function header"),
            Self::UnsupportedOp {
                specific,
                name,
                op_index,
            } => write!(f, "unsupported op {name} (#{specific}) at index {op_index}"),
            Self::TooManyRegs => write!(f, "register index or arity >= {REGS}"),
            Self::ForeignLabel(l) => write!(f, "foreign or undefined label L{l}"),
            Self::MalformedOperand {
                specific,
                name,
                op_index,
            } => write!(
                f,
                "malformed operand for {name} (#{specific}) at index {op_index}"
            ),
            Self::UndefinedRegister(reg) => write!(f, "undefined register {}", fmt_reg(*reg)),
        }
    }
}
