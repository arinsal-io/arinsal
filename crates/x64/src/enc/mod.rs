//! Checked x86_64 instruction encodings used by the BeamAsm port.
//!
//! Port of the asmjit x86 assembler that erts' `jit/x86` emits through
//! (`erts/emulator/asmjit/x86/x86assembler.cpp`, `x86::Assembler::_emit`, OTP-29.1.1),
//! configured as erts configures it (`beam_jit_common.cpp`: `EncodingOptions::kOptimizeForSize`,
//! no base address). Every method picks the same encoding asmjit picks for that call, so the
//! `jit/x86/*.cpp` emitters port 1:1. Families live in their own files as `impl Emitter` blocks;
//! the shared prefix/ModRM/SIB/immediate machinery is in `core`. See `priv-docs/design/x86_encoder_api.md`.
//!
//! Method names are the asmjit mnemonic plus an operand-shape suffix: `r` = [`Gp`], `m` = [`Mem`],
//! `i` = immediate, `x` = [`Xmm`], `y` = [`Ymm`], `z` = [`Zmm`] (`add_ri` is asmjit
//! `a.add(Gp, Imm)`).

mod alu;
mod avx;
mod bmi;
mod branch;
mod cond;
mod core;
pub mod cpu;
mod evex;
pub(crate) mod logger;
mod misc;
mod mov;
mod muldiv;
mod operand;
mod shift;
mod sse;
mod stack;

pub use arinsal_asmjit::Logger;
pub use cond::CondCode;
pub use operand::*;

use logger::Operand as LogOperand;
use std::fmt;

macro_rules! emit_logged {
    ($emitter:expr, $prefix:expr, $mnemonic:expr, [$($operand:expr),* $(,)?], $encode:expr) => {
        $emitter.emit_logged(
            $prefix,
            $mnemonic,
            || [$($crate::enc::logger::Operand::from($operand)),*],
            $encode,
        )
    };
}

pub(crate) use emit_logged;

/// Encoding validation failure, named after the asmjit error asmjit returns for the same input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodeError {
    /// Register id out of range, or a view the form does not accept (asmjit `kInvalidPhysId` /
    /// `kInvalidInstruction`).
    InvalidRegister(Gp),
    /// Vector register id out of range.
    InvalidVecRegister(u8),
    /// Register operands of different sizes (asmjit `kOperandSizeMismatch`).
    OperandSizeMismatch,
    /// Immediate not encodable in the form (asmjit `kInvalidImmediate`).
    InvalidImmediate(i64),
    /// `ah`/`ch`/`dh`/`bh` combined with an operand that needs a REX prefix (asmjit `kInvalidRexPrefix`).
    InvalidRexPrefix,
    /// Base/index combination not encodable in 64-bit mode (asmjit `kInvalidAddress`).
    InvalidAddress,
    /// `rsp` as index, or index of the wrong width (asmjit `kInvalidAddressIndex`).
    InvalidAddressIndex,
    /// Memory operand without a size where the form needs one (asmjit `kAmbiguousOperandSize`).
    AmbiguousOperandSize,
    /// Code alignment is not a power of two from 1 through 64 (asmjit `kInvalidArgument`).
    InvalidAlignment,
    /// Operand combination the instruction has no encoding for (asmjit `kInvalidInstruction`).
    InvalidInstruction,
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for EncodeError {}

/// Position of a RIP-relative displacement in the last emitted instruction.
///
/// asmjit encodes `[label]` as `[rip + disp32]` with `disp32 = label - end_of_instruction + disp`
/// (`EmitModSib`, `kX86MemInfo_BaseLabel`). The label layer emits with [`Mem::rip`]`(disp)` and
/// patches the four bytes at `disp_at` with `label_offset - end + disp` once the label is bound.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RipFixup {
    /// Byte offset of the 32-bit displacement in [`Emitter::bytes`].
    pub disp_at: usize,
    /// Byte offset just past the instruction (the RIP value the displacement is relative to).
    pub end: usize,
}

/// Instruction bytes emitted so far.
#[derive(Debug, Default)]
pub struct Emitter {
    /// Encoded bytes.
    pub bytes: Vec<u8>,
    last_rip: Option<RipFixup>,
    logger: Option<Logger>,
}

