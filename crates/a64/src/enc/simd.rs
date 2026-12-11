//! Floating-point and SIMD encodings from asmjit Assembler::_emit.
//! Port of erts/emulator/asmjit/arm/a64assembler.cpp:2889-4855, OTP-29.1.1.

use super::{Cond, Emitter, EncodeError, Gpr, VecReg, Width};

impl Emitter {
    /// LDR D register from scaled unsigned byte offset.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:37, OTP-29.1.1.
    pub fn ldr_d_uoff(&mut self, rt: VecReg, rn: Gpr, byte_off: u32) -> Result<(), EncodeError> {
        self.fp_mem(rt, rn, byte_off, false)
    }
    /// STR D register to scaled unsigned byte offset.
    pub fn str_d_uoff(&mut self, rt: VecReg, rn: Gpr, byte_off: u32) -> Result<(), EncodeError> {
        self.fp_mem(rt, rn, byte_off, true)
    }
    /// LDR Q register from a scaled unsigned byte offset.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:878, OTP-29.1.1.
    pub fn ldr_q_uoff(&mut self, rt: VecReg, rn: Gpr, byte_off: u32) -> Result<(), EncodeError> {
        self.q_mem(rt, rn, byte_off, false)
    }
    /// STR Q register to a scaled unsigned byte offset.
    pub fn str_q_uoff(&mut self, rt: VecReg, rn: Gpr, byte_off: u32) -> Result<(), EncodeError> {
        self.q_mem(rt, rn, byte_off, true)
    }
    /// LDUR Q register from a signed, unscaled byte offset.
    pub fn ldur_q(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_unscaled(rt, rn, byte_off, 0x3cc0_0000)
    }
    /// STUR Q register to a signed, unscaled byte offset.
    pub fn stur_q(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_unscaled(rt, rn, byte_off, 0x3c80_0000)
    }
    /// LDR Q register with pre-indexed addressing.
    pub fn ldr_q_pre(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_index(rt, rn, byte_off, 0x3cc0_0c00)
    }
    /// STR Q register with pre-indexed addressing.
    pub fn str_q_pre(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_index(rt, rn, byte_off, 0x3c80_0c00)
    }
    /// LDR Q register with post-indexed addressing.
    pub fn ldr_q_post(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_index(rt, rn, byte_off, 0x3cc0_0400)
    }
    /// STR Q register with post-indexed addressing.
    pub fn str_q_post(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_index(rt, rn, byte_off, 0x3c80_0400)
    }
    /// LDR D register from a signed, unscaled byte offset.
    pub fn ldur_d(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_unscaled(rt, rn, byte_off, 0xfc40_0000)
    }
    /// STR D register to a signed, unscaled byte offset.
    pub fn stur_d(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_unscaled(rt, rn, byte_off, 0xfc00_0000)
    }
    /// LDR D register with pre-indexed addressing.
    pub fn ldr_d_pre(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_index(rt, rn, byte_off, 0xfc40_0c00)
    }
    /// STR D register with pre-indexed addressing.
    pub fn str_d_pre(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_index(rt, rn, byte_off, 0xfc00_0c00)
    }
    /// LDR D register with post-indexed addressing.
    pub fn ldr_d_post(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_index(rt, rn, byte_off, 0xfc40_0400)
    }
    /// STR D register with post-indexed addressing.
    pub fn str_d_post(&mut self, rt: VecReg, rn: Gpr, byte_off: i16) -> Result<(), EncodeError> {
        self.fp_mem_index(rt, rn, byte_off, 0xfc00_0400)
    }
    /// LDR D register from a register offset, optionally scaled by eight.
    pub fn ldr_d_regoff(
        &mut self,
        rt: VecReg,
        rn: Gpr,
        rm: Gpr,
        scaled: bool,
    ) -> Result<(), EncodeError> {
        self.fp_mem_regoff(rt, rn, rm, scaled, false)
    }
    /// STR D register to a register offset, optionally scaled by eight.
    pub fn str_d_regoff(
        &mut self,
        rt: VecReg,
        rn: Gpr,
        rm: Gpr,
        scaled: bool,
    ) -> Result<(), EncodeError> {
        self.fp_mem_regoff(rt, rn, rm, scaled, true)
    }
    /// LDR D register from a PC-relative literal at a signed word displacement.
    pub fn ldr_d_literal(&mut self, rt: VecReg, words: i32) -> Result<(), EncodeError> {
        Self::check_vec(rt)?;
        if !(-(1 << 18)..(1 << 18)).contains(&words) {
            return Err(EncodeError::ImmediateOutOfRange {
                value: words as i64,
                min: -(1 << 18),
                max: (1 << 18) - 1,
            });
        }
        self.emit(0x5c00_0000 | (((words as u32) & 0x7ffff) << 5) | rt.0 as u32);
        Ok(())
    }
    /// LDR D pair from a signed, scaled byte offset.
    pub fn ldp_d(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair(rt, rt2, rn, byte_off, 0x6d40_0000)
    }
    /// STR D pair to a signed, scaled byte offset.
    pub fn stp_d(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair(rt, rt2, rn, byte_off, 0x6d00_0000)
    }
    /// LDP D pair with pre-indexed addressing.
    pub fn ldp_d_pre(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair(rt, rt2, rn, byte_off, 0x6dc0_0000)
    }
    /// STP D pair with pre-indexed addressing.
    pub fn stp_d_pre(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair(rt, rt2, rn, byte_off, 0x6d80_0000)
    }
    /// LDP D pair with post-indexed addressing.
    pub fn ldp_d_post(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair(rt, rt2, rn, byte_off, 0x6cc0_0000)
    }
    /// STP D pair with post-indexed addressing.
    pub fn stp_d_post(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair(rt, rt2, rn, byte_off, 0x6c80_0000 | (1 << 23))
    }
    /// LDP Q pair from a signed, scaled byte offset.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:857, OTP-29.1.1.
    pub fn ldp_q(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair_scaled(rt, rt2, rn, byte_off, 16, 0xad40_0000)
    }
    /// STP Q pair to a signed, scaled byte offset.
    pub fn stp_q(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair_scaled(rt, rt2, rn, byte_off, 16, 0xad00_0000)
    }
    /// LDP Q pair with pre-indexed addressing.
    pub fn ldp_q_pre(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair_scaled(rt, rt2, rn, byte_off, 16, 0xadc0_0000)
    }
    /// STP Q pair with pre-indexed addressing.
    pub fn stp_q_pre(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair_scaled(rt, rt2, rn, byte_off, 16, 0xad80_0000)
    }
    /// LDP Q pair with post-indexed addressing.
    pub fn ldp_q_post(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair_scaled(rt, rt2, rn, byte_off, 16, 0xacc0_0000)
    }
    /// STP Q pair with post-indexed addressing.
    pub fn stp_q_post(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        byte_off: i16,
    ) -> Result<(), EncodeError> {
        self.fp_pair_scaled(rt, rt2, rn, byte_off, 16, 0xac80_0000)
    }
    fn fp_mem(&mut self, rt: VecReg, rn: Gpr, off: u32, store: bool) -> Result<(), EncodeError> {
        if rt.0 > 31 {
            return Err(EncodeError::InvalidShift(rt.0));
        }
        if !off.is_multiple_of(8) || off / 8 > 4095 {
            return Err(EncodeError::ImmediateOutOfRange {
                value: off as i64,
                min: 0,
                max: 32760,
            });
        }
        let n = Self::reg(rn, Width::X64, true, false)?;
        self.emit(
            (if store { 0xfd00_0000 } else { 0xfd40_0000 })
                | ((off / 8) << 10)
                | (n << 5)
                | rt.0 as u32,
        );
        Ok(())
    }
    fn q_mem(&mut self, rt: VecReg, rn: Gpr, off: u32, store: bool) -> Result<(), EncodeError> {
        Self::check_vec(rt)?;
        if !off.is_multiple_of(16) || off / 16 > 4095 {
            return Err(EncodeError::ImmediateOutOfRange {
                value: off as i64,
                min: 0,
                max: 65520,
            });
        }
        let n = Self::reg(rn, Width::X64, true, false)?;
        self.emit(
            (if store { 0x3d80_0000 } else { 0x3dc0_0000 })
                | ((off / 16) << 10)
                | (n << 5)
                | rt.0 as u32,
        );
        Ok(())
    }
    fn fp_mem_unscaled(
        &mut self,
        rt: VecReg,
        rn: Gpr,
        off: i16,
        base: u32,
    ) -> Result<(), EncodeError> {
        Self::check_vec(rt)?;
        Self::check_range(off as i64, -256, 255)?;
        let n = Self::reg(rn, Width::X64, true, false)?;
        self.emit(base | (((off as i32 as u32) & 0x1ff) << 12) | (n << 5) | rt.0 as u32);
        Ok(())
    }
    fn fp_mem_index(
        &mut self,
        rt: VecReg,
        rn: Gpr,
        off: i16,
        base: u32,
    ) -> Result<(), EncodeError> {
        Self::check_vec(rt)?;
        Self::check_range(off as i64, -256, 255)?;
        let n = Self::reg(rn, Width::X64, true, false)?;
        self.emit(base | (((off as i32 as u32) & 0x1ff) << 12) | (n << 5) | rt.0 as u32);
        Ok(())
    }
    fn fp_mem_regoff(
        &mut self,
        rt: VecReg,
        rn: Gpr,
        rm: Gpr,
        scaled: bool,
        store: bool,
    ) -> Result<(), EncodeError> {
        Self::check_vec(rt)?;
        let n = Self::reg(rn, Width::X64, true, false)?;
        let m = Self::reg(rm, Width::X64, false, true)?;
        self.emit(
            (if store { 0xfc20_6800 } else { 0xfc60_6800 })
                | ((m & 31) << 16)
                | ((scaled as u32) << 12)
                | (3 << 13)
                | (n << 5)
                | rt.0 as u32,
        );
        Ok(())
    }
    fn fp_pair(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        off: i16,
        base: u32,
    ) -> Result<(), EncodeError> {
        Self::check_vec(rt)?;
        Self::check_vec(rt2)?;
        Self::check_range(off as i64, -1024, 1008)?;
        if off % 8 != 0 {
            return Err(EncodeError::Misaligned {
                value: off as i64,
                alignment: 8,
            });
        }
        let n = Self::reg(rn, Width::X64, true, false)?;
        let imm7 = ((off / 8) as i32 as u32) & 0x7f;
        self.emit(base | (imm7 << 15) | ((rt2.0 as u32) << 10) | (n << 5) | rt.0 as u32);
        Ok(())
    }
    fn fp_pair_scaled(
        &mut self,
        rt: VecReg,
        rt2: VecReg,
        rn: Gpr,
        off: i16,
        scale: i16,
        base: u32,
    ) -> Result<(), EncodeError> {
        Self::check_vec(rt)?;
        Self::check_vec(rt2)?;
        Self::check_range(off as i64, -1024, 1008)?;
        if off % scale != 0 {
            return Err(EncodeError::Misaligned {
                value: off as i64,
                alignment: scale as u8,
            });
        }
        let n = Self::reg(rn, Width::X64, true, false)?;
        let imm7 = ((off / scale) as i32 as u32) & 0x7f;
        self.emit(base | (imm7 << 15) | ((rt2.0 as u32) << 10) | (n << 5) | rt.0 as u32);
        Ok(())
    }
    fn check_vec(reg: VecReg) -> Result<(), EncodeError> {
        if reg.0 > 31 {
            return Err(EncodeError::InvalidShift(reg.0));
        }
        Ok(())
    }
    fn check_range(value: i64, min: i64, max: i64) -> Result<(), EncodeError> {
        if !(min..=max).contains(&value) {
            return Err(EncodeError::ImmediateOutOfRange { value, min, max });
        }
        Ok(())
    }
    /// FMOV Dd, Dn.
    pub fn fmov_d(&mut self, rd: VecReg, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_rr(rd, rn, 0x1e60_4000)
    }
    /// MOV Dd, Dn, using the AdvSIMD ORR alias emitted by asmjit.
    // Port of erts/emulator/asmjit/arm/a64assembler.cpp:4196–4217, OTP-29.1.1.
    pub fn mov_d(&mut self, rd: VecReg, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_rr(rd, rn, 0x0ea0_1c00 | (u32::from(rn.0) << 16))
    }
    /// FABS Dd, Dn.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:36, OTP-29.1.1.
    pub fn fabs(&mut self, rd: VecReg, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_rr(rd, rn, 0x1e60_c000)
    }
    /// FNEG Dd, Dn.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:229, OTP-29.1.1.
    pub fn fneg(&mut self, rd: VecReg, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_rr(rd, rn, 0x1e61_4000)
    }
    fn fp_rr(&mut self, rd: VecReg, rn: VecReg, base: u32) -> Result<(), EncodeError> {
        if rd.0 > 31 || rn.0 > 31 {
            return Err(EncodeError::InvalidShift(rd.0.max(rn.0)));
        }
        self.emit(base | ((rn.0 as u32) << 5) | rd.0 as u32);
        Ok(())
    }
    /// FCMP Dn, Dm.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:38, OTP-29.1.1.
    pub fn fcmp(&mut self, rn: VecReg, rm: VecReg) -> Result<(), EncodeError> {
        self.fp_cmp(rn, rm, false)
    }
    /// FCMPE Dn, Dm.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2135, OTP-29.1.1.
    pub fn fcmpe(&mut self, rn: VecReg, rm: VecReg) -> Result<(), EncodeError> {
        self.fp_cmp(rn, rm, true)
    }
    fn fp_cmp(&mut self, rn: VecReg, rm: VecReg, signal: bool) -> Result<(), EncodeError> {
        if rn.0 > 31 || rm.0 > 31 {
            return Err(EncodeError::InvalidShift(rn.0.max(rm.0)));
        }
        self.emit(
            0x1e60_2000 | ((rm.0 as u32) << 16) | ((signal as u32) << 4) | ((rn.0 as u32) << 5),
        );
        Ok(())
    }
    /// SCVTF Dd, Xn.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2476, OTP-29.1.1.
    pub fn scvtf_d_x(&mut self, rd: VecReg, rn: Gpr) -> Result<(), EncodeError> {
        let n = Self::reg(rn, Width::X64, false, true)?;
        if rd.0 > 31 {
            return Err(EncodeError::InvalidShift(rd.0));
        }
        self.emit(0x9e62_0000 | (n << 5) | rd.0 as u32);
        Ok(())
    }
    /// FMOV Dd, Xn.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:132, OTP-29.1.1.
    pub fn fmov_d_from_x(&mut self, rd: VecReg, rn: Gpr) -> Result<(), EncodeError> {
        let n = Self::reg(rn, Width::X64, false, true)?;
        if rd.0 > 31 {
            return Err(EncodeError::InvalidShift(rd.0));
        }
        self.emit(0x9e67_0000 | (n << 5) | rd.0 as u32);
        Ok(())
    }
    /// FMOV Xd, Dn.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:137, OTP-29.1.1.
    pub fn fmov_x_from_d(&mut self, rd: Gpr, rn: VecReg) -> Result<(), EncodeError> {
        let d = Self::reg(rd, Width::X64, false, true)?;
        if rn.0 > 31 {
            return Err(EncodeError::InvalidShift(rn.0));
        }
        self.emit(0x9e66_0000 | ((rn.0 as u32) << 5) | d);
        Ok(())
    }
    /// FMOV Dd, #imm8 in the architectural floating-point immediate format.
    pub fn fmov_d_imm8(&mut self, rd: VecReg, imm8: u8) -> Result<(), EncodeError> {
        Self::check_vec(rd)?;
        let encoded_imm = (((imm8 & 0xf8) as u32) << 13) | (((imm8 & 0x07) as u32) << 5);
        self.emit(0x1e60_1000 | encoded_imm | rd.0 as u32);
        Ok(())
    }
    /// FMOV Dd, #value when value is exactly representable by FP imm8.
    pub fn fmov_d_imm(&mut self, rd: VecReg, value: f64) -> Result<(), EncodeError> {
        let bits = value.to_bits();
        for imm8 in 0..=u8::MAX {
            if expand_fp_imm8(imm8) == bits {
                return self.fmov_d_imm8(rd, imm8);
            }
        }
        Err(EncodeError::UnencodableFpImmediate(bits))
    }
    /// FADD Dd, Dn, Dm.
    pub fn fadd(&mut self, rd: VecReg, rn: VecReg, rm: VecReg) -> Result<(), EncodeError> {
        self.fp_bin(rd, rn, rm, 0x1e60_2800)
    }
    /// FSUB Dd, Dn, Dm.
    pub fn fsub(&mut self, rd: VecReg, rn: VecReg, rm: VecReg) -> Result<(), EncodeError> {
        self.fp_bin(rd, rn, rm, 0x1e60_3800)
    }
    /// FMUL Dd, Dn, Dm.
    pub fn fmul(&mut self, rd: VecReg, rn: VecReg, rm: VecReg) -> Result<(), EncodeError> {
        self.fp_bin(rd, rn, rm, 0x1e60_0800)
    }
    /// FDIV Dd, Dn, Dm.
    pub fn fdiv(&mut self, rd: VecReg, rn: VecReg, rm: VecReg) -> Result<(), EncodeError> {
        self.fp_bin(rd, rn, rm, 0x1e60_1800)
    }
    fn fp_bin(&mut self, rd: VecReg, rn: VecReg, rm: VecReg, base: u32) -> Result<(), EncodeError> {
        Self::check_vec(rd)?;
        Self::check_vec(rn)?;
        Self::check_vec(rm)?;
        self.emit(base | ((rm.0 as u32) << 16) | ((rn.0 as u32) << 5) | rd.0 as u32);
        Ok(())
    }
    /// FSQRT Dd, Dn.
    pub fn fsqrt(&mut self, rd: VecReg, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_rr(rd, rn, 0x1e61_c000)
    }
    /// FCVTZS Xd, Dn.
    pub fn fcvtzs_x_from_d(&mut self, rd: Gpr, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_to_gpr(rd, rn, 0x9e78_0000)
    }
    /// FCVTZS Wd, Dn.
    pub fn fcvtzs_w_from_d(&mut self, rd: Gpr, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_to_gpr(rd, rn, 0x1e78_0000)
    }
    /// FCVTMS Xd, Dn (round toward minus infinity).
    pub fn fcvtms_x_from_d(&mut self, rd: Gpr, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_to_gpr(rd, rn, 0x9e70_0000)
    }
    /// FCVTMS Wd, Dn (round toward minus infinity).
    pub fn fcvtms_w_from_d(&mut self, rd: Gpr, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_to_gpr(rd, rn, 0x1e70_0000)
    }
    /// FCVTPS Xd, Dn (round toward plus infinity).
    pub fn fcvtps_x_from_d(&mut self, rd: Gpr, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_to_gpr(rd, rn, 0x9e68_0000)
    }
    /// FCVTPS Wd, Dn (round toward plus infinity).
    pub fn fcvtps_w_from_d(&mut self, rd: Gpr, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_to_gpr(rd, rn, 0x1e68_0000)
    }
    fn fp_to_gpr(&mut self, rd: Gpr, rn: VecReg, base: u32) -> Result<(), EncodeError> {
        let width = if base & 0x8000_0000 != 0 {
            Width::X64
        } else {
            Width::W32
        };
        let d = Self::reg(rd, width, false, true)?;
        Self::check_vec(rn)?;
        self.emit(base | ((rn.0 as u32) << 5) | d);
        Ok(())
    }
    /// FRINTZ Dd, Dn (round toward zero).
    pub fn frintz(&mut self, rd: VecReg, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_rr(rd, rn, 0x1e65_c000)
    }
    /// FRINTM Dd, Dn (round toward minus infinity).
    pub fn frintm(&mut self, rd: VecReg, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_rr(rd, rn, 0x1e65_4000)
    }
    /// FRINTP Dd, Dn (round toward plus infinity).
    pub fn frintp(&mut self, rd: VecReg, rn: VecReg) -> Result<(), EncodeError> {
        self.fp_rr(rd, rn, 0x1e64_c000)
    }
    /// FCCMP Dn, Dm, #nzcv, cond.
    pub fn fccmp(
        &mut self,
        rn: VecReg,
        rm: VecReg,
        nzcv: u8,
        cond: Cond,
    ) -> Result<(), EncodeError> {
        Self::check_vec(rn)?;
        Self::check_vec(rm)?;
        if nzcv > 15 {
            return Err(EncodeError::ImmediateOutOfRange {
                value: nzcv as i64,
                min: 0,
                max: 15,
            });
        }
        self.emit(
            0x1e60_0400
                | ((rm.0 as u32) << 16)
                | ((cond as u32) << 12)
                | ((rn.0 as u32) << 5)
                | nzcv as u32,
        );
        Ok(())
    }
    /// FCSEL Dd, Dn, Dm, cond.
    pub fn fcsel(
        &mut self,
        rd: VecReg,
        rn: VecReg,
        rm: VecReg,
        cond: Cond,
    ) -> Result<(), EncodeError> {
        Self::check_vec(rd)?;
        Self::check_vec(rn)?;
        Self::check_vec(rm)?;
        self.emit(
            0x1e60_0c00
                | ((rm.0 as u32) << 16)
                | ((cond as u32) << 12)
                | ((rn.0 as u32) << 5)
                | rd.0 as u32,
        );
        Ok(())
    }
    /// MOVI Vd.16B, replicated byte immediate.
    pub fn movi_16b(&mut self, rd: VecReg, imm: u8) -> Result<(), EncodeError> {
        self.movi_bytes(rd, imm, true)
    }
    /// MOVI Vd.8B, replicated byte immediate.
    pub fn movi_8b(&mut self, rd: VecReg, imm: u8) -> Result<(), EncodeError> {
        self.movi_bytes(rd, imm, false)
    }
    /// MOVI Dd, #0 or #all-ones.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1137, OTP-29.1.1.
    pub fn movi_d(&mut self, rd: VecReg, value: u64) -> Result<(), EncodeError> {
        self.movi_2d_form(rd, value, false)
    }
    /// MOVI Vd.2D, #0 or #all-ones.
    pub fn movi_2d(&mut self, rd: VecReg, value: u64) -> Result<(), EncodeError> {
        self.movi_2d_form(rd, value, true)
    }
    fn movi_2d_form(&mut self, rd: VecReg, value: u64, q: bool) -> Result<(), EncodeError> {
        if rd.0 > 31 {
            return Err(EncodeError::InvalidShift(rd.0));
        }
        let base = match (q, value) {
            (false, 0) => 0x2f00_e400,
            (true, 0) => 0x6f00_e400,
            (false, u64::MAX) => 0x2f07_e7e0,
            (true, u64::MAX) => 0x6f07_e7e0,
            _ => {
                return Err(EncodeError::ImmediateOutOfRange {
                    value: value as i64,
                    min: 0,
                    max: i64::MAX,
                });
            }
        };
        self.emit(base | rd.0 as u32);
        Ok(())
    }
    fn movi_bytes(&mut self, rd: VecReg, imm: u8, q: bool) -> Result<(), EncodeError> {
        if rd.0 > 31 {
            return Err(EncodeError::InvalidShift(rd.0));
        }
        let qbit = if q { 1 << 30 } else { 0 };
        let encoded = (((imm as u32) & 0xe0) << 11) | (((imm as u32) & 0x1f) << 5);
        self.emit(0x0f00_e400 | qbit | encoded | rd.0 as u32);
        Ok(())
    }
    /// CNT Vd.8B, Vn.8B.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:133, OTP-29.1.1.
    pub fn cnt_8b(&mut self, rd: VecReg, rn: VecReg) -> Result<(), EncodeError> {
        self.simd_unary(rd, rn, 0x0e20_5800)
    }
    /// ADDV Bd, Vn.8B.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:134, OTP-29.1.1.
    pub fn addv_8b(&mut self, rd: VecReg, rn: VecReg) -> Result<(), EncodeError> {
        self.simd_unary(rd, rn, 0x0e31_b800)
    }
    fn simd_unary(&mut self, rd: VecReg, rn: VecReg, base: u32) -> Result<(), EncodeError> {
        if rd.0 > 31 || rn.0 > 31 {
            return Err(EncodeError::InvalidShift(rd.0.max(rn.0)));
        }
        self.emit(base | ((rn.0 as u32) << 5) | rd.0 as u32);
        Ok(())
    }
}

fn expand_fp_imm8(imm8: u8) -> u64 {
    let sign = ((imm8 >> 7) as u64) << 63;
    let encoded_exponent = ((imm8 >> 4) & 0x07) as i32;
    let exponent = ((encoded_exponent ^ 0x04) - 3 + 1023) as u64;
    let fraction = ((imm8 & 0x0f) as u64) << 48;
    sign | (exponent << 52) | fraction
}
