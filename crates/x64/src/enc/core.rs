//! Shared x86_64 encoding machinery: legacy/REX/VEX/EVEX prefixes, opcode maps, ModRM/SIB and
//! displacement selection, RIP-relative operands and immediates.
//!
//! Port of the emit tail of `x86::Assembler::_emit` in
//! `erts/emulator/asmjit/x86/x86assembler.cpp`, OTP-29.1.1 (`EmitX86Op`, `EmitX86OpReg`,
//! `EmitX86R`, `EmitX86M`, `EmitModSib`, `EmitVexEvexR`, `EmitVexEvexM`) for 64-bit mode and the
//! operands erts uses: no segment overrides or 32-bit addressing. Every family file
//! builds an [`Opcode`] and calls one of these; nothing else writes instruction bytes.

use super::{Emitter, EncodeError, Gp, GpKind, Mem, MemBase, RipFixup};

/// Mandatory prefix (asmjit `Opcode::kPP_*`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Pp {
    #[default]
    None,
    P66,
    PF3,
    PF2,
}

impl Pp {
    /// The legacy prefix byte.
    const fn byte(self) -> Option<u8> {
        match self {
            Pp::None => None,
            Pp::P66 => Some(0x66),
            Pp::PF3 => Some(0xF3),
            Pp::PF2 => Some(0xF2),
        }
    }
    /// VEX `pp` field.
    const fn vex(self) -> u8 {
        match self {
            Pp::None => 0,
            Pp::P66 => 1,
            Pp::PF3 => 2,
            Pp::PF2 => 3,
        }
    }
}

/// Opcode map (asmjit `Opcode::kMM_*`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Map {
    #[default]
    Legacy,
    M0F,
    M0F38,
    M0F3A,
}

impl Map {
    /// VEX `mmmmm` field (legacy map is not VEX-encodable).
    const fn vex(self) -> u8 {
        match self {
            Map::Legacy => 0,
            Map::M0F => 1,
            Map::M0F38 => 2,
            Map::M0F3A => 3,
        }
    }
}

/// An opcode with its mandatory prefix, map and REX.W/VEX.W bit: the parts of asmjit's
/// packed `Opcode` value that 64-bit legacy and VEX encodings use.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Opcode {
    pub pp: Pp,
    pub map: Map,
    pub byte: u8,
    pub w: bool,
}

impl Opcode {
    /// One-byte-map opcode.
    pub const fn legacy(byte: u8) -> Self {
        Self {
            pp: Pp::None,
            map: Map::Legacy,
            byte,
            w: false,
        }
    }
    /// `0F xx` opcode.
    pub const fn m0f(byte: u8) -> Self {
        Self {
            map: Map::M0F,
            ..Self::legacy(byte)
        }
    }
    /// `0F 38 xx` opcode.
    pub const fn m0f38(byte: u8) -> Self {
        Self {
            map: Map::M0F38,
            ..Self::legacy(byte)
        }
    }
    /// `0F 3A xx` opcode.
    pub const fn m0f3a(byte: u8) -> Self {
        Self {
            map: Map::M0F3A,
            ..Self::legacy(byte)
        }
    }
    /// With a mandatory prefix.
    pub const fn with_pp(mut self, pp: Pp) -> Self {
        self.pp = pp;
        self
    }
    /// With REX.W / VEX.W set to `w`.
    pub const fn with_w(mut self, w: bool) -> Self {
        self.w = w;
        self
    }
    /// asmjit `Opcode::add_prefix_by_size`: indexed by the low size nibble.
    pub const fn prefix_by_size(mut self, size: u8) -> Self {
        match size & 0x0f {
            2 => self.pp = Pp::P66,
            8 => self.w = true,
            _ => {}
        }
        self
    }
    /// asmjit `Opcode::add_arith_by_size`: uses its 16-entry size mask, including the low nibble.
    pub const fn arith_by_size(mut self, size: u8) -> Self {
        match size & 0x0f {
            2 => {
                self.byte += 1;
                self.pp = Pp::P66;
            }
            4 => self.byte += 1,
            8 => {
                self.byte += 1;
                self.w = true;
            }
            _ => {}
        }
        self
    }
}

/// An immediate to append after the instruction: the low `size` bytes of `value`, little endian.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Imm {
    pub value: u64,
    pub size: u8,
}

impl Imm {
    pub const NONE: Self = Self { value: 0, size: 0 };

