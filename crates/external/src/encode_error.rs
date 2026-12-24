//! Why an encode failed: the two reasons erts raises, `BADARG` and `SYSTEM_LIMIT`.

/// Why an encode failed: `BADARG` or `SYSTEM_LIMIT`, the only reasons erts raises.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EncodeError {
    /// `BADARG`.
    BadArg,
    /// `SYSTEM_LIMIT`.
    SystemLimit,
}
