//! Text logger attached to the x86 emitter.
//!
//! Port of `erts/emulator/asmjit/core/logger.h` and `core/formatter.cpp` (Logger and
//! Formatter::format_data), and `x86/x86formatter.cpp` (FormatterInternal::format_operand and
//! format_instruction), OTP-29.1.1.

use std::fmt::Write;

use super::operand::{Gp, GpKind, Mem, MemBase, Xmm, Ymm, Zmm};

#[derive(Default)]
struct Formatter {
    text: String,
}

/// One operand in an emission-time instruction record.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Operand {
    Gp(Gp),
    Xmm(Xmm),
    Ymm(Ymm),
    Zmm(Zmm),
    Mem(Mem),
    Imm(i64),
    Address(u64),
}

impl From<Gp> for Operand {
    fn from(value: Gp) -> Self {
        Self::Gp(value)
    }
}

impl From<Xmm> for Operand {
    fn from(value: Xmm) -> Self {
        Self::Xmm(value)
    }
}

impl From<Ymm> for Operand {
    fn from(value: Ymm) -> Self {
        Self::Ymm(value)
    }
}

impl From<Zmm> for Operand {
    fn from(value: Zmm) -> Self {
        Self::Zmm(value)
    }
}

impl From<Mem> for Operand {
    fn from(value: Mem) -> Self {
        Self::Mem(value)
    }
}

impl From<i64> for Operand {
    fn from(value: i64) -> Self {
        Self::Imm(value)
    }
}

pub(crate) fn format_instruction(
    prefix: &str,
    mnemonic: &str,
    operands: &[Operand],
    rex: bool,
) -> String {
    let mut formatter = Formatter::default();
    formatter.text.push_str("    ");
    formatter.text.push_str(prefix);
    if rex {
        formatter.text.push_str("rex ");
    }
    formatter.text.push_str(mnemonic);
    for (index, operand) in operands.iter().enumerate() {
        formatter.text.push_str(if index == 0 { " " } else { ", " });
        formatter.operand(*operand);
    }
    formatter.text.push('\n');
    formatter.text
}

pub(crate) fn format_data(directive: &str, data: &[u8]) -> String {
    let mut text = format!(".{directive} ");
    for (index, chunk) in data.chunks(directive_size(directive)).enumerate() {
        if index != 0 {
            text.push_str(", ");
        }
        let mut value = 0_u64;
        for (shift, byte) in chunk.iter().copied().enumerate() {
            value |= u64::from(byte) << (shift * 8);
        }
        write!(text, "0x{value:0width$X}", width = chunk.len() * 2).unwrap();
    }
    text.push('\n');
    text
}

impl Formatter {
    fn operand(&mut self, operand: Operand) {
        match operand {
            Operand::Gp(reg) => self.gp(reg),
            Operand::Xmm(reg) => {
                write!(self.text, "xmm{}", reg.0).unwrap();
            }
            Operand::Ymm(reg) => {
                write!(self.text, "ymm{}", reg.0).unwrap();
            }
            Operand::Zmm(reg) => {
                write!(self.text, "zmm{}", reg.0).unwrap();
            }
            Operand::Mem(mem) => self.mem(mem),
            Operand::Imm(value) => {
                write!(self.text, "{value}").unwrap();
            }
            Operand::Address(value) => {
                write!(self.text, "{value}").unwrap();
            }
        }
    }

    fn gp(&mut self, reg: Gp) {
        const LO: [&str; 16] = [
            "al", "cl", "dl", "bl", "spl", "bpl", "sil", "dil", "r8b", "r9b", "r10b", "r11b",
            "r12b", "r13b", "r14b", "r15b",
        ];
        const HI: [&str; 4] = ["ah", "ch", "dh", "bh"];
        const WORD: [&str; 16] = [
            "ax", "cx", "dx", "bx", "sp", "bp", "si", "di", "r8w", "r9w", "r10w", "r11w", "r12w",
            "r13w", "r14w", "r15w",
        ];
        const DWORD: [&str; 16] = [
            "eax", "ecx", "edx", "ebx", "esp", "ebp", "esi", "edi", "r8d", "r9d", "r10d", "r11d",
            "r12d", "r13d", "r14d", "r15d",
        ];
        const QWORD: [&str; 16] = [
            "rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi", "r8", "r9", "r10", "r11",
            "r12", "r13", "r14", "r15",
        ];
        let name = match reg.kind {
            GpKind::B8Lo => LO.get(reg.id as usize),
            GpKind::B8Hi => HI.get(reg.id as usize),
            GpKind::W16 => WORD.get(reg.id as usize),
            GpKind::D32 => DWORD.get(reg.id as usize),
            GpKind::Q64 => QWORD.get(reg.id as usize),
        };
        if let Some(name) = name {
            self.text.push_str(name);
        } else {
            write!(self.text, "<Gp-{:?}>?{}", reg.kind, reg.id).unwrap();
        }
    }

    fn mem(&mut self, mem: Mem) {
        let size = match mem.size {
            1 => "byte ptr ",
            2 => "word ptr ",
            4 => "dword ptr ",
            6 => "fword ptr ",
            8 => "qword ptr ",
            10 => "tbyte ptr ",
            16 => "xmmword ptr ",
            32 => "ymmword ptr ",
            64 => "zmmword ptr ",
            _ => "",
        };
        self.text.push_str(size);
        self.text.push('[');
        let mut has_term = false;
        match mem.base {
            Some(MemBase::Gp(base)) => {
                self.gp(base.r64());
                has_term = true;
            }
            Some(MemBase::Rip) => {
                self.text.push_str("rip");
                has_term = true;
            }
            None => {}
        }
        if let Some(index) = mem.index {
            if has_term {
                self.text.push('+');
            }
            self.gp(index.r64());
            if mem.shift != 0 {
                write!(self.text, "*{}", 1_u8 << mem.shift).unwrap();
            }
            has_term = true;
        }
        if mem.disp != 0 || !has_term {
            if has_term && mem.disp > 0 {
                self.text.push('+');
            }
            write!(self.text, "{}", mem.disp).unwrap();
        }
        self.text.push(']');
    }
}

fn directive_size(directive: &str) -> usize {
    match directive {
        "dw" => 2,
        "dd" => 4,
        "dq" => 8,
        _ => 1,
    }
}
