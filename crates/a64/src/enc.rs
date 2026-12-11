//! Checked AArch64 instruction encodings used by the BeamAsm port.

mod base;
mod branch;
mod load_store;
mod simd;

use std::fmt;

/// Register width for general purpose registers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Width {
    /// 32-bit W register.
    W32,
    /// 64-bit X register.
    X64,
}

/// General-purpose register identity. `SP` and `ZR` remain distinct even though both encode as 31.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GprKind {
    /// Ordinary numbered register.
    General,
    /// Stack pointer (or zero register in instruction positions that interpret 31 as SP).
    Sp,
    /// Zero register (or stack pointer in instruction positions that interpret 31 as ZR).
    Zr,
}

/// A 32-bit or 64-bit AArch64 general-purpose register.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Gpr {
    /// Register width.
    pub width: Width,
    /// Register number, 0 through 30; 31 is reserved for SP/ZR.
    pub number: u8,
    /// Meaning of encoding 31.
    pub kind: GprKind,
}

impl Gpr {
    /// Constructs `Xn`.
    pub const fn x(number: u8) -> Self {
        Self {
            width: Width::X64,
            number,
            kind: GprKind::General,
        }
    }
    /// Constructs `Wn`.
    pub const fn w(number: u8) -> Self {
        Self {
            width: Width::W32,
            number,
            kind: GprKind::General,
        }
    }
    /// Constructs `SP`.
    pub const fn sp() -> Self {
        Self {
            width: Width::X64,
            number: 31,
            kind: GprKind::Sp,
        }
    }
    /// Constructs `WSP`.
    pub const fn wsp() -> Self {
        Self {
            width: Width::W32,
            number: 31,
            kind: GprKind::Sp,
        }
    }
    /// Constructs `XZR`.
    pub const fn xzr() -> Self {
        Self {
            width: Width::X64,
            number: 31,
            kind: GprKind::Zr,
        }
    }
    /// Constructs `WZR`.
    pub const fn wzr() -> Self {
        Self {
            width: Width::W32,
            number: 31,
            kind: GprKind::Zr,
        }
    }
}

/// SIMD/floating-point register Dn or Vn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VecReg(pub u8);

/// AArch64 condition code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Cond {
    /// Equal.
    Eq = 0,
    /// Not equal.
    Ne = 1,
    /// Carry set / unsigned higher or same.
    Cs = 2,
    /// Carry clear / unsigned lower.
    Cc = 3,
    /// Minus.
    Mi = 4,
    /// Plus.
    Pl = 5,
    /// Overflow.
    Vs = 6,
    /// No overflow.
    Vc = 7,
    /// Unsigned higher.
    Hi = 8,
    /// Unsigned lower or same.
    Ls = 9,
    /// Signed greater or equal.
    Ge = 10,
    /// Signed less than.
    Lt = 11,
    /// Signed greater than.
    Gt = 12,
    /// Signed less or equal.
    Le = 13,
    /// Always.
    Al = 14,
}

/// Shift operation used by shifted-register instructions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Shift {
    /// Logical shift left.
    Lsl = 0,
    /// Logical shift right.
    Lsr = 1,
    /// Arithmetic shift right.
    Asr = 2,
    /// Rotate right.
    Ror = 3,
}

/// Extension operation used by extended-register instructions.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum Extend {
    /// Unsigned byte.
    Uxtb = 0,
    /// Unsigned halfword.
    Uxth = 1,
    /// Unsigned word.
    Uxtw = 2,
    /// Unsigned doubleword.
    Uxtx = 3,
    /// Signed byte.
    Sxtb = 4,
    /// Signed halfword.
    Sxth = 5,
    /// Signed word.
    Sxtw = 6,
    /// Signed doubleword.
    Sxtx = 7,
}

/// Encoding validation failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EncodeError {
    /// Register number must be in 0..=31 and register kind/width must match the form.
    InvalidRegister(Gpr),
    /// Operands have incompatible widths.
    WidthMismatch,
    /// Immediate does not fit the selected instruction form.
    ImmediateOutOfRange { value: i64, min: i64, max: i64 },
    /// Immediate is not a logical bitmask encoding.
    UnencodableLogicalImmediate(u64),
    /// Floating-point immediate cannot be represented by the AArch64 imm8 format.
    UnencodableFpImmediate(u64),
    /// Shift amount is outside the permitted range.
    InvalidShift(u8),
    /// Misaligned immediate.
    Misaligned { value: i64, alignment: u8 },
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for EncodeError {}

/// A memory operand for common base-register addressing forms.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Mem {
    /// Base register.
    pub base: Gpr,
    /// Signed byte displacement.
    pub offset: i64,
}

