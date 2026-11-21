//! Text logger attached to the x86 emitter.
//!
//! Port of `erts/emulator/asmjit/core/logger.h` and `core/formatter.cpp` (Logger and
//! Formatter::format_data), and `x86/x86formatter.cpp` (FormatterInternal::format_operand and
//! format_instruction), OTP-29.1.1.

use std::fmt::Write;

use super::operand::{Gp, GpKind, Mem, MemBase, Xmm, Ymm, Zmm};

/// AsmJit-format assembly text collected by an emitter while it encodes instructions.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Logger {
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

impl Logger {
    pub(crate) fn instruction(
        &mut self,
        prefix: &str,
        mnemonic: &str,
        operands: &[Operand],
        rex: bool,
    ) {
        self.text.push_str("    ");
        self.text.push_str(prefix);
        if rex {
            self.text.push_str("rex ");
        }
        self.text.push_str(mnemonic);
        for (index, operand) in operands.iter().enumerate() {
            self.text.push_str(if index == 0 { " " } else { ", " });
            self.operand(*operand);
        }
        self.text.push('\n');
    }

    pub(crate) fn label(&mut self, id: u32) {
        self.named_label(&format!("L{id}"));
    }

    pub(crate) fn named_label(&mut self, name: &str) {
        let _ = writeln!(self.text, "{name}:");
    }

    pub(crate) fn branch(&mut self, prefix: &str, mnemonic: &str, target: &str) {
        let _ = writeln!(self.text, "    {prefix}{mnemonic} {target}");
    }

    pub(crate) fn branch_label(
        &mut self,
        prefix: &str,
        mnemonic: &str,
        label: u32,
        name: Option<&str>,
    ) {
        if let Some(name) = name {
            self.branch(prefix, mnemonic, name);
        } else {
            let _ = writeln!(self.text, "    {prefix}{mnemonic} L{label}");
        }
    }

    pub(crate) fn comment(&mut self, comment: &str) {
        self.text.push_str("# ");
        self.text.push_str(comment);
        self.text.push('\n');
    }

    pub(crate) fn align(&mut self, alignment: usize) {
        let _ = writeln!(self.text, "    align {alignment}");
    }

    pub(crate) fn data(&mut self, directive: &str, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.text.push('.');
        self.text.push_str(directive);
        self.text.push(' ');
        for (index, chunk) in data.chunks(directive_size(directive)).enumerate() {
            if index != 0 {
                self.text.push_str(", ");
            }
            let mut value = 0_u64;
            for (shift, byte) in chunk.iter().copied().enumerate() {
                value |= u64::from(byte) << (shift * 8);
            }
            let _ = write!(self.text, "0x{value:0width$X}", width = chunk.len() * 2);
        }
        self.text.push('\n');
    }

    pub(crate) fn data_expression(&mut self, directive: &str, expression: &str) {
        let _ = writeln!(self.text, ".{directive} {expression}");
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    pub(crate) fn take_text(&mut self) -> String {
        std::mem::take(&mut self.text)
    }

    fn operand(&mut self, operand: Operand) {
        match operand {
            Operand::Gp(reg) => self.gp(reg),
            Operand::Xmm(reg) => {
                let _ = write!(self.text, "xmm{}", reg.0);
            }
            Operand::Ymm(reg) => {
                let _ = write!(self.text, "ymm{}", reg.0);
            }
            Operand::Zmm(reg) => {
                let _ = write!(self.text, "zmm{}", reg.0);
            }
            Operand::Mem(mem) => self.mem(mem),
            Operand::Imm(value) => {
                let _ = write!(self.text, "{value}");
            }
            Operand::Address(value) => {
                let _ = write!(self.text, "{value}");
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
            let _ = write!(self.text, "<Gp-{:?}>?{}", reg.kind, reg.id);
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
                let _ = write!(self.text, "*{}", 1_u8 << mem.shift);
            }
            has_term = true;
        }
        if mem.disp != 0 || !has_term {
            if has_term && mem.disp > 0 {
                self.text.push('+');
            }
            let _ = write!(self.text, "{}", mem.disp);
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
