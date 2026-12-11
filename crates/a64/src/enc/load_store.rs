//! Base load, store, and atomic encodings from asmjit Assembler::_emit.
//! Port of erts/emulator/asmjit/arm/a64assembler.cpp:2459-2887, OTP-29.1.1.

use super::{Emitter, EncodeError, Gpr, Width};

impl Emitter {
    /// LDR unsigned scaled offset (byte offset is scaled by transfer width).
    pub fn ldr_uoff(&mut self, rt: Gpr, rn: Gpr, byte_off: u32) -> Result<(), EncodeError> {
        self.mem_uoff(rt, rn, byte_off, false)
    }
    /// STR unsigned scaled offset.
    pub fn str_uoff(&mut self, rt: Gpr, rn: Gpr, byte_off: u32) -> Result<(), EncodeError> {
        self.mem_uoff(rt, rn, byte_off, true)
    }
    fn mem_uoff(&mut self, rt: Gpr, rn: Gpr, off: u32, store: bool) -> Result<(), EncodeError> {
        let size = match rt.width {
            Width::W32 => 4,
            Width::X64 => 8,
        };
        if !off.is_multiple_of(size) {
            return Err(EncodeError::Misaligned {
                value: off as i64,
                alignment: size as u8,
            });
        }
        let imm = off / size;
        if imm > 4095 {
            return Err(EncodeError::ImmediateOutOfRange {
                value: off as i64,
                min: 0,
                max: (4095 * size) as i64,
            });
        }
        let t = Self::reg(rt, rt.width, false, true)?;
        let n = Self::reg(rn, Width::X64, true, false)?;
        let base = match (rt.width, store) {
            (Width::X64, false) => 0xf940_0000,
            (Width::X64, true) => 0xf900_0000,
            (Width::W32, false) => 0xb940_0000,
            (Width::W32, true) => 0xb900_0000,
        };
        self.emit(base | (imm << 10) | (n << 5) | t);
        Ok(())
    }
    /// LDUR signed unscaled offset.
    pub fn ldur(&mut self, rt: Gpr, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.mem_unscaled(rt, rn, byte_off, false)
    }
    /// STUR signed unscaled offset.
    pub fn stur(&mut self, rt: Gpr, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.mem_unscaled(rt, rn, byte_off, true)
    }
    fn mem_unscaled(&mut self, rt: Gpr, rn: Gpr, off: i16, store: bool) -> Result<(), EncodeError> {
        if !(-256..=255).contains(&off) {
            return Err(EncodeError::ImmediateOutOfRange {
                value: off as i64,
                min: -256,
                max: 255,
            });
        }
        let t = Self::reg(rt, rt.width, false, true)?;
        let n = Self::reg(rn, Width::X64, true, false)?;
        let base = match (rt.width, store) {
            (Width::X64, false) => 0xf840_0000,
            (Width::X64, true) => 0xf800_0000,
            (Width::W32, false) => 0xb840_0000,
            (Width::W32, true) => 0xb800_0000,
        };
        self.emit(base | (((off as u16 as u32) & 0x1ff) << 12) | (n << 5) | t);
        Ok(())
    }
    /// LDR pre-index.
    pub fn ldr_pre(&mut self, rt: Gpr, rn: Gpr, off: i16) -> Result<(), EncodeError> {
        self.mem_index(rt, rn, off, false, true)
    }
    /// STR pre-index.
    pub fn str_pre(&mut self, rt: Gpr, rn: Gpr, off: i16) -> Result<(), EncodeError> {
        self.mem_index(rt, rn, off, true, true)
    }
    /// LDR post-index.
    pub fn ldr_post(&mut self, rt: Gpr, rn: Gpr, off: i16) -> Result<(), EncodeError> {
        self.mem_index(rt, rn, off, false, false)
    }
    /// STR post-index.
    pub fn str_post(&mut self, rt: Gpr, rn: Gpr, off: i16) -> Result<(), EncodeError> {
        self.mem_index(rt, rn, off, true, false)
    }
    fn mem_index(
        &mut self,
        rt: Gpr,
        rn: Gpr,
        off: i16,
        store: bool,
        pre: bool,
    ) -> Result<(), EncodeError> {
        if !(-256..=255).contains(&off) {
            return Err(EncodeError::ImmediateOutOfRange {
                value: off as i64,
                min: -256,
                max: 255,
            });
        }
        let t = Self::reg(rt, rt.width, false, true)?;
        let n = Self::reg(rn, Width::X64, true, false)?;
        let base = match (rt.width, store) {
            (Width::X64, false) => 0xf840_0400,
            (Width::X64, true) => 0xf800_0400,
            (Width::W32, false) => 0xb840_0400,
            (Width::W32, true) => 0xb800_0400,
        };
        self.emit(
            base | (((off as u16 as u32) & 0x1ff) << 12) | ((pre as u32) << 11) | (n << 5) | t,
        );
        Ok(())
    }
    /// LDP signed scaled offset.
    pub fn ldp(&mut self, rt: Gpr, rt2: Gpr, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.pair(rt, rt2, rn, byte_off, 0)
    }
    /// STP signed scaled offset.
    pub fn stp(&mut self, rt: Gpr, rt2: Gpr, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.pair(rt, rt2, rn, byte_off, 1)
    }
    /// LDP pre-index.
    pub fn ldp_pre(
        &mut self,
        rt: Gpr,
        rt2: Gpr,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.pair(rt, rt2, rn, byte_off, 2)
    }
    /// STP pre-index.
    pub fn stp_pre(
        &mut self,
        rt: Gpr,
        rt2: Gpr,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.pair(rt, rt2, rn, byte_off, 3)
    }
    /// LDP post-index.
    pub fn ldp_post(
        &mut self,
        rt: Gpr,
        rt2: Gpr,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.pair(rt, rt2, rn, byte_off, 4)
    }
    /// STP post-index.
    pub fn stp_post(
        &mut self,
        rt: Gpr,
        rt2: Gpr,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.pair(rt, rt2, rn, byte_off, 5)
    }
    fn pair(&mut self, rt: Gpr, rt2: Gpr, rn: Gpr, off: i16, kind: u8) -> Result<(), EncodeError> {
        let w = Self::same(rt, rt2)?;
        if !(-64..=63).contains(&((off as i32) / (if w == Width::X64 { 8 } else { 4 })))
            || off % (if w == Width::X64 { 8 } else { 4 }) != 0
        {
            return Err(EncodeError::ImmediateOutOfRange {
                value: off as i64,
                min: -512,
                max: 504,
            });
        }
        let (t, t2, n) = (
            Self::reg(rt, w, false, true)?,
            Self::reg(rt2, w, false, true)?,
            Self::reg(rn, Width::X64, true, false)?,
        );
        let imm = ((off / (if w == Width::X64 { 8 } else { 4 })) as u32) & 0x7f;
        let base = if w == Width::X64 {
            0xa800_0000
        } else {
            0x2800_0000
        };
        let mode = match kind {
            0 | 1 => 2,
            2 | 3 => 3,
            4 | 5 => 1,
            _ => 0,
        };
        let load = ((kind & 1) == 0) as u32;
        self.emit(base | (mode << 23) | (load << 22) | (imm << 15) | (t2 << 10) | (n << 5) | t);
        Ok(())
    }
    /// Register-offset LDR with optional LSL scale (shift 0, 2, or 3).
    pub fn ldr_regoff(&mut self, rt: Gpr, rn: Gpr, rm: Gpr, shift: u8) -> Result<(), EncodeError> {
        self.mem_regoff(rt, rn, rm, shift, false)
    }
    /// Register-offset STR with optional LSL scale (shift 0, 2, or 3).
    pub fn str_regoff(&mut self, rt: Gpr, rn: Gpr, rm: Gpr, shift: u8) -> Result<(), EncodeError> {
        self.mem_regoff(rt, rn, rm, shift, true)
    }
    fn mem_regoff(
        &mut self,
        rt: Gpr,
        rn: Gpr,
        rm: Gpr,
        shift: u8,
        store: bool,
    ) -> Result<(), EncodeError> {
        if rm.width != Width::X64 {
            return Err(EncodeError::WidthMismatch);
        }
        let size = if rt.width == Width::X64 { 3 } else { 2 };
        if shift != 0 && shift != size {
            return Err(EncodeError::InvalidShift(shift));
        }
        let (t, n, m) = (
            Self::reg(rt, rt.width, false, true)?,
            Self::reg(rn, Width::X64, true, false)?,
            Self::reg(rm, Width::X64, false, true)?,
        );
        let base = if rt.width == Width::X64 {
            0xf860_0800
        } else {
            0xb860_0800
        };
        self.emit(
            base | (3 << 13)
                | ((store as u32) << 22)
                | (m << 16)
                | (((shift != 0) as u32) << 12)
                | (n << 5)
                | t,
        );
        Ok(())
    }
    /// Literal LDR, signed word displacement.
    pub fn ldr_literal(&mut self, rt: Gpr, words: i32) -> Result<(), EncodeError> {
        let imm = Self::checked_signed(words as i64, 19)?;
        let t = Self::reg(rt, rt.width, false, true)?;
        let base = if rt.width == Width::X64 {
            0x5800_0000
        } else {
            0x1800_0000
        };
        self.emit(base | (imm << 5) | t);
        Ok(())
    }
    /// LDRB unsigned byte offset.
    pub fn ldrb_uoff(&mut self, rt: Gpr, rn: Gpr, byte_off: u16) -> Result<(), EncodeError> {
        self.small_mem(rt, rn, byte_off as i16, 0, false, 0)
    }
    /// STRB unsigned byte offset.
    pub fn strb_uoff(&mut self, rt: Gpr, rn: Gpr, byte_off: u16) -> Result<(), EncodeError> {
        self.small_mem(rt, rn, byte_off as i16, 0, true, 0)
    }
    /// STRB post-index.
    pub fn strb_post(&mut self, rt: Gpr, rn: Gpr, off: i16) -> Result<(), EncodeError> {
        self.small_mem(rt, rn, off, 0, true, 2)
    }
    /// LDRH unsigned halfword offset.
    pub fn ldrh_uoff(&mut self, rt: Gpr, rn: Gpr, byte_off: u16) -> Result<(), EncodeError> {
        self.small_mem(rt, rn, byte_off as i16, 1, false, 0)
    }
    /// STRH unsigned halfword offset.
    pub fn strh_uoff(&mut self, rt: Gpr, rn: Gpr, byte_off: u16) -> Result<(), EncodeError> {
        self.small_mem(rt, rn, byte_off as i16, 1, true, 0)
    }
    /// STRH post-index.
    pub fn strh_post(&mut self, rt: Gpr, rn: Gpr, off: i16) -> Result<(), EncodeError> {
        self.small_mem(rt, rn, off, 1, true, 2)
    }
    /// LDURB signed unscaled byte offset.
    pub fn ldurb(&mut self, rt: Gpr, rn: Gpr, off: i16) -> Result<(), EncodeError> {
        self.small_mem(rt, rn, off, 0, false, 1)
    }
    /// STURB signed unscaled byte offset.
    pub fn sturb(&mut self, rt: Gpr, rn: Gpr, off: i16) -> Result<(), EncodeError> {
        self.small_mem(rt, rn, off, 0, true, 1)
    }
    /// LDURH signed unscaled halfword offset.
    pub fn ldurh(&mut self, rt: Gpr, rn: Gpr, off: i16) -> Result<(), EncodeError> {
        self.small_mem(rt, rn, off, 1, false, 1)
    }
    /// STURH signed unscaled halfword offset.
    pub fn sturh(&mut self, rt: Gpr, rn: Gpr, off: i16) -> Result<(), EncodeError> {
        self.small_mem(rt, rn, off, 1, true, 1)
    }
    fn small_mem(
        &mut self,
        rt: Gpr,
        rn: Gpr,
        off: i16,
        size: u8,
        store: bool,
        mode: u8,
    ) -> Result<(), EncodeError> {
        let scale = 1i16 << size;
        let unscaled = mode != 0;
        if unscaled && !(-256..=255).contains(&off) {
            return Err(EncodeError::ImmediateOutOfRange {
                value: off as i64,
                min: -256,
                max: 255,
            });
        }
        if !unscaled && (off < 0 || off % scale != 0 || off as u32 / scale as u32 > 4095) {
            return Err(EncodeError::ImmediateOutOfRange {
                value: off as i64,
                min: 0,
                max: (4095 * scale) as i64,
            });
        }
        let t = Self::reg(rt, rt.width, false, true)?;
        let n = Self::reg(rn, Width::X64, true, false)?;
        let base = match (size, unscaled, store) {
            (0, false, false) => 0x3940_0000,
            (0, false, true) => 0x3900_0000,
            (1, false, false) => 0x7940_0000,
            (1, false, true) => 0x7900_0000,
            (0, true, false) => 0x3840_0000,
            (0, true, true) => 0x3800_0000,
            (1, true, false) => 0x7840_0000,
            _ => 0x7800_0000,
        };
        let imm = if unscaled {
            ((off as u16 as u32) & 0x1ff) << 12
        } else {
            (off as u32 / scale as u32) << 10
        };
        self.emit(base | imm | (u32::from(mode == 2) << 10) | (n << 5) | t);
        Ok(())
    }
    /// LDAXR acquire exclusive load.
    pub fn ldaxr(&mut self, rt: Gpr, rn: Gpr) -> Result<(), EncodeError> {
        let t = Self::reg(rt, rt.width, false, true)?;
        let n = Self::reg(rn, Width::X64, true, false)?;
        self.emit(
            (if rt.width == Width::X64 {
                0xc85f_fc00
            } else {
                0x885f_fc00
            }) | (n << 5)
                | t,
        );
        Ok(())
    }
    /// STLXR release exclusive store.
    pub fn stlxr(&mut self, status: Gpr, rt: Gpr, rn: Gpr) -> Result<(), EncodeError> {
        if status.width != Width::W32 {
            return Err(EncodeError::WidthMismatch);
        }
        let (s, t, n) = (
            Self::reg(status, Width::W32, false, true)?,
            Self::reg(rt, rt.width, false, true)?,
            Self::reg(rn, Width::X64, true, false)?,
        );
        self.emit(
            (if rt.width == Width::X64 {
                0xc800_fc00
            } else {
                0x8800_fc00
            }) | (s << 16)
                | (n << 5)
                | t,
        );
        Ok(())
    }
    /// LDADDAL atomic add with acquire/release ordering.
    pub fn ldaddal(&mut self, add: Gpr, result: Gpr, rn: Gpr) -> Result<(), EncodeError> {
        let w = Self::same(add, result)?;
        let (a, t, n) = (
            Self::reg(add, w, false, true)?,
            Self::reg(result, w, false, true)?,
            Self::reg(rn, Width::X64, true, false)?,
        );
        self.emit(
            (if w == Width::X64 {
                0xf8e0_0000
            } else {
                0xb8e0_0000
            }) | (a << 16)
                | (n << 5)
                | t,
        );
        Ok(())
    }
}