    pub const fn new(value: u64, size: u8) -> Self {
        Self { value, size }
    }
}

/// REX constraints from byte registers (asmjit `FIXUP_GPB`: `kX86_Rex` / `kX86_InvalidRex`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct ByteRex {
    /// `spl`/`bpl`/`sil`/`dil`: a REX prefix is required even with no REX bits set.
    pub force: bool,
    /// `ah`/`ch`/`dh`/`bh`: any REX prefix makes the encoding invalid.
    pub invalid: bool,
}

/// The ModRM.rm operand.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Rm<'a> {
    /// Register id 0..=15 (byte registers already fixed up).
    Reg(u8),
    Mem(&'a Mem),
}

/// asmjit `is_int_n<N>`.
#[inline(always)]
pub(crate) const fn is_int(value: i64, bits: u32) -> bool {
    let min = -(1i64 << (bits - 1));
    let max = (1i64 << (bits - 1)) - 1;
    value >= min && value <= max
}

/// asmjit `is_uint_n<N>`.
#[inline(always)]
pub(crate) const fn is_uint(value: i64, bits: u32) -> bool {
    value >= 0 && (value as u64) < (1u64 << bits)
}

/// Initial capacity of an emitter's code buffer on first growth.
// Port of erts/emulator/asmjit/core/codeholder.cpp:466 (CodeHolder::grow_buffer: kInitialCapacity),
// OTP-29.1.1.
const INITIAL_CODE_CAPACITY: usize = 8192;

/// Single-instruction stack buffer, safe port of asmjit's `CodeWriter`
/// (`erts/emulator/asmjit/core/codewriter_p.h`, OTP-29.1.1).
/// Every x86-64 instruction fits in 15 bytes; assembling into this buffer commits the whole
/// instruction into `Emitter::bytes` with one capacity check and no intermediate `MemEnc`.
struct InstBuf {
    bytes: [u8; 16],
    len: usize,
}

impl InstBuf {
    #[inline(always)]
    const fn new() -> Self {
        Self {
            bytes: [0; 16],
            len: 0,
        }
    }

    #[inline(always)]
    fn push(&mut self, byte: u8) {
        self.bytes[self.len & 15] = byte;
        self.len += 1;
    }

    /// Branchless `CodeWriter::emit8_if`.
    #[inline(always)]
    fn emit_if(&mut self, byte: u8, cond: bool) {
        self.bytes[self.len & 15] = byte;
        self.len += usize::from(cond);
    }

    #[inline(always)]
    fn push_u16_le(&mut self, value: u16) {
        let i = self.len;
        if i <= 14 {
            self.bytes[i..i + 2].copy_from_slice(&value.to_le_bytes());
            self.len = i + 2;
        }
    }

    #[inline(always)]
    fn push_u32_le(&mut self, value: u32) {
        let i = self.len;
        if i <= 12 {
            self.bytes[i..i + 4].copy_from_slice(&value.to_le_bytes());
            self.len = i + 4;
        }
    }

    #[inline(always)]
    fn push_u64_le(&mut self, value: u64) {
        let i = self.len;
        if i <= 8 {
            self.bytes[i..i + 8].copy_from_slice(&value.to_le_bytes());
            self.len = i + 8;
        }
    }

    #[inline(always)]
    fn emit_pp(&mut self, pp: Pp) {
        if let Some(byte) = pp.byte() {
            self.push(byte);
        }
    }

    #[inline(always)]
    fn emit_map_and_opcode(&mut self, opcode: Opcode) {
        match opcode.map {
            Map::Legacy => {}
            Map::M0F => self.push(0x0F),
            Map::M0F38 => {
                self.push(0x0F);
                self.push(0x38);
            }
            Map::M0F3A => {
                self.push(0x0F);
                self.push(0x3A);
            }
        }
        self.push(opcode.byte);
    }

    #[inline(always)]
    fn emit_imm(&mut self, imm: Imm) {
        match imm.size {
            0 => {}
            1 => self.push(imm.value as u8),
            2 => self.push_u16_le(imm.value as u16),
            4 => self.push_u32_le(imm.value as u32),
            8 => self.push_u64_le(imm.value),
            n => {
                let bytes = imm.value.to_le_bytes();
                for &byte in &bytes[..usize::from(n).min(8)] {
                    self.push(byte);
                }
            }
        }
    }