/// Shifted register operand.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Shifted {
    /// Source register.
    pub reg: Gpr,
    /// Shift kind.
    pub shift: Shift,
    /// Shift amount.
    pub amount: u8,
}

/// Extended register operand.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Extended {
    /// Source register.
    pub reg: Gpr,
    /// Extension kind.
    pub extend: Extend,
    /// Left shift, 0 through 4.
    pub amount: u8,
}

/// Instructions emitted so far, in little-endian target word order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Emitter {
    /// Encoded instruction words.
    pub words: Vec<u32>,
}

impl Emitter {
    /// Creates an empty emitter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an emitter with a reserved instruction buffer.
    pub fn with_capacity(words: usize) -> Self {
        Self {
            words: Vec::with_capacity(words),
        }
    }
    /// Returns the current instruction count.
    pub fn len(&self) -> usize {
        self.words.len()
    }
    /// Returns whether no instruction has been emitted.
    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }
    /// Emits raw instruction bits (useful for explicitly specified directives).
    pub fn word(&mut self, word: u32) {
        self.words.push(word);
    }

    fn reg(reg: Gpr, width: Width, allow_sp: bool, allow_zr: bool) -> Result<u32, EncodeError> {
        if reg.number > 31
            || reg.width != width
            || (reg.kind == GprKind::Sp && !allow_sp)
            || (reg.kind == GprKind::Zr && !allow_zr)
            || (reg.number == 31 && reg.kind == GprKind::General)
            || (reg.number < 31 && reg.kind != GprKind::General)
        {
            return Err(EncodeError::InvalidRegister(reg));
        }
        Ok(reg.number as u32)
    }
    fn same(a: Gpr, b: Gpr) -> Result<Width, EncodeError> {
        if a.width == b.width {
            Ok(a.width)
        } else {
            Err(EncodeError::WidthMismatch)
        }
    }
    fn checked_signed(value: i64, bits: u8) -> Result<u32, EncodeError> {
        let min = -(1i64 << (bits - 1));
        let max = (1i64 << (bits - 1)) - 1;
        if value < min || value > max {
            return Err(EncodeError::ImmediateOutOfRange { value, min, max });
        }
        Ok((value as u32) & ((1u32 << bits) - 1))
    }
    fn checked_unsigned(value: u64, bits: u8) -> Result<u32, EncodeError> {
        if value >= (1u64 << bits) {
            return Err(EncodeError::ImmediateOutOfRange {
                value: value as i64,
                min: 0,
                max: ((1i64 << bits) - 1),
            });
        }
        Ok(value as u32)
    }
    fn emit(&mut self, word: u32) {
        self.words.push(word);
    }
    /// Emits a 64-bit data word in little-endian word order.
    pub fn embed_uint64(&mut self, value: u64) {
        self.emit(value as u32);
        self.emit((value >> 32) as u32)
    }
    /// Emits a 32-bit data word.
    pub fn embed_uint32(&mut self, value: u32) {
        self.emit(value)
    }
    /// Emits a resolved label address as a 64-bit data word; label resolution belongs to task 2.
    pub fn embed_label(&mut self, resolved_address: u64) {
        self.embed_uint64(resolved_address)
    }
    /// Pads with NOPs until instruction count is aligned to `words`.
    pub fn align(&mut self, words: usize) -> Result<(), EncodeError> {
        if words == 0 {
            return Err(EncodeError::ImmediateOutOfRange {
                value: 0,
                min: 1,
                max: i64::MAX,
            });
        }
        while !self.words.len().is_multiple_of(words) {
            self.nop()
        }
        Ok(())
    }
}

/// Returns `true` when `value` has an AArch64 logical-immediate bitmask encoding.
pub fn is_logical_immediate(value: u64, bits: u8) -> bool {
    encode_logical_immediate(value, bits).is_some()
}

