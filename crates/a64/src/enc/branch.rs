//! PC-relative addresses and branch encodings from asmjit Assembler::_emit.
//! Port of erts/emulator/asmjit/arm/a64assembler.cpp:1205-1231,2275-2377, OTP-29.1.1.

use super::{Cond, Emitter, EncodeError, Gpr, Width};

impl Emitter {
    /// B immediate, displacement in words from current instruction.
    pub fn b(&mut self, words: i32) -> Result<(), EncodeError> {
        self.branch(words, 0x1400_0000, 26)
    }
    /// BL immediate.
    pub fn bl(&mut self, words: i32) -> Result<(), EncodeError> {
        self.branch(words, 0x9400_0000, 26)
    }
    fn branch(&mut self, words: i32, base: u32, bits: u8) -> Result<(), EncodeError> {
        let imm = Self::checked_signed(words as i64, bits)?;
        self.emit(base | imm);
        Ok(())
    }
    /// Conditional branch immediate.
    pub fn b_cond(&mut self, cond: Cond, words: i32) -> Result<(), EncodeError> {
        let imm = Self::checked_signed(words as i64, 19)?;
        self.emit(0x5400_0000 | (imm << 5) | cond as u32);
        Ok(())
    }
    /// CBZ immediate.
    pub fn cbz(&mut self, rt: Gpr, words: i32) -> Result<(), EncodeError> {
        self.cb(rt, words, false)
    }
    /// CBNZ immediate.
    pub fn cbnz(&mut self, rt: Gpr, words: i32) -> Result<(), EncodeError> {
        self.cb(rt, words, true)
    }
    fn cb(&mut self, rt: Gpr, words: i32, nonzero: bool) -> Result<(), EncodeError> {
        let t = Self::reg(rt, rt.width, false, true)?;
        let imm = Self::checked_signed(words as i64, 19)?;
        let sf = if rt.width == Width::X64 { 1 << 31 } else { 0 };
        self.emit(sf | 0x3400_0000 | ((nonzero as u32) << 24) | (imm << 5) | t);
        Ok(())
    }
    /// TBZ immediate.
    pub fn tbz(&mut self, rt: Gpr, bit: u8, words: i32) -> Result<(), EncodeError> {
        self.tb(rt, bit, words, false)
    }
    /// TBNZ immediate.
    pub fn tbnz(&mut self, rt: Gpr, bit: u8, words: i32) -> Result<(), EncodeError> {
        self.tb(rt, bit, words, true)
    }
    fn tb(&mut self, rt: Gpr, bit: u8, words: i32, nonzero: bool) -> Result<(), EncodeError> {
        let max = if rt.width == Width::X64 { 63 } else { 31 };
        if bit > max {
            return Err(EncodeError::InvalidShift(bit));
        }
        let t = Self::reg(rt, rt.width, false, true)?;
        let imm = Self::checked_signed(words as i64, 14)?;
        self.emit(
            0x3600_0000
                | (((bit as u32 >> 5) & 1) << 31)
                | ((nonzero as u32) << 24)
                | ((bit as u32 & 31) << 19)
                | (imm << 5)
                | t,
        );
        Ok(())
    }
    /// BR register.
    pub fn br(&mut self, rn: Gpr) -> Result<(), EncodeError> {
        self.indirect(rn, 0xd61f_0000)
    }
    /// BLR register.
    pub fn blr(&mut self, rn: Gpr) -> Result<(), EncodeError> {
        self.indirect(rn, 0xd63f_0000)
    }
    /// RET register.
    pub fn ret(&mut self, rn: Gpr) -> Result<(), EncodeError> {
        self.indirect(rn, 0xd65f_0000)
    }
    fn indirect(&mut self, rn: Gpr, base: u32) -> Result<(), EncodeError> {
        let n = Self::reg(rn, Width::X64, false, false)?;
        self.emit(base | (n << 5));
        Ok(())
    }

    /// ADR with signed byte displacement.
    pub fn adr(&mut self, rd: Gpr, byte_off: i32) -> Result<(), EncodeError> {
        if !(-(1 << 20)..(1 << 20)).contains(&byte_off) {
            return Err(EncodeError::ImmediateOutOfRange {
                value: byte_off as i64,
                min: -(1 << 20),
                max: (1 << 20) - 1,
            });
        }
        let d = Self::reg(rd, Width::X64, false, true)?;
        let imm = (byte_off as u32) & 0x1f_ffff;
        self.emit(0x1000_0000 | ((imm & 3) << 29) | (((imm >> 2) & 0x7ffff) << 5) | d);
        Ok(())
    }
    /// ADRP with signed page displacement.
    pub fn adrp(&mut self, rd: Gpr, page_off: i32) -> Result<(), EncodeError> {
        if !(-(1 << 20)..(1 << 20)).contains(&page_off) {
            return Err(EncodeError::ImmediateOutOfRange {
                value: page_off as i64,
                min: -(1 << 20),
                max: (1 << 20) - 1,
            });
        }
        let d = Self::reg(rd, Width::X64, false, true)?;
        let imm = (page_off as u32) & 0x1f_ffff;
        self.emit(0x9000_0000 | ((imm & 3) << 29) | (((imm >> 2) & 0x7ffff) << 5) | d);
        Ok(())
    }
}