    #[inline(always)]
    fn emit_mod_sib_disp(
        &mut self,
        reg: u8,
        rm: u8,
        sib_byte: Option<u8>,
        disp: i32,
        disp_shift: u32,
        allow_no_disp: bool,
    ) {
        if disp == 0 && allow_no_disp {
            self.push(modrm(0, reg, rm));
            if let Some(s) = sib_byte {
                self.push(s);
            }
            return;
        }
        // Port of asmjit `EmitModSib` (`x86assembler.cpp:4099-4131`): shift, never `idiv`.
        let scaled = disp >> disp_shift;
        if (scaled as i8 as i32) == scaled && disp == scaled.wrapping_shl(disp_shift) {
            self.push(modrm(1, reg, rm));
            if let Some(s) = sib_byte {
                self.push(s);
            }
            self.push(scaled as u8);
        } else {
            self.push(modrm(2, reg, rm));
            if let Some(s) = sib_byte {
                self.push(s);
            }
            self.push_u32_le(disp as u32);
        }
    }

    /// Writes ModRM, optional SIB, and displacement for a validated memory operand.
    /// Returns the offset within `self` of a RIP-relative disp32, if any.
    // Port of asmjit `EmitModSib` in `erts/emulator/asmjit/x86/x86assembler.cpp:4080-4270`,
    // OTP-29.1.1.
    #[inline(always)]
    fn emit_mod_sib(&mut self, mem: &Mem, reg: u8, disp_shift: u32) -> Option<usize> {
        let disp = mem.disp;
        match (mem.base, mem.index) {
            (Some(MemBase::Gp(base)), None) => {
                let rb = base.id & 7;
                if rb == 4 {
                    self.emit_mod_sib_disp(reg, 4, Some(sib(0, 4, rb)), disp, disp_shift, true);
                } else {
                    self.emit_mod_sib_disp(reg, rb, None, disp, disp_shift, rb != 5);
                }
                None
            }
            (Some(MemBase::Gp(base)), Some(index)) => {
                let rb = base.id & 7;
                let s = sib(mem.shift, index.id, rb);
                self.emit_mod_sib_disp(reg, 4, Some(s), disp, disp_shift, rb != 5);
                None
            }
            (Some(MemBase::Rip), None) => {
                self.push(modrm(0, reg, 5));
                let rip_at = self.len;
                self.push_u32_le(disp as u32);
                Some(rip_at)
            }
            (None, Some(index)) => {
                self.push(modrm(0, reg, 4));
                self.push(sib(mem.shift, index.id, 5));
                self.push_u32_le(disp as u32);
                None
            }
            (None, None) => {
                // Absolute [DISP32]: erts' CodeHolder has no base address, so asmjit picks the
                // sign-extended SIB form for a 32-bit address.
                self.push(modrm(0, reg, 4));
                self.push(sib(0, 4, 5));
                self.push_u32_le(disp as u32);
                None
            }
            (Some(MemBase::Rip), Some(_)) => unreachable!("validated by mem_rex_xb"),
        }
    }
}

#[inline(always)]
const fn modrm(md: u8, reg: u8, rm: u8) -> u8 {
    (md << 6) | ((reg & 7) << 3) | (rm & 7)
}

#[inline(always)]
const fn sib(shift: u8, index: u8, base: u8) -> u8 {
    (shift << 6) | ((index & 7) << 3) | (base & 7)
}

/// Validates `mem`'s base and index registers and returns `(REX.X, REX.B)`.
#[inline(always)]
fn mem_rex_xb(mem: &Mem) -> Result<(u8, u8), EncodeError> {
    let x = match mem.index {
        Some(index) => {
            if index.kind != GpKind::Q64 || index.id > 15 || mem.shift > 3 || index.id == 4 {
                return Err(EncodeError::InvalidAddressIndex);
            }
            index.id >> 3
        }
        None => 0,
    };
    let b = match mem.base {
        Some(MemBase::Gp(base)) => {
            if base.kind != GpKind::Q64 || base.id > 15 {
                return Err(EncodeError::InvalidAddress);
            }
            base.id >> 3
        }
        Some(MemBase::Rip) => {
            if mem.index.is_some() {
                return Err(EncodeError::InvalidAddress);
            }
            0
        }
        None => 0,
    };
    Ok((x, b))
}

