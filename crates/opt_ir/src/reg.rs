//! BEAM registers as the analyses see them: X registers `0..64`, Y registers `64..128`, and sets
//! of them in one word.
// Register model of lib/compiler/src/beam_validator.erl (x and y registers, `trim` renumbers
// the y registers), OTP-29.1.1.

/// A register: X `n` is `n`, Y `n` is `Y0 + n`. A function that names a register beyond (or has
/// a larger frame or arity) is not built.
pub type Reg = u16;
/// The number of X (and of Y) registers modelled.
pub const REGS: u64 = 64;
/// Y register 0.
pub const Y0: Reg = REGS as Reg;
const X_MASK: u128 = u64::MAX as u128;

/// A set of registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Regs(pub u128);

impl Regs {
    /// No register.
    pub const EMPTY: Regs = Regs(0);

    /// Whether `r` is in the set.
    #[inline]
    pub fn has(&self, r: Reg) -> bool {
        self.0 & (1 << r) != 0
    }
    /// Adds `r`.
    #[inline]
    pub fn add(&mut self, r: Reg) {
        self.0 |= 1 << r;
    }
    /// Removes `r`.
    #[inline]
    pub fn remove(&mut self, r: Reg) {
        self.0 &= !(1 << r);
    }
    /// Adds every register of `other`.
    #[inline]
    pub fn union(&mut self, other: &Regs) {
        self.0 |= other.0;
    }
    /// Removes every X register.
    #[inline]
    pub fn clear_x(&mut self) {
        self.0 &= !X_MASK;
    }
    /// Removes every Y register.
    #[inline]
    pub fn clear_y(&mut self) {
        self.0 &= X_MASK;
    }
    /// The Y registers of the set, as a bit mask of their numbers.
    #[inline]
    pub fn y_bits(self) -> u64 {
        (self.0 >> Y0) as u64
    }
    /// The set with the Y registers renumbered for a `trim` of `k` slots: Y `r` after the trim
    /// is Y `r + k` before it.
    #[inline]
    pub fn untrim(self, k: u16) -> Regs {
        let y = self.y_bits().checked_shl(u32::from(k)).unwrap_or(0);
        Regs((self.0 & X_MASK) | (u128::from(y) << Y0))
    }
    /// The registers of the set, in increasing order.
    pub fn iter(self) -> impl Iterator<Item = Reg> {
        let mut bits = self.0;
        std::iter::from_fn(move || {
            (bits != 0).then(|| {
                let r = bits.trailing_zeros() as Reg;
                bits &= bits - 1;
                r
            })
        })
    }
}
