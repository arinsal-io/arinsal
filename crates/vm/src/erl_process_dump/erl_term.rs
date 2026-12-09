//! The tag, header and map constants of `erl_term.h` and `erl.h` that the deep process dump reads
//! raw heap words with.
// Port of erts/emulator/beam/erl_term.h (tags, headers, `is_immed`, `is_list`, `is_boxed`) and
// erts/emulator/beam/erl_map.h (`MAP_HEADER_TYPE`), OTP-29.1.1.

/// `_make_header(0, _TAG_HEADER_FLOAT)`: the mark `heap_dump` leaves on a visited object.
pub(super) const OUR_NIL: u64 = 0x18;
/// `_TAG_HEADER_MASK`.
pub(super) const TAG_HEADER_MASK: u64 = 0x3f;
/// `_HEADER_SUBTAG_MASK`.
pub(super) const HEADER_SUBTAG_MASK: u64 = 0x3c;
/// `_HEADER_ARITY_OFFS`.
pub(super) const HEADER_ARITY_OFFS: u32 = 6;
/// `HEADER_FLONUM`.
pub(super) const HEADER_FLONUM: u64 = (1 << HEADER_ARITY_OFFS) | 0x18;
/// `_TAG_HEADER_POS_BIG`, compared under `_TAG_HEADER_MASK - _BIG_SIGN_BIT`.
pub(super) const TAG_HEADER_POS_BIG: u64 = 0x08;
pub(super) const BIG_SIGN_BIT: u64 = 0x04;
/// `_TAG_HEADER_HEAP_BITS`, compared under `_BITSTRING_TAG_MASK`.
pub(super) const TAG_HEADER_HEAP_BITS: u64 = 0x20;
pub(super) const BITSTRING_TAG_MASK: u64 = TAG_HEADER_MASK & !0x4;
/// `HEADER_SUB_BITS`.
pub(super) const HEADER_SUB_BITS: u64 = (4 << HEADER_ARITY_OFFS) | 0x24;
/// `HEADER_BIN_REF`.
pub(super) const HEADER_BIN_REF: u64 = (2 << HEADER_ARITY_OFFS) | 0x28;
/// `FUN_SUBTAG`.
pub(super) const FUN_SUBTAG: u64 = 0x14;
/// `MAP_SUBTAG`.
pub(super) const MAP_SUBTAG: u64 = 0x2c;
/// `_TAG_HEADER_EXTERNAL_PID`.
pub(super) const TAG_HEADER_EXTERNAL_PID: u64 = 0x30;
/// `_TAG_HEADER_EXTERNAL_PORT`.
pub(super) const TAG_HEADER_EXTERNAL_PORT: u64 = 0x34;
/// `ERL_SUB_BITS_FLAG_VOLATILE`.
pub(super) const ERL_SUB_BITS_FLAG_VOLATILE: u64 = 1 << 1;
/// `ERL_SUB_BITS_FLAG_MASK`.
pub(super) const ERL_SUB_BITS_FLAG_MASK: u64 = 3;
/// `BIN_FLAG_WRITABLE`.
pub(super) const BIN_FLAG_WRITABLE: u64 = 1 << 2;
/// `offsetof(Binary, orig_bytes)`: `flags`, `apparent_size`, `refc`, `orig_size`.
pub(super) const BINARY_ORIG_BYTES: usize = 32;
/// `offsetof(Binary, orig_size)`.
pub(super) const BINARY_ORIG_SIZE: usize = 24;
/// `FUN_HEADER_ENV_SIZE_OFFS`.
pub(super) const FUN_HEADER_ENV_SIZE_OFFS: u32 = HEADER_ARITY_OFFS + 2 + 8;
/// `MAP_HEADER_TAG_HAMT_NODE_BITMAP`.
pub(super) const MAP_HEADER_TAG_HAMT_NODE_BITMAP: u64 = 0x1;
/// `MAP_HEADER_TAG_HAMT_HEAD_ARRAY`.
pub(super) const MAP_HEADER_TAG_HAMT_HEAD_ARRAY: u64 = 0x2;
/// `MAP_HEADER_TAG_HAMT_HEAD_BITMAP`.
pub(super) const MAP_HEADER_TAG_HAMT_HEAD_BITMAP: u64 = 0x3;
/// `VERSION_MAGIC`.
pub(super) const VERSION_MAGIC: u8 = 131;
/// `sizeof(Eterm)`.
pub(super) const W: usize = std::mem::size_of::<u64>();
/// `make_small(0)`.
pub(super) const SMALL_ZERO: u64 = arinsal_term::Term::make_small(0).word();

pub(super) const fn is_immed(x: u64) -> bool {
    x & 3 == 3
}

pub(super) const fn is_list(x: u64) -> bool {
    x & 3 == 1
}

pub(super) const fn is_boxed(x: u64) -> bool {
    x & 3 == 2
}

/// `MAP_HEADER_TYPE(hdr)`.
pub(super) const fn map_header_type(hdr: u64) -> u64 {
    (hdr >> HEADER_ARITY_OFFS) & 0x3
}

/// `hashmap_bitcount(MAP_HEADER_VAL(hdr))`.
pub(super) const fn map_header_bitcount(hdr: u64) -> usize {
    ((hdr >> (HEADER_ARITY_OFFS + 2 + 8)) & 0xffff).count_ones() as usize
}

/// `is_flatmap_header(hdr)`: `_HEADER_MAP_SUBTAG_MASK` covers the subtag and the map type.
pub(super) const fn is_flatmap_header(hdr: u64) -> bool {
    hdr & 0xff == MAP_SUBTAG
}

/// `header_arity(hdr)`: a map's `MAP_HEADER_ARITY`, a fun's `ERL_FUN_SIZE - 1`.
pub(super) const fn header_arity(hdr: u64) -> usize {
    if hdr & TAG_HEADER_MASK == MAP_SUBTAG {
        ((hdr >> (HEADER_ARITY_OFFS + 2)) & 0xff) as usize
    } else if hdr & HEADER_SUBTAG_MASK == FUN_SUBTAG {
        1
    } else {
        (hdr >> HEADER_ARITY_OFFS) as usize
    }
}
