//! Borrowed typed views over stable heap words.
//! Port of erts/emulator/beam/erl_term.h and erl_map.h, OTP-29.1.1.
use crate::Term;

/// Boxed float word, borrowed from a live heap.
pub struct FloatRef<'a> {
    pub(crate) word: &'a u64,
}
impl FloatRef<'_> {
    /// Decode the exact IEEE 754 bit pattern.
    #[inline]
    pub fn get(&self) -> f64 {
        f64::from_bits(*self.word)
    }
    /// Raw IEEE 754 bits.
    pub fn bits(&self) -> u64 {
        *self.word
    }
}

/// Boxed bignum digits, least significant digit first.
pub struct BigRef<'a> {
    pub(crate) digits: &'a [u64],
    pub(crate) negative: bool,
}
impl BigRef<'_> {
    /// Magnitude digits in 64-bit little-endian order.
    pub fn digits(&self) -> &[u64] {
        self.digits
    }
    /// Whether the value is negative.
    pub fn is_negative(&self) -> bool {
        self.negative
    }
}

/// Flatmap's key tuple and parallel value array.
pub type FlatMapRef<'h> = crate::raw::MapRef<'h>;
impl Term {
    /// Whether this pointer belongs to a loaded module's immutable literal area.
    pub fn is_literal(self) -> bool {
        self.is_pointer() && crate::literal::is_literal_pointer((self.bits() & !7) as *const u64)
    }
}