impl Emitter {
    /// Creates an empty emitter.
    pub fn new() -> Self {
        Self::default()
    }
    /// Creates an emitter with a reserved byte buffer.
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(bytes),
            last_rip: None,
            logger: None,
        }
    }
    /// Returns the current byte length.
    pub fn len(&self) -> usize {
        self.bytes.len()
    }
    /// Returns whether nothing has been emitted.
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
    /// The RIP-relative displacement of the instruction emitted last, if it had a `[rip]` operand.
    pub fn last_rip_fixup(&self) -> Option<RipFixup> {
        self.last_rip
    }

    /// Attaches a fresh AsmJit-format logger to this emitter.
    // Port of `BaseEmitter::set_logger`, `erts/emulator/asmjit/core/emitter.h`, OTP-29.1.1.
    pub fn enable_logger(&mut self) {
        self.set_logger(Some(Logger::String(String::new())));
    }

    /// Attach the CodeHolder's logger to this emitter.
    // Port of erts/emulator/asmjit/core/emitter.h (BaseEmitter::set_logger), OTP-29.1.1.
    pub(crate) fn set_logger(&mut self, logger: Option<Logger>) {
        self.logger = logger;
    }

    /// Returns text collected by the attached logger.
    pub fn logger_text(&self) -> Option<&str> {
        self.logger.as_ref().and_then(Logger::text)
    }

    /// Access the logger installed by the CodeHolder.
    pub(crate) fn logger_mut(&mut self) -> Option<&mut Logger> {
        self.logger.as_mut()
    }

    /// Returns whether a text logger is attached to this emitter.
    #[inline(always)]
    pub(crate) fn has_logger(&self) -> bool {
        self.logger.is_some()
    }

    /// Emits one instruction and records it only after successful encoding.
    // Port of `x86::Assembler::_emit` logging in `x86/x86assembler.cpp`, OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn emit_logged<const N: usize>(
        &mut self,
        prefix: &str,
        mnemonic: &str,
        operands: impl FnOnce() -> [LogOperand; N],
        encode: impl FnOnce(&mut Self) -> Result<(), EncodeError>,
    ) -> Result<(), EncodeError> {
        encode(self)?;
        if let Some(logger) = &mut self.logger {
            append_logged_instruction(logger, prefix, mnemonic, &operands());
        }
        Ok(())
    }

    #[inline(always)]
    pub(crate) fn log_instruction(
        &mut self,
        prefix: &str,
        mnemonic: &str,
        operands: &[LogOperand],
    ) {
        if let Some(logger) = &mut self.logger {
            append_logged_instruction(logger, prefix, mnemonic, operands);
        }
    }

    /// Emits a BEAM comment in AsmJit's `# ...` form when logging is enabled.
    #[inline(always)]
    pub fn comment(&mut self, comment: &str) {
        if let Some(logger) = &mut self.logger {
            logger.log(&format!("# {comment}\n"));
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn log_label(&mut self, id: u32) {
        if let Some(logger) = &mut self.logger {
            logger.log(&format!("L{id}:\n"));
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn log_named_label(&mut self, name: &str) {
        if let Some(logger) = &mut self.logger {
            logger.log(&format!("{name}:\n"));
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn log_branch(
        &mut self,
        prefix: &str,
        mnemonic: &str,
        label: u32,
        name: Option<&str>,
    ) {
        if let Some(logger) = &mut self.logger {
            let line = match name {
                Some(name) => format!("    {prefix}{mnemonic} {name}\n"),
                None => format!("    {prefix}{mnemonic} L{label}\n"),
            };
            logger.log(&line);
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn log_align(&mut self, alignment: usize) {
        if let Some(logger) = &mut self.logger {
            logger.log(&format!("    align {alignment}\n"));
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn log_data(&mut self, directive: &str, data: &[u8]) {
        if let Some(logger) = &mut self.logger
            && !data.is_empty()
        {
            logger.log(&logger::format_data(directive, data));
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn log_data_expression(&mut self, directive: &str, expression: &str) {
        if let Some(logger) = &mut self.logger {
            logger.log(&format!(".{directive} {expression}\n"));
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn log_data_label(&mut self, directive: &str, label: u32, name: Option<&str>) {
        if let Some(logger) = &mut self.logger {
            let line = match name {
                Some(name) => format!(".{directive} {name}\n"),
                None => format!(".{directive} L{label}\n"),
            };
            logger.log(&line);
        }
    }
}

#[cold]
#[inline(never)]
fn append_logged_instruction(
    logger: &mut Logger,
    prefix: &str,
    mnemonic: &str,
    operands: &[LogOperand],
) {
    // Port of x86/x86formatter.cpp (FormatterInternal::format_instruction): AsmJit marks
    // byte-register operands that require a REX prefix with `rex`.
    let rex = operands.iter().any(
        |operand| matches!(operand, LogOperand::Gp(reg) if reg.kind == GpKind::B8Lo && reg.id >= 4),
    );
    logger.log(&logger::format_instruction(prefix, mnemonic, operands, rex));
}