impl Emitter {
    /// Validates a general-purpose register operand and returns its ModRM id, applying asmjit's
    /// `FIXUP_GPB` byte-register rules (`ah`..`bh` encode as 4..7 and forbid REX; `spl`..`dil`
    /// need a REX prefix).
    #[inline(always)]
    pub(crate) fn gp_id(reg: Gp, rex: &mut ByteRex) -> Result<u8, EncodeError> {
        if reg.id > 15 {
            return Err(EncodeError::InvalidRegister(reg));
        }
        match reg.kind {
            GpKind::B8Hi => {
                if reg.id > 3 {
                    return Err(EncodeError::InvalidRegister(reg));
                }
                rex.invalid = true;
                Ok(reg.id + 4)
            }
            GpKind::B8Lo => {
                rex.force |= reg.id >= 4;
                Ok(reg.id)
            }
            _ => Ok(reg.id),
        }
    }

    /// Operation size of two register operands that must match (asmjit `kOperandSizeMismatch`).
    #[inline(always)]
    pub(crate) fn same_size(a: Gp, b: Gp) -> Result<u8, EncodeError> {
        if a.size() == b.size() {
            Ok(a.size())
        } else {
            Err(EncodeError::OperandSizeMismatch)
        }
    }

    /// Access size of a memory operand in a form without a register to size it.
    #[inline(always)]
    pub(crate) fn mem_size(mem: &Mem) -> Result<u8, EncodeError> {
        match mem.size {
            1 | 2 | 4 | 8 => Ok(mem.size),
            0 => Err(EncodeError::AmbiguousOperandSize),
            _ => Err(EncodeError::InvalidInstruction),
        }
    }

    /// Passes through the physical id because asmjit's release encoder truncates it in the fields.
    #[inline(always)]
    pub(crate) fn vec_id(id: u8) -> Result<u8, EncodeError> {
        Ok(id)
    }

    #[cold]
    #[inline(never)]
    fn grow_bytes(&mut self, needed: usize) {
        let extra = if self.bytes.is_empty() {
            INITIAL_CODE_CAPACITY.max(needed)
        } else {
            needed
        };
        self.bytes.reserve(extra);
    }

    #[inline(always)]
    pub(crate) fn ensure_space(&mut self, needed: usize) {
        if self.bytes.capacity() - self.bytes.len() < needed {
            self.grow_bytes(needed);
        }
    }

    #[inline(always)]
    fn commit(&mut self, buf: &InstBuf) -> usize {
        let start = self.bytes.len();
        let n = buf.len;
        self.ensure_space(16);
        // Fixed 16-byte copy lowers to a single SIMD store instead of a PLT `memcpy` call;
        // `truncate` then sets the exact instruction length in one store.
        self.bytes.extend_from_slice(&buf.bytes);
        self.bytes.truncate(start + n);
        start
    }

    #[inline(always)]
    fn rex_byte(
        w: bool,
        r: u8,
        x: u8,
        b: u8,
        byte_rex: ByteRex,
    ) -> Result<Option<u8>, EncodeError> {
        let bits = ((w as u8) << 3) | ((r & 1) << 2) | ((x & 1) << 1) | (b & 1);
        if bits == 0 && !byte_rex.force {
            return Ok(None);
        }
        if byte_rex.invalid {
            return Err(EncodeError::InvalidRexPrefix);
        }
        Ok(Some(0x40 | bits))
    }

    /// asmjit `EmitX86Op`: `[pp] [REX] [map] opcode [imm]`, no ModRM.
    #[inline]
    pub(crate) fn x86_op(&mut self, opcode: Opcode, imm: Imm) -> Result<(), EncodeError> {
        self.x86_op_with_prefix(None, opcode, imm)
    }

    /// asmjit `_emit` legacy lock/rep prefix placement before ordinary opcode emission.
    pub(crate) fn x86_op_with_prefix(
        &mut self,
        prefix: Option<u8>,
        opcode: Opcode,
        imm: Imm,
    ) -> Result<(), EncodeError> {
        let mut buf = InstBuf::new();
        if let Some(p) = prefix {
            buf.push(p);
        }
        buf.emit_pp(opcode.pp);
        buf.emit_if(0x48, opcode.w);
        buf.emit_map_and_opcode(opcode);
        buf.emit_imm(imm);
        self.commit(&buf);
        self.last_rip = None;
        Ok(())
    }

