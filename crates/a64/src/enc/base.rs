//! Base integer encodings from asmjit Assembler::_emit.
//! Port of erts/emulator/asmjit/arm/a64assembler.cpp:863-2128, OTP-29.1.1.

use super::{
    Cond, Emitter, EncodeError, Extended, Gpr, GprKind, Shift, Shifted, Width,
    encode_logical_immediate,
};

impl Emitter {
    fn add_sub_imm(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        imm: u16,
        shift12: bool,
        op: u32,
        flags: bool,
    ) -> Result<(), EncodeError> {
        let width = Self::same(rd, rn)?;
        let d = Self::reg(rd, width, !flags, flags)?;
        let n = Self::reg(rn, width, true, false)?;
        let imm = Self::checked_unsigned(imm as u64, 12)?;
        let sf = if width == Width::X64 { 1 << 31 } else { 0 };
        self.emit(
            sf | 0x1100_0000
                | (op << 30)
                | ((flags as u32) << 29)
                | (n << 5)
                | (d)
                | (imm << 10)
                | ((shift12 as u32) << 22),
        );
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn add_sub_reg(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        rm: Gpr,
        op: u32,
        flags: bool,
        shift: Shift,
        amount: u8,
    ) -> Result<(), EncodeError> {
        let width = Self::same(rd, rn)?;
        if rm.width != width {
            return Err(EncodeError::WidthMismatch);
        }
        let d = Self::reg(rd, width, false, true)?;
        let n = Self::reg(rn, width, false, true)?;
        let m = Self::reg(rm, width, false, true)?;
        let max = if width == Width::X64 { 63 } else { 31 };
        if amount > max {
            return Err(EncodeError::InvalidShift(amount));
        }
        let sf = if width == Width::X64 { 1 << 31 } else { 0 };
        self.emit(
            sf | 0x0b00_0000
                | (op << 30)
                | ((flags as u32) << 29)
                | (m << 16)
                | ((shift as u32) << 22)
                | ((amount as u32) << 10)
                | (n << 5)
                | d,
        );
        Ok(())
    }
    /// ADD immediate (12-bit, optionally shifted by 12).
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:296, OTP-29.1.1.
    pub fn add_imm(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        imm: u16,
        shift12: bool,
    ) -> Result<(), EncodeError> {
        self.add_sub_imm(rd, rn, imm, shift12, 0, false)
    }
    /// ADDS immediate.
    pub fn adds_imm(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        imm: u16,
        shift12: bool,
    ) -> Result<(), EncodeError> {
        self.add_sub_imm(rd, rn, imm, shift12, 0, true)
    }
    /// SUB immediate.
    pub fn sub_imm(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        imm: u16,
        shift12: bool,
    ) -> Result<(), EncodeError> {
        self.add_sub_imm(rd, rn, imm, shift12, 1, false)
    }
    /// SUBS immediate.
    pub fn subs_imm(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        imm: u16,
        shift12: bool,
    ) -> Result<(), EncodeError> {
        self.add_sub_imm(rd, rn, imm, shift12, 1, true)
    }
    /// ADD shifted register.
    pub fn add_reg(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        rm: Gpr,
        shift: Shift,
        amount: u8,
    ) -> Result<(), EncodeError> {
        self.add_sub_reg(rd, rn, rm, 0, false, shift, amount)
    }
    /// ADDS shifted register.
    pub fn adds_reg(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        rm: Gpr,
        shift: Shift,
        amount: u8,
    ) -> Result<(), EncodeError> {
        self.add_sub_reg(rd, rn, rm, 0, true, shift, amount)
    }
    /// SUB shifted register.
    pub fn sub_reg(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        rm: Gpr,
        shift: Shift,
        amount: u8,
    ) -> Result<(), EncodeError> {
        self.add_sub_reg(rd, rn, rm, 1, false, shift, amount)
    }
    /// SUBS shifted register.
    pub fn subs_reg(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        rm: Gpr,
        shift: Shift,
        amount: u8,
    ) -> Result<(), EncodeError> {
        self.add_sub_reg(rd, rn, rm, 1, true, shift, amount)
    }
    /// ADD extended register operand.
    pub fn add_ext(&mut self, rd: Gpr, rn: Gpr, op: Extended) -> Result<(), EncodeError> {
        self.add_sub_ext(rd, rn, op, 0, false)
    }
    /// SUB extended register operand.
    pub fn sub_ext(&mut self, rd: Gpr, rn: Gpr, op: Extended) -> Result<(), EncodeError> {
        self.add_sub_ext(rd, rn, op, 1, false)
    }
    /// CMP extended register operand (`SUBS XZR, Rn, Rm{, extend}`).
    pub fn cmp_ext(&mut self, rn: Gpr, op: Extended) -> Result<(), EncodeError> {
        let width = rn.width;
        if op.reg.width != Width::W32 && op.reg.width != Width::X64 {
            return Err(EncodeError::WidthMismatch);
        }
        let n = Self::reg(rn, width, true, false)?;
        let m = Self::reg(op.reg, op.reg.width, false, true)?;
        if op.amount > 4 {
            return Err(EncodeError::InvalidShift(op.amount));
        }
        let sf = if width == Width::X64 { 1 << 31 } else { 0 };
        self.emit(
            sf | 0x6b20_0000
                | (m << 16)
                | ((op.extend as u32) << 13)
                | ((op.amount as u32) << 10)
                | (n << 5)
                | 31,
        );
        Ok(())
    }
    fn add_sub_ext(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        op: Extended,
        opc: u32,
        flags: bool,
    ) -> Result<(), EncodeError> {
        let width = Self::same(rd, rn)?;
        if op.reg.width != Width::W32 && op.reg.width != Width::X64 {
            return Err(EncodeError::WidthMismatch);
        }
        let d = Self::reg(rd, width, true, false)?;
        let n = Self::reg(rn, width, true, false)?;
        let m = Self::reg(op.reg, op.reg.width, false, true)?;
        if op.amount > 4 {
            return Err(EncodeError::InvalidShift(op.amount));
        }
        let sf = if width == Width::X64 { 1 << 31 } else { 0 };
        self.emit(
            sf | 0x0b20_0000
                | (opc << 30)
                | ((flags as u32) << 29)
                | (m << 16)
                | ((op.extend as u32) << 13)
                | ((op.amount as u32) << 10)
                | (n << 5)
                | d,
        );
        Ok(())
    }
    /// ADC register.
    pub fn adc(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.carry(rd, rn, rm, 0)
    }
    /// SBC register.
    pub fn sbc(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.carry(rd, rn, rm, 1)
    }
    fn carry(&mut self, rd: Gpr, rn: Gpr, rm: Gpr, opc: u32) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        if rm.width != w {
            return Err(EncodeError::WidthMismatch);
        }
        let (d, n, m) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
            Self::reg(rm, w, false, true)?,
        );
        let sf = if w == Width::X64 { 1 << 31 } else { 0 };
        self.emit(sf | 0x1a00_0000 | (opc << 30) | (m << 16) | (n << 5) | d);
        Ok(())
    }

    /// AND logical immediate; `is_logical_immediate` can preflight the value.
    pub fn and_imm(&mut self, rd: Gpr, rn: Gpr, value: u64) -> Result<(), EncodeError> {
        self.logical_imm(rd, rn, value, 0)
    }
    /// ORR logical immediate.
    pub fn orr_imm(&mut self, rd: Gpr, rn: Gpr, value: u64) -> Result<(), EncodeError> {
        self.logical_imm(rd, rn, value, 1)
    }
    /// EOR logical immediate.
    pub fn eor_imm(&mut self, rd: Gpr, rn: Gpr, value: u64) -> Result<(), EncodeError> {
        self.logical_imm(rd, rn, value, 2)
    }
    /// ANDS logical immediate.
    pub fn ands_imm(&mut self, rd: Gpr, rn: Gpr, value: u64) -> Result<(), EncodeError> {
        self.logical_imm(rd, rn, value, 3)
    }
    fn logical_imm(&mut self, rd: Gpr, rn: Gpr, value: u64, opc: u32) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        let bits = if w == Width::X64 { 64u8 } else { 32u8 };
        let (d, n) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
        );
        let (nbit, immr, imms) = encode_logical_immediate(value, bits)
            .ok_or(EncodeError::UnencodableLogicalImmediate(value))?;
        let sf = if bits == 64 { 1 << 31 } else { 0 };
        self.emit(
            sf | 0x1200_0000
                | (opc << 29)
                | (nbit << 22)
                | (immr << 16)
                | (imms << 10)
                | (n << 5)
                | d,
        );
        Ok(())
    }
    /// AND shifted register.
    pub fn and_reg(&mut self, rd: Gpr, rn: Gpr, op: Shifted) -> Result<(), EncodeError> {
        self.logical_reg(rd, rn, op, 0, false)
    }
    /// ANDS shifted register.
    pub fn ands_reg(&mut self, rd: Gpr, rn: Gpr, op: Shifted) -> Result<(), EncodeError> {
        self.logical_reg(rd, rn, op, 3, false)
    }
    /// ORR shifted register.
    pub fn orr_reg(&mut self, rd: Gpr, rn: Gpr, op: Shifted) -> Result<(), EncodeError> {
        self.logical_reg(rd, rn, op, 1, false)
    }
    /// EOR shifted register.
    pub fn eor_reg(&mut self, rd: Gpr, rn: Gpr, op: Shifted) -> Result<(), EncodeError> {
        self.logical_reg(rd, rn, op, 2, false)
    }
    /// BIC shifted register.
    pub fn bic_reg(&mut self, rd: Gpr, rn: Gpr, op: Shifted) -> Result<(), EncodeError> {
        self.logical_reg(rd, rn, op, 0, true)
    }
    fn logical_reg(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        op: Shifted,
        opc: u32,
        invert: bool,
    ) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        if op.reg.width != w {
            return Err(EncodeError::WidthMismatch);
        }
        let (d, n, m) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
            Self::reg(op.reg, w, false, true)?,
        );
        let max = if w == Width::X64 { 63 } else { 31 };
        if op.amount > max {
            return Err(EncodeError::InvalidShift(op.amount));
        }
        let sf = if w == Width::X64 { 1 << 31 } else { 0 };
        self.emit(
            sf | 0x0a00_0000
                | (opc << 29)
                | ((invert as u32) << 21)
                | (m << 16)
                | ((op.shift as u32) << 22)
                | ((op.amount as u32) << 10)
                | (n << 5)
                | d,
        );
        Ok(())
    }

    /// CMP immediate (SUBS to zero register).
    pub fn cmp_imm(&mut self, rn: Gpr, imm: u16, shift12: bool) -> Result<(), EncodeError> {
        let zr = if rn.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.subs_imm(zr, rn, imm, shift12)
    }
    /// CMP shifted register.
    pub fn cmp_reg(
        &mut self,
        rn: Gpr,
        rm: Gpr,
        shift: Shift,
        amount: u8,
    ) -> Result<(), EncodeError> {
        let zr = if rn.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.subs_reg(zr, rn, rm, shift, amount)
    }
    /// CMN immediate.
    pub fn cmn_imm(&mut self, rn: Gpr, imm: u16, shift12: bool) -> Result<(), EncodeError> {
        let zr = if rn.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.adds_imm(zr, rn, imm, shift12)
    }
    /// CMN shifted register.
    pub fn cmn_reg(
        &mut self,
        rn: Gpr,
        rm: Gpr,
        shift: Shift,
        amount: u8,
    ) -> Result<(), EncodeError> {
        let zr = if rn.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.adds_reg(zr, rn, rm, shift, amount)
    }
    /// TST logical immediate.
    pub fn tst_imm(&mut self, rn: Gpr, value: u64) -> Result<(), EncodeError> {
        let zr = if rn.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.ands_imm(zr, rn, value)
    }
    /// TST shifted register.
    pub fn tst_reg(
        &mut self,
        rn: Gpr,
        rm: Gpr,
        shift: Shift,
        amount: u8,
    ) -> Result<(), EncodeError> {
        let zr = if rn.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.ands_reg(
            zr,
            rn,
            Shifted {
                reg: rm,
                shift,
                amount,
            },
        )
    }
    /// CCMP register with NZCV fallback.
    pub fn ccmp_reg(&mut self, rn: Gpr, rm: Gpr, nzcv: u8, cond: Cond) -> Result<(), EncodeError> {
        self.conditional_compare(rn, rm, nzcv, cond, 0)
    }
    /// CCMN register with NZCV fallback.
    pub fn ccmn_reg(&mut self, rn: Gpr, rm: Gpr, nzcv: u8, cond: Cond) -> Result<(), EncodeError> {
        self.conditional_compare(rn, rm, nzcv, cond, 1)
    }
    /// CCMP immediate.
    pub fn ccmp_imm(&mut self, rn: Gpr, imm: u8, nzcv: u8, cond: Cond) -> Result<(), EncodeError> {
        self.conditional_compare_imm(rn, imm, nzcv, cond, 0)
    }
    /// CCMN immediate.
    pub fn ccmn_imm(&mut self, rn: Gpr, imm: u8, nzcv: u8, cond: Cond) -> Result<(), EncodeError> {
        self.conditional_compare_imm(rn, imm, nzcv, cond, 1)
    }
    fn conditional_compare_imm(
        &mut self,
        rn: Gpr,
        imm: u8,
        nzcv: u8,
        cond: Cond,
        op: u32,
    ) -> Result<(), EncodeError> {
        if imm > 31 || nzcv > 15 {
            return Err(EncodeError::ImmediateOutOfRange {
                value: imm.max(nzcv) as i64,
                min: 0,
                max: 31,
            });
        }
        let n = Self::reg(rn, rn.width, false, true)?;
        let sf = if rn.width == Width::X64 { 1 << 31 } else { 0 };
        self.emit(
            sf | 0x3a40_0800
                | ((1 - op) << 30)
                | ((imm as u32) << 16)
                | ((cond as u32) << 12)
                | (n << 5)
                | nzcv as u32,
        );
        Ok(())
    }
    fn conditional_compare(
        &mut self,
        rn: Gpr,
        rm: Gpr,
        nzcv: u8,
        cond: Cond,
        op: u32,
    ) -> Result<(), EncodeError> {
        let w = Self::same(rn, rm)?;
        if nzcv > 15 {
            return Err(EncodeError::ImmediateOutOfRange {
                value: nzcv as i64,
                min: 0,
                max: 15,
            });
        }
        let (n, m) = (
            Self::reg(rn, w, false, true)?,
            Self::reg(rm, w, false, true)?,
        );
        let sf = if w == Width::X64 { 1 << 31 } else { 0 };
        self.emit(
            sf | 0x3a40_0000
                | ((1 - op) << 30)
                | (m << 16)
                | ((cond as u32) << 12)
                | (n << 5)
                | nzcv as u32,
        );
        Ok(())
    }

    /// MOV register alias (ORR with zero register).
    pub fn mov_reg(&mut self, rd: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        let w = Self::same(rd, rm)?;
        if rd.kind == GprKind::Sp || rm.kind == GprKind::Sp {
            return self.add_imm(rd, rm, 0, false);
        }
        let zr = if w == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.orr_reg(
            rd,
            zr,
            Shifted {
                reg: rm,
                shift: Shift::Lsl,
                amount: 0,
            },
        )
    }
    /// Emits AsmJit's `mov` pseudo-instruction for an immediate operand.
    // Port of erts/emulator/asmjit/arm/a64assembler.cpp:329-407,1074-1148, OTP-29.1.1.
    pub fn mov_const(&mut self, rd: Gpr, value: u64) -> Result<(), EncodeError> {
        let value = if rd.width == Width::W32 {
            value & 0xffff_ffff
        } else {
            value
        };
        let bits = if rd.width == Width::X64 { 64 } else { 32 };
        if let Ok(value32) = u32::try_from(value) {
            let low = value32 as u16;
            let high = (value32 >> 16) as u16;
            let wd = Gpr {
                width: Width::W32,
                ..rd
            };
            if rd.kind != GprKind::Sp {
                if high == 0 {
                    return self.movz(rd, low, 0);
                }
                if high == u16::MAX {
                    return self.movn(wd, !low, 0);
                }
                if low == 0 {
                    return self.movz(rd, high, 16);
                }
                if low == u16::MAX {
                    return self.movn(wd, !high, 16);
                }
            }
            if self.mov_logical_imm(rd, bits, value)? {
                return Ok(());
            }
            self.movz(rd, low, 0)?;
            return self.movk(wd, high, 16);
        }

        let chunks = [
            value as u16,
            (value >> 16) as u16,
            (value >> 32) as u16,
            (value >> 48) as u16,
        ];
        let zeros = chunks.iter().filter(|&&chunk| chunk == 0).count();
        let ones = chunks.iter().filter(|&&chunk| chunk == u16::MAX).count();
        if (zeros.max(ones) < 3 || rd.kind == GprKind::Sp)
            && self.mov_logical_imm(rd, bits, value)?
        {
            return Ok(());
        }

        let fill = if zeros >= ones { 0 } else { u16::MAX };
        let mut chunks = chunks
            .into_iter()
            .enumerate()
            .filter(|&(_, chunk)| chunk != fill);
        if let Some((index, chunk)) = chunks.next() {
            if fill == 0 {
                self.movz(rd, chunk, index as u8 * 16)?;
            } else {
                self.movn(rd, !chunk, index as u8 * 16)?;
            }
            for (index, chunk) in chunks {
                self.movk(rd, chunk, index as u8 * 16)?;
            }
        } else {
            self.movn(rd, 0, 0)?;
        }
        Ok(())
    }

    // Port of erts/emulator/asmjit/arm/a64assembler.cpp:1129-1140, OTP-29.1.1.
    fn mov_logical_imm(&mut self, rd: Gpr, bits: u8, value: u64) -> Result<bool, EncodeError> {
        if rd.kind == GprKind::Zr {
            return Ok(false);
        }
        let Some((n, r, s)) = encode_logical_immediate(value, bits) else {
            return Ok(false);
        };
        let d = Self::reg(rd, rd.width, true, false)?;
        let sf = if bits == 64 { 1 << 31 } else { 0 };
        self.emit(sf | 0x3200_03e0 | (n << 22) | (r << 16) | (s << 10) | d);
        Ok(true)
    }
    /// MOVZ wide immediate.
    pub fn movz(&mut self, rd: Gpr, imm: u16, shift: u8) -> Result<(), EncodeError> {
        self.move_wide(rd, imm, shift, 2)
    }
    /// MOVN wide immediate.
    pub fn movn(&mut self, rd: Gpr, imm: u16, shift: u8) -> Result<(), EncodeError> {
        self.move_wide(rd, imm, shift, 0)
    }
    /// MOVK wide immediate.
    pub fn movk(&mut self, rd: Gpr, imm: u16, shift: u8) -> Result<(), EncodeError> {
        self.move_wide(rd, imm, shift, 3)
    }
    fn move_wide(&mut self, rd: Gpr, imm: u16, shift: u8, opc: u32) -> Result<(), EncodeError> {
        let max = if rd.width == Width::X64 { 48 } else { 16 };
        if shift > max || !shift.is_multiple_of(16) {
            return Err(EncodeError::InvalidShift(shift));
        }
        let d = Self::reg(rd, rd.width, false, true)?;
        let sf = if rd.width == Width::X64 { 1 << 31 } else { 0 };
        self.emit(
            sf | 0x1280_0000
                | (opc << 29)
                | (((shift / 16) as u32) << 21)
                | ((imm as u32) << 5)
                | d,
        );
        Ok(())
    }

    /// LSL immediate alias.
    pub fn lsl_imm(&mut self, rd: Gpr, rn: Gpr, amount: u8) -> Result<(), EncodeError> {
        self.bitfield_shift(rd, rn, amount, 0)
    }
    /// LSR immediate alias.
    pub fn lsr_imm(&mut self, rd: Gpr, rn: Gpr, amount: u8) -> Result<(), EncodeError> {
        self.bitfield_shift(rd, rn, amount, 1)
    }
    /// ASR immediate alias.
    pub fn asr_imm(&mut self, rd: Gpr, rn: Gpr, amount: u8) -> Result<(), EncodeError> {
        self.bitfield_shift(rd, rn, amount, 2)
    }
    /// ROR immediate alias.
    pub fn ror_imm(&mut self, rd: Gpr, rn: Gpr, amount: u8) -> Result<(), EncodeError> {
        self.extr(rd, rn, rn, amount)
    }
    /// LSL by a register.
    pub fn lsl_reg(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.variable_shift(rd, rn, rm, 0)
    }
    /// LSR by a register.
    pub fn lsr_reg(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.variable_shift(rd, rn, rm, 1)
    }
    /// ASR by a register.
    pub fn asr_reg(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.variable_shift(rd, rn, rm, 2)
    }
    /// ROR by a register.
    pub fn ror_reg(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.variable_shift(rd, rn, rm, 3)
    }
    fn variable_shift(&mut self, rd: Gpr, rn: Gpr, rm: Gpr, kind: u32) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        if rm.width != w {
            return Err(EncodeError::WidthMismatch);
        }
        let (d, n, m) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
            Self::reg(rm, w, false, true)?,
        );
        let sf = if w == Width::X64 { 1 << 31 } else { 0 };
        self.emit(sf | 0x1ac0_2000 | (kind << 10) | (m << 16) | (n << 5) | d);
        Ok(())
    }
    fn bitfield_shift(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        amount: u8,
        kind: u32,
    ) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        let bits = if w == Width::X64 { 64u32 } else { 32u32 };
        if amount as u32 >= bits {
            return Err(EncodeError::InvalidShift(amount));
        }
        let (d, n) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
        );
        let sf = if bits == 64 { 1 << 31 } else { 0 };
        let immr = if kind == 0 {
            (bits - amount as u32) % bits
        } else {
            amount as u32
        };
        let imms = if kind == 0 {
            bits - 1 - amount as u32
        } else {
            bits - 1
        };
        let opc = if kind == 2 { 0x1300_0000 } else { 0x5300_0000 };
        let n_bit = if bits == 64 { 1 << 22 } else { 0 };
        self.emit(sf | opc | n_bit | ((immr & 63) << 16) | ((imms & 63) << 10) | (n << 5) | d);
        Ok(())
    }
    /// EXTR, used for rotate-right aliases.
    pub fn extr(&mut self, rd: Gpr, rn: Gpr, rm: Gpr, lsb: u8) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        if rm.width != w {
            return Err(EncodeError::WidthMismatch);
        }
        let bits = if w == Width::X64 { 64 } else { 32 };
        if lsb >= bits {
            return Err(EncodeError::InvalidShift(lsb));
        }
        let (d, n, m) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
            Self::reg(rm, w, false, true)?,
        );
        let sf = if bits == 64 { 1 << 31 } else { 0 };
        let n_bit = if bits == 64 { 1 << 22 } else { 0 };
        self.emit(sf | 0x1380_0000 | n_bit | (m << 16) | ((lsb as u32) << 10) | (n << 5) | d);
        Ok(())
    }
    /// BFI bitfield insert.
    pub fn bfi(&mut self, rd: Gpr, rn: Gpr, lsb: u8, width: u8) -> Result<(), EncodeError> {
        self.bitfield(rd, rn, lsb, width, 1)
    }
    /// BFXIL bitfield extract/insertion alias.
    pub fn bfxil(&mut self, rd: Gpr, rn: Gpr, lsb: u8, width: u8) -> Result<(), EncodeError> {
        self.bitfield(rd, rn, lsb, width, 0)
    }
    /// UBFX unsigned bitfield extract.
    pub fn ubfx(&mut self, rd: Gpr, rn: Gpr, lsb: u8, width: u8) -> Result<(), EncodeError> {
        self.bitfield(rd, rn, lsb, width, 2)
    }
    /// SBFX signed bitfield extract.
    pub fn sbfx(&mut self, rd: Gpr, rn: Gpr, lsb: u8, width: u8) -> Result<(), EncodeError> {
        self.bitfield(rd, rn, lsb, width, 3)
    }
    /// UBFIZ unsigned bitfield insert in zero.
    pub fn ubfiz(&mut self, rd: Gpr, rn: Gpr, lsb: u8, width: u8) -> Result<(), EncodeError> {
        self.bitfield(rd, rn, lsb, width, 4)
    }
    fn bitfield(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        lsb: u8,
        width: u8,
        kind: u32,
    ) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        let bits = if w == Width::X64 { 64 } else { 32 };
        if width == 0 || lsb as u32 + width as u32 > bits {
            return Err(EncodeError::InvalidShift(lsb));
        }
        let (d, n) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
        );
        let (immr, imms) = if kind == 0 {
            (lsb as u32, (lsb as u32 + width as u32 - 1) & (bits - 1))
        } else if kind == 1 {
            (
                (bits - lsb as u32) & (bits - 1),
                (width as u32 - 1) & (bits - 1),
            )
        } else if kind == 4 {
            ((bits - lsb as u32) & (bits - 1), width as u32 - 1)
        } else {
            (lsb as u32, (lsb as u32 + width as u32 - 1) & (bits - 1))
        };
        let base = match kind {
            1 => 0x3300_0000,
            3 => 0x1300_0000,
            _ => 0x5300_0000,
        };
        let sf = if bits == 64 { 1 << 31 } else { 0 };
        let n_bit = if bits == 64 { 1 << 22 } else { 0 };
        let base = if kind == 0 || kind == 1 {
            0x3300_0000
        } else {
            base
        };
        self.emit(sf | base | n_bit | ((immr & 63) << 16) | ((imms & 63) << 10) | (n << 5) | d);
        Ok(())
    }

    /// MUL alias (MADD with zero addend).
    pub fn mul(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.madd(
            rd,
            rn,
            rm,
            if rd.width == Width::X64 {
                Gpr::xzr()
            } else {
                Gpr::wzr()
            },
            false,
        )
    }
    /// MADD.
    pub fn madd(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        rm: Gpr,
        ra: Gpr,
        subtract: bool,
    ) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        if rm.width != w || ra.width != w {
            return Err(EncodeError::WidthMismatch);
        }
        let (d, n, m, a) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
            Self::reg(rm, w, false, true)?,
            Self::reg(ra, w, false, true)?,
        );
        let sf = if w == Width::X64 { 1 << 31 } else { 0 };
        self.emit(
            sf | 0x1b00_0000 | (m << 16) | ((subtract as u32) << 15) | (a << 10) | (n << 5) | d,
        );
        Ok(())
    }
    /// MSUB.
    pub fn msub(&mut self, rd: Gpr, rn: Gpr, rm: Gpr, ra: Gpr) -> Result<(), EncodeError> {
        self.madd(rd, rn, rm, ra, true)
    }
    /// Signed high-half multiply.
    pub fn smulh(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.mul_high(rd, rn, rm, true)
    }
    /// Unsigned high-half multiply.
    pub fn umulh(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.mul_high(rd, rn, rm, false)
    }
    fn mul_high(&mut self, rd: Gpr, rn: Gpr, rm: Gpr, signed: bool) -> Result<(), EncodeError> {
        if rd.width != Width::X64 || rn.width != Width::X64 || rm.width != Width::X64 {
            return Err(EncodeError::WidthMismatch);
        }
        let (d, n, m) = (
            Self::reg(rd, Width::X64, false, true)?,
            Self::reg(rn, Width::X64, false, true)?,
            Self::reg(rm, Width::X64, false, true)?,
        );
        self.emit((if signed { 0x9b40_7c00 } else { 0x9bc0_7c00 }) | (m << 16) | (n << 5) | d);
        Ok(())
    }
    /// SDIV.
    pub fn sdiv(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.divide(rd, rn, rm, true)
    }
    /// UDIV.
    pub fn udiv(&mut self, rd: Gpr, rn: Gpr, rm: Gpr) -> Result<(), EncodeError> {
        self.divide(rd, rn, rm, false)
    }
    fn divide(&mut self, rd: Gpr, rn: Gpr, rm: Gpr, signed: bool) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        if rm.width != w {
            return Err(EncodeError::WidthMismatch);
        }
        let (d, n, m) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
            Self::reg(rm, w, false, true)?,
        );
        let sf = if w == Width::X64 { 1 << 31 } else { 0 };
        self.emit(sf | (if signed { 0x1ac0_0c00 } else { 0x1ac0_0800 }) | (m << 16) | (n << 5) | d);
        Ok(())
    }
    /// CSEL.
    pub fn csel(&mut self, rd: Gpr, rn: Gpr, rm: Gpr, cond: Cond) -> Result<(), EncodeError> {
        self.conditional_select(rd, rn, rm, cond, 0, 0)
    }
    /// CSINV.
    pub fn csinv(&mut self, rd: Gpr, rn: Gpr, rm: Gpr, cond: Cond) -> Result<(), EncodeError> {
        self.conditional_select(rd, rn, rm, cond, 1, 0)
    }
    /// CINC alias.
    pub fn cinc(&mut self, rd: Gpr, rn: Gpr, cond: Cond) -> Result<(), EncodeError> {
        self.conditional_select(rd, rn, rn, cond, 0, 1)
    }
    /// CSET alias.
    pub fn cset(&mut self, rd: Gpr, cond: Cond) -> Result<(), EncodeError> {
        let zr = if rd.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.conditional_select(rd, zr, zr, cond, 0, 2)
    }
    /// CSETM alias.
    pub fn csetm(&mut self, rd: Gpr, cond: Cond) -> Result<(), EncodeError> {
        let zr = if rd.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.conditional_select(rd, zr, zr, cond, 1, 2)
    }
    fn conditional_select(
        &mut self,
        rd: Gpr,
        rn: Gpr,
        rm: Gpr,
        cond: Cond,
        op: u32,
        alias: u8,
    ) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        if rm.width != w {
            return Err(EncodeError::WidthMismatch);
        }
        let (d, n, mut m) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
            Self::reg(rm, w, false, true)?,
        );
        let mut c = cond as u32;
        if alias == 1 {
            m = Self::reg(rm, w, false, true)?;
        }
        if alias != 0 {
            c ^= 1;
        }
        let sf = if w == Width::X64 { 1 << 31 } else { 0 };
        let o2 = alias == 1 || (alias == 2 && op == 0);
        self.emit(
            sf | 0x1a80_0000
                | (m << 16)
                | (c << 12)
                | (op << 30)
                | ((o2 as u32) << 10)
                | (n << 5)
                | d,
        );
        Ok(())
    }

    /// NEG alias (SUB from zero register).
    pub fn neg(&mut self, rd: Gpr, rn: Gpr) -> Result<(), EncodeError> {
        let zr = if rd.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.sub_reg(rd, zr, rn, Shift::Lsl, 0)
    }
    /// NEGS alias.
    pub fn negs(&mut self, rd: Gpr, rn: Gpr) -> Result<(), EncodeError> {
        let zr = if rd.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.subs_reg(rd, zr, rn, Shift::Lsl, 0)
    }
    /// NGC alias (SBC from zero register).
    pub fn ngc(&mut self, rd: Gpr, rn: Gpr) -> Result<(), EncodeError> {
        let zr = if rd.width == Width::X64 {
            Gpr::xzr()
        } else {
            Gpr::wzr()
        };
        self.sbc(rd, zr, rn)
    }
    /// REV16.
    pub fn rev16(&mut self, rd: Gpr, rn: Gpr) -> Result<(), EncodeError> {
        self.reverse(rd, rn, 0x5ac0_0400)
    }
    /// REV32.
    pub fn rev32(&mut self, rd: Gpr, rn: Gpr) -> Result<(), EncodeError> {
        self.reverse(rd, rn, 0x5ac0_0800)
    }
    /// REV64.
    pub fn rev64(&mut self, rd: Gpr, rn: Gpr) -> Result<(), EncodeError> {
        self.reverse(rd, rn, 0xdac0_0c00)
    }
    /// CLS.
    pub fn cls(&mut self, rd: Gpr, rn: Gpr) -> Result<(), EncodeError> {
        self.reverse(rd, rn, 0x5ac0_1400)
    }
    fn reverse(&mut self, rd: Gpr, rn: Gpr, base: u32) -> Result<(), EncodeError> {
        let w = Self::same(rd, rn)?;
        let (d, n) = (
            Self::reg(rd, w, false, true)?,
            Self::reg(rn, w, false, true)?,
        );
        let b = if w == Width::X64 {
            base | 0x8000_0000
        } else {
            base & !0x8000_0000
        };
        self.emit(b | (n << 5) | d);
        Ok(())
    }
    /// NOP.
    pub fn nop(&mut self) {
        self.emit(0xd503_201f)
    }
    /// UDF with 16-bit immediate.
    pub fn udf(&mut self, imm: u16) {
        self.emit(u32::from(imm))
    }
}
