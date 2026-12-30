//! The external term format as the encoder sees it: distribution flags, tag bytes, the limits
//! that choose between on-heap and off-heap forms, and the option list of `term_to_binary/2`.
//!
//! Port of erts/emulator/beam/dist.h (DFLAG_*, TERM_TO_BINARY_DFLAGS), external.h
//! (VERSION_MAGIC, COMPRESSED, LOCAL_EXT) and external.c (parse_t2b_opts), OTP-29.1.1.

use arinsal_term::raw::{Cons, Tuple2};
use arinsal_term::{Term, atoms};

use crate::encode_error::EncodeError;

// Port of erts/emulator/beam/dist.h (DFLAG_*, TERM_TO_BINARY_DFLAGS), OTP-29.1.1.
pub(super) const DFLAG_NEW_FLOATS: u64 = 0x800;
pub(super) const DFLAG_UTF8_ATOMS: u64 = 0x1_0000;
/// `term_to_binary(Term, [local])` (internal).
pub(super) const DFLAG_LOCAL_EXT: u64 = 0x10 << 32;
/// `DFLAG_ATOM_CACHE`, reused by `term_to_binary(Term, [deterministic])`.
pub(super) const DFLAG_DETERMINISTIC: u64 = 0x02;
/// The flags of `term_to_binary/1` (and the mandatory flags of a dist encode).
pub(super) const TERM_TO_BINARY_DFLAGS: u64 = DFLAG_NEW_FLOATS | DFLAG_UTF8_ATOMS;
pub(super) const DFLAG_ETS_COMPRESSED: u64 = 0x8000;
// Port of erts/emulator/beam/external.h (VERSION_MAGIC, COMPRESSED, LOCAL_EXT), OTP-29.1.1.
pub(super) const VERSION_MAGIC: u8 = 131;
pub(super) const COMPRESSED: u8 = 80;
pub(super) const LOCAL_EXT: u8 = 121;
pub(super) const ATOM_INTERNAL_REF2: u8 = b'I';
pub(super) const ATOM_INTERNAL_REF3: u8 = b'K';
pub(super) const BINARY_INTERNAL_REF: u8 = b'J';
pub(super) const BITSTRING_INTERNAL_REF: u8 = b'L';
pub(super) const MAGIC_REF_INTERNAL_REF: u8 = b'N';
/// `#{}` in the row of a compressed table, which is copied as one block and so holds the map itself
/// (docs/runtime/empty-map-literal.md); erts writes `MAP_EXT` there. As long as `MAP_EXT` with the
/// size 0, so the table takes the memory it takes in erts.
pub(super) const EMPTY_MAP_INTERNAL_REF: u8 = b'O';
pub(super) const BIN_REF_BYTES: usize = 3 * size_of::<u64>();
pub(super) const SUB_BITS_BYTES: usize = 5 * size_of::<u64>();
pub(super) const MAGIC_REF_BYTES: usize = 3 * size_of::<u64>();

/// The flags and the compression level of a `term_to_binary/2` option list.
// Port of erts/emulator/beam/external.c:1480-1560 (parse_t2b_opts), OTP-29.1.1.
pub(super) fn parse_t2b_opts(opts: Term) -> Result<(u64, u8), EncodeError> {
    let mut flags = TERM_TO_BINARY_DFLAGS;
    let mut level = 0;
    let mut deterministic = false;
    let mut local = false;
    let mut tail = opts;
    while tail != Term::NIL {
        let (head, next) = Cons::try_from(tail)
            .map_err(|_| EncodeError::BadArg)?
            .pair();
        tail = next;
        match head.as_atom() {
            Some(atoms::COMPRESSED) => level = 6,
            Some(atoms::DETERMINISTIC) => deterministic = true,
            Some(atoms::LOCAL) => local = true,
            _ => {
                let (name, value) = Tuple2::try_from(head)
                    .map_err(|_| EncodeError::BadArg)?
                    .pair();
                let name = name.as_atom().ok_or(EncodeError::BadArg)?;
                let value = value.as_small().ok_or(EncodeError::BadArg)?;
                match (name, value) {
                    (atoms::COMPRESSED, 0..=9) => level = value as u8,
                    (atoms::MINOR_VERSION, 0) => {
                        flags = TERM_TO_BINARY_DFLAGS & !(DFLAG_NEW_FLOATS | DFLAG_UTF8_ATOMS);
                    }
                    (atoms::MINOR_VERSION, 1) => flags = TERM_TO_BINARY_DFLAGS & !DFLAG_UTF8_ATOMS,
                    (atoms::MINOR_VERSION, 2) => flags = TERM_TO_BINARY_DFLAGS,
                    _ => return Err(EncodeError::BadArg),
                }
            }
        }
    }
    if deterministic && local {
        return Err(EncodeError::BadArg);
    }
    if local {
        flags |= DFLAG_LOCAL_EXT;
    }
    if deterministic {
        flags |= DFLAG_DETERMINISTIC;
    }
    Ok((flags, level))
}

/// The distribution flags of a `term_to_binary/2` option list (`parse_t2b_opts` without the
/// compression level, as `external_size_2` uses it).
// Port of erts/emulator/beam/external.c (external_size_2: parse_t2b_opts), OTP-29.1.1.
pub fn erts_parse_t2b_opts_flags(opts: Term) -> Result<u64, EncodeError> {
    Ok(parse_t2b_opts(opts)?.0)
}

/// `ERL_ONHEAP_BITS_LIMIT` (erl_bits.h).
pub(super) const ERL_ONHEAP_BITS_LIMIT: usize = 64 * 8;
/// `ERL_ONHEAP_BINARY_LIMIT` (erl_bits.h).
pub(super) const ERL_ONHEAP_BINARY_LIMIT: usize = 64;
/// Bytes (bits, in `ENC_BIN_COPY`) copied per yield count.
pub(super) const TERM_TO_BINARY_MEMCPY_FACTOR: i64 = 8;
/// `MAX_SYSIOVEC_IOVLEN` (erl_io_queue.h): the largest `iov_len` of one I/O vector element.
pub(super) const MAX_SYSIOVEC_IOVLEN: usize = 1 << 31;