    /// asmjit `EmitVexOp`: VEX opcode without ModRM (`vzeroupper` / `vzeroall`).
    pub(crate) fn vex_op(&mut self, opcode: Opcode, l256: bool) -> Result<(), EncodeError> {
        if opcode.map == Map::Legacy || opcode.w {
            return Err(EncodeError::InvalidInstruction);
        }
        let mut buf = InstBuf::new();
        if opcode.map == Map::M0F {
            buf.push(0xC5);
            buf.push(0xF8 | ((l256 as u8) << 2) | opcode.pp.vex());
        } else {
            buf.push(0xC4);
            buf.push(0xE0 | opcode.map.vex());
            buf.push(0x78 | ((l256 as u8) << 2) | opcode.pp.vex());
        }
        buf.push(opcode.byte);
        self.commit(&buf);
        self.last_rip = None;
        Ok(())
    }

    /// asmjit `EmitX86OpReg`: register in the low opcode bits (`B8+r`, `0F C8+r`), REX.B for r8+.
    pub(crate) fn x86_op_reg(
        &mut self,
        opcode: Opcode,
        reg: u8,
        byte_rex: ByteRex,
        imm: Imm,
    ) -> Result<(), EncodeError> {
        let rex = Self::rex_byte(opcode.w, 0, 0, reg >> 3, byte_rex)?;
        let mut buf = InstBuf::new();
        buf.emit_pp(opcode.pp);
        if let Some(r) = rex {
            buf.push(r);
        }
        buf.emit_map_and_opcode(Opcode {
            byte: opcode.byte + (reg & 7),
            ..opcode
        });
        buf.emit_imm(imm);
        self.commit(&buf);
        self.last_rip = None;
        Ok(())
    }

    /// asmjit `EmitX86R`: register-register `[prefix] [pp] [REX] [map] opcode ModRM [imm]`.
    // Port of erts/emulator/asmjit/x86/x86assembler.cpp:3963-3990 (EmitX86R), OTP-29.1.1.
    #[inline]
    fn x86_r_with_prefix(
        &mut self,
        prefix: Option<u8>,
        opcode: Opcode,
        reg: u8,
        rb: u8,
        byte_rex: ByteRex,
        imm: Imm,
    ) -> Result<(), EncodeError> {
        let rex = Self::rex_byte(opcode.w, reg >> 3, 0, rb >> 3, byte_rex)?;
        let mut buf = InstBuf::new();
        if let Some(p) = prefix {
            buf.push(p);
        }
        buf.emit_pp(opcode.pp);
        if let Some(r) = rex {
            buf.push(r);
        }
        buf.emit_map_and_opcode(opcode);
        buf.push(modrm(3, reg, rb));
        buf.emit_imm(imm);
        self.commit(&buf);
        self.last_rip = None;
        Ok(())
    }

    /// asmjit `EmitX86M` + `EmitModSib`: memory operand `[prefix] [pp] [REX] [map] opcode ModRM [SIB] [disp] [imm]`.
    // Port of erts/emulator/asmjit/x86/x86assembler.cpp:4035-4131 (EmitX86M, EmitModSib), OTP-29.1.1.
    fn x86_m_with_prefix(
        &mut self,
        prefix: Option<u8>,
        opcode: Opcode,
        reg: u8,
        mem: &Mem,
        byte_rex: ByteRex,
        imm: Imm,
    ) -> Result<(), EncodeError> {
        let (x, b) = mem_rex_xb(mem)?;
        let rex = Self::rex_byte(opcode.w, reg >> 3, x, b, byte_rex)?;
        let mut buf = InstBuf::new();
        if let Some(p) = prefix {
            buf.push(p);
        }
        buf.emit_pp(opcode.pp);
        if let Some(r) = rex {
            buf.push(r);
        }
        buf.emit_map_and_opcode(opcode);
        let rip_at = buf.emit_mod_sib(mem, reg, 0);
        buf.emit_imm(imm);
        let start = self.commit(&buf);
        self.last_rip = rip_at.map(|at| RipFixup {
            disp_at: start + at,
            end: start + buf.len,
        });
        Ok(())
    }

    /// asmjit `EmitX86R` / `EmitX86M`: `[pp] [REX] [map] opcode ModRM [SIB] [disp] [imm]` with
    /// ModRM.reg = `reg` (a register id or an opcode extension `/n`).
    #[inline(always)]
    pub(crate) fn x86_rm(
        &mut self,
        opcode: Opcode,
        reg: u8,
        rm: Rm<'_>,
        byte_rex: ByteRex,
        imm: Imm,
    ) -> Result<(), EncodeError> {
        match rm {
            Rm::Reg(rb) => self.x86_r_with_prefix(None, opcode, reg, rb, byte_rex, imm),
            Rm::Mem(mem) => self.x86_m_with_prefix(None, opcode, reg, mem, byte_rex, imm),
        }
    }

