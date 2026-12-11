//! Borrowed typed views over stable heap words.
//! Port of erts/emulator/beam/erl_term.h, OTP-29.1.1.
use crate::Term;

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

impl Term {
    /// Whether this pointer belongs to a loaded module's immutable literal area.
    pub fn is_literal(self) -> bool {
        self.is_pointer() && crate::literal::is_literal_pointer((self.bits() & !7) as *const u64)
    }
}