/// Produces `(N, immr, imms)` for an AArch64 logical-immediate bitmask.
///
/// Constant time: find the smallest replicating element, then read the run of ones and its
/// rotation from the element's leading and trailing bits, as the assembler of the
/// architecture reference does (`DecodeBitMasks` inverted), instead of trying every element
/// size, run length and rotation.
pub fn encode_logical_immediate(value: u64, bits: u8) -> Option<(u32, u32, u32)> {
    if bits != 32 && bits != 64 {
        return None;
    }
    let mask = if bits == 64 {
        u64::MAX
    } else {
        u32::MAX as u64
    };
    let value = value & mask;
    if value == 0 || value == mask {
        return None;
    }
    // Smallest element size whose repetition is the value.
    let mut size = u32::from(bits);
    while size > 2 {
        let half = size / 2;
        let half_mask = (1u64 << half) - 1;
        if (value & half_mask) != ((value >> half) & half_mask) {
            break;
        }
        size = half;
    }
    let element_mask = if size == 64 {
        u64::MAX
    } else {
        (1u64 << size) - 1
    };
    let element = value & element_mask;
    // The element must be a rotated run of ones: a shifted mask, or the complement of one.
    let (rotation_base, ones) = if is_shifted_mask(element) {
        (
            element.trailing_zeros(),
            (element >> element.trailing_zeros()).trailing_ones(),
        )
    } else {
        let inverted = !element & element_mask;
        if !is_shifted_mask(inverted) {
            return None;
        }
        // Ones wrap around the top: the run starts after the zeros.
        let zeros = inverted.count_ones();
        (
            size - (inverted.leading_zeros() - (64 - size)),
            size - zeros,
        )
    };
    let immr = (size - rotation_base) & (size - 1);
    let n_imms = (!(size - 1) << 1) | (ones - 1);
    let n = ((n_imms >> 6) & 1) ^ 1;
    Some((n, immr, n_imms & 0x3f))
}

fn is_shifted_mask(value: u64) -> bool {
    value != 0 && {
        let shifted = value >> value.trailing_zeros();
        shifted & (shifted + 1) == 0
    }
}
#[cfg(test)]
fn replicate(pattern: u64, esize: u8, bits: u8) -> u64 {
    let mut out = 0;
    for i in (0..bits).step_by(esize as usize) {
        out |= (pattern & ((1u64 << esize.min(63)) - 1)) << i
    }
    if esize == 64 { pattern } else { out }
}
#[cfg(test)]
fn rotate_right(value: u64, amount: u8, bits: u8) -> u64 {
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let n = (amount % bits) as u32;
    if n == 0 {
        return value & mask;
    }
    ((value >> n) | (value << (bits as u32 - n))) & mask
}

#[cfg(test)]
mod logical_tests {
    use super::*;
    #[test]
    fn bitmask_examples() {
        assert!(is_logical_immediate(0xff, 64));
        assert!(is_logical_immediate(0xff00_ff00_ff00_ff00, 64));
        assert!(!is_logical_immediate(0, 64));
        assert!(!is_logical_immediate(u64::MAX, 64));
        assert!(!is_logical_immediate(0x1234, 64));
    }
}

#[cfg(test)]
mod logical_reference_tests {
    use super::*;

    fn encode_logical_immediate_reference(value: u64, bits: u8) -> Option<(u32, u32, u32)> {
        if bits != 32 && bits != 64 {
            return None;
        }
        let mask = if bits == 64 {
            u64::MAX
        } else {
            u32::MAX as u64
        };
        let value = value & mask;
        if value == 0 || value == mask {
            return None;
        }
        for esize in [2u8, 4, 8, 16, 32, 64].into_iter().filter(|&s| s <= bits) {
            let emask = if esize == 64 {
                u64::MAX
            } else {
                (1u64 << esize) - 1
            };
            let pattern = value & emask;
            if replicate(pattern, esize, bits) != value {
                continue;
            }
            for ones in 1..esize {
                let run = (1u64 << ones) - 1;
                for r in 0..esize {
                    if rotate_right(run, r, esize) == pattern {
                        let n = if esize == 64 { 1 } else { 0 };
                        let imms = (!(2 * esize as u32 - 1) & 0x3f) | ((ones as u32 - 1) & 0x3f);
                        return Some((n, (r as u32) & 0x3f, imms));
                    }
                }
            }
        }
        None
    }

    #[test]
    fn constant_time_encoder_matches_the_search() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for bits in [32u8, 64] {
            // Every rotated run of every element size.
            for esize in [2u32, 4, 8, 16, 32, 64] {
                if esize > u32::from(bits) {
                    continue;
                }
                for ones in 1..esize {
                    for rotation in 0..esize {
                        let emask = if esize == 64 {
                            u64::MAX
                        } else {
                            (1u64 << esize) - 1
                        };
                        let run = (1u64 << ones) - 1;
                        let element = if rotation == 0 {
                            run
                        } else {
                            ((run >> rotation) | (run << (esize - rotation))) & emask
                        };
                        let mut value = 0u64;
                        let mut at = 0;
                        while at < u32::from(bits) {
                            value |= element << at;
                            at += esize;
                        }
                        assert_eq!(
                            encode_logical_immediate(value, bits),
                            encode_logical_immediate_reference(value, bits),
                            "{value:#x} / {bits}"
                        );
                    }
                }
            }
            for _ in 0..200_000 {
                let value = next() >> (next() % 64);
                assert_eq!(
                    encode_logical_immediate(value, bits),
                    encode_logical_immediate_reference(value, bits),
                    "{value:#x} / {bits}"
                );
            }
        }
    }
}