    /// asmjit `_emit` legacy lock/rep prefix placement before ModRM instruction emission.
    #[inline(always)]
    pub(crate) fn x86_rm_with_prefix(
        &mut self,
        prefix: Option<u8>,
        opcode: Opcode,
        reg: u8,
        rm: Rm<'_>,
        byte_rex: ByteRex,
        imm: Imm,
    ) -> Result<(), EncodeError> {
        match rm {
            Rm::Reg(rb) => self.x86_r_with_prefix(prefix, opcode, reg, rb, byte_rex, imm),
            Rm::Mem(mem) => self.x86_m_with_prefix(prefix, opcode, reg, mem, byte_rex, imm),
        }
    }

    /// Port of asmjit `x86::Assembler::align` with `kOptimizedAlign` for code sections.
    pub(crate) fn code_align(&mut self, alignment: u32) -> Result<(), EncodeError> {
        if alignment <= 1 {
            return Ok(());
        }
        if alignment > 64 || !alignment.is_power_of_two() {
            return Err(EncodeError::InvalidAlignment);
        }

        const NOPS: [&[u8]; 9] = [
            &[0x90],
            &[0x66, 0x90],
            &[0x0F, 0x1F, 0x00],
            &[0x0F, 0x1F, 0x40, 0x00],
            &[0x0F, 0x1F, 0x44, 0x00, 0x00],
            &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
            &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
            &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
            &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        ];

        let align = alignment as usize;
        let mut remaining = self.bytes.len().wrapping_neg() & (align - 1);
        if remaining == 0 {
            return Ok(());
        }
        self.ensure_space(remaining);
        while remaining > 0 {
            let chunk = remaining.min(NOPS.len());
            self.bytes.extend_from_slice(NOPS[chunk - 1]);
            remaining -= chunk;
        }
        self.last_rip = None;
        Ok(())
    }

    /// Port of asmjit `EmitVexEvexR` / `EmitVexEvexM` in `x86assembler.cpp`, OTP-29.1.1:
    /// selects EVEX when a register needs its fifth id bit, otherwise emits VEX.
    ///
    /// `reg` is ModRM.reg, `vvvv` the extra source register (0 when unused), `l256` selects
    /// VEX.L. The two-byte `C5` form is used when W, X and B are clear and the map is `0F`.
    pub(crate) fn vex_rm(
        &mut self,
        opcode: Opcode,
        l256: bool,
        reg: u8,
        vvvv: u8,
        rm: Rm<'_>,
        imm: Imm,
    ) -> Result<(), EncodeError> {
        if opcode.map == Map::Legacy {
            return Err(EncodeError::InvalidInstruction);
        }
        let (x, b, rm_hi, is_reg) = match rm {
            Rm::Reg(rb) => (0, rb >> 3, (rb >> 4) & 1, true),
            Rm::Mem(mem) => {
                let (x, b) = mem_rex_xb(mem)?;
                (x, b, 0, false)
            }
        };
        let mut buf = InstBuf::new();
        if (reg | vvvv) & 0x10 != 0 || rm_hi != 0 {
            let p0 = (((!(reg >> 3)) & 1) << 7)
                | (((!(if is_reg { rm_hi } else { x })) & 1) << 6)
                | (((!b) & 1) << 5)
                | (((!(reg >> 4)) & 1) << 4)
                | opcode.map.vex();
            let p1 = ((opcode.w as u8) << 7) | ((!vvvv & 0xF) << 3) | 0x04 | opcode.pp.vex();
            let p2 = ((l256 as u8) << 5) | (((!vvvv >> 4) & 1) << 3);
            buf.push(0x62);
            buf.push(p0);
            buf.push(p1);
            buf.push(p2);
            buf.push(opcode.byte);
        } else {
            let r = (reg >> 3) & 1;
            let tail = ((!vvvv & 0xF) << 3) | ((l256 as u8) << 2) | opcode.pp.vex();
            if !opcode.w && x == 0 && b == 0 && opcode.map == Map::M0F {
                buf.push(0xC5);
                buf.push(((r ^ 1) << 7) | tail);
            } else {
                let rxb = ((r ^ 1) << 7) | (((x & 1) ^ 1) << 6) | (((b & 1) ^ 1) << 5);
                buf.push(0xC4);
                buf.push(rxb | opcode.map.vex());
                buf.push(((opcode.w as u8) << 7) | tail);
            }
            buf.push(opcode.byte);
        }
        let rip_at = match rm {
            Rm::Reg(rb) => {
                buf.push(modrm(3, reg, rb));
                None
            }
            Rm::Mem(mem) => buf.emit_mod_sib(mem, reg, 0),
        };
        buf.emit_imm(imm);
        let start = self.commit(&buf);
        self.last_rip = rip_at.map(|at| RipFixup {
            disp_at: start + at,
            end: start + buf.len,
        });
        Ok(())
    }

