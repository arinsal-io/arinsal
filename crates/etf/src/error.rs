//! The ETF decoding error and its constructor for invalid data.

/// An ETF decoding error.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum DecodeError {
    /// First byte is not 131.
    #[error("bad version byte {0}")]
    BadVersion(u8),
    /// Input ended during a term.
    #[error("unexpected end of input at offset {0}")]
    Eof(usize),
    /// Unsupported or invalid tag.
    #[error("unknown tag {tag} at offset {offset}")]
    UnknownTag { tag: u8, offset: usize },
    /// A valid tag contained invalid data.
    #[error("invalid data at offset {offset}: {msg}")]
    Invalid { offset: usize, msg: String },
    /// A full decode found bytes after the term.
    #[error("trailing bytes after term at offset {0}")]
    Trailing(usize),
    /// Invalid zlib stream.
    #[error("zlib: {0}")]
    Zlib(String),
}

#[cold]
#[inline(never)]
pub(super) fn invalid(offset: usize, msg: &str) -> DecodeError {
    DecodeError::Invalid {
        offset,
        msg: msg.into(),
    }
}