    /// Port of asmjit `EmitVexEvexM` in `x86assembler.cpp`, OTP-29.1.1, for the 512-bit
    /// full-vector memory tuple used by `vmovups zmm, [mem]` and `vmovups [mem], zmm`.
    pub(crate) fn evex_rm_512(
        &mut self,
        opcode: Opcode,
        reg: u8,
        mem: &Mem,
        imm: Imm,
    ) -> Result<(), EncodeError> {
        if opcode.map == Map::Legacy {
            return Err(EncodeError::InvalidInstruction);
        }
        let (x, b) = mem_rex_xb(mem)?;
        let p0 = (((!(reg >> 3)) & 1) << 7)
            | (((!x) & 1) << 6)
            | (((!b) & 1) << 5)
            | (((!(reg >> 4)) & 1) << 4)
            | opcode.map.vex();
        let p1 = ((opcode.w as u8) << 7) | 0x7C | opcode.pp.vex();
        // LL=10 selects 512 bits, V'=1 denotes the unused vvvv operand, and aaa=0 selects k0.
        let p2 = 0x48;
        let mut buf = InstBuf::new();
        buf.push(0x62);
        buf.push(p0);
        buf.push(p1);
        buf.push(p2);
        buf.push(opcode.byte);
        let rip_at = buf.emit_mod_sib(mem, reg, 6);
        buf.emit_imm(imm);
        let start = self.commit(&buf);
        self.last_rip = rip_at.map(|at| RipFixup {
            disp_at: start + at,
            end: start + buf.len,
        });
        Ok(())
    }

    /// Emits a 1- or 2-byte branch opcode and a 1- or 4-byte relative displacement directly.
    // Port of erts/emulator/asmjit/x86/x86assembler.cpp:4918-4939 (EmitJmpCallRel), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn emit_branch_bytes(
        &mut self,
        op0: u8,
        op1: u8,
        two_byte_op: bool,
        disp: i32,
        width: u8,
    ) {
        self.last_rip = None;
        let mut buf = InstBuf::new();
        buf.push(op0);
        buf.emit_if(op1, two_byte_op);
        if width == 1 {
            buf.push(disp as u8);
        } else {
            buf.push_u32_le(disp as u32);
        }
        self.commit(&buf);
    }

    /// Emits a branch opcode and a zeroed relative displacement for the label layer to resolve.
    ///
    /// Port of asmjit `EmitJmpCall` / `EmitRel` in
    /// `erts/emulator/asmjit/x86/x86assembler.cpp`, OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn emit_relative_placeholder(&mut self, opcode: &[u8], width: u8) -> (usize, usize) {
        let displacement = self.bytes.len() + opcode.len();
        self.emit_relative(opcode, &[0; 4][..usize::from(width)]);
        (displacement, self.bytes.len())
    }

    /// Writes a branch opcode and its displacement, as `EmitJmpCallRel` does.
    // Port of erts/emulator/asmjit/x86/x86assembler.cpp:4918-4939, OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn emit_relative(&mut self, opcode: &[u8], displacement: &[u8]) {
        self.last_rip = None;
        let mut buf = InstBuf::new();
        for &b in opcode {
            buf.push(b);
        }
        for &b in displacement {
            buf.push(b);
        }
        self.commit(&buf);
    }

    /// Patches a previously emitted relative displacement.
    #[inline(always)]
    pub(crate) fn patch(&mut self, offset: usize, bytes: &[u8]) {
        self.bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
        self.last_rip = None;
    }

    /// Truncates bytes after a failed buffer callback.
    #[inline(always)]
    pub(crate) fn truncate(&mut self, len: usize) {
        self.bytes.truncate(len);
        self.last_rip = None;
    }
}
