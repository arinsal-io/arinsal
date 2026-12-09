//! `ERTS_GET_BITSTRING_REF` over raw heap words.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING_REF), OTP-29.1.1.

use super::erl_term::*;
use super::raw;

/// What `ERTS_GET_BITSTRING_REF` yields: `RefFlags`, `Ref`, `Base`, `Offset`, `Size`.
pub(super) struct BitstringRef {
    pub(super) br_flags: u64,
    pub(super) br: Option<usize>,
    pub(super) base: usize,
    pub(super) offset: u64,
    pub(super) size: u64,
}

/// `ERTS_GET_BITSTRING_REF(bin, ...)`: a sub-bitstring's BinRef (when its `orig` still is
/// one) and data, or an on-heap bitstring's data. A sub-bitstring of a writable binary
/// follows the Binary and, once it stopped being writable, stores the base back.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING_REF), OTP-29.1.1.
pub(super) fn erts_get_bitstring_ref(bin: u64) -> BitstringRef {
    let unboxed = (bin - 2) as usize;
    if raw::word(unboxed) == HEADER_SUB_BITS {
        // ErlSubBits: `thing_word`, `base_flags`, `start`, `end`, `orig`.
        let orig = raw::word(unboxed + 4 * W);
        let orig_unboxed = (orig - 2) as usize;
        let br = (raw::word(orig_unboxed) == HEADER_BIN_REF).then_some(orig_unboxed);
        let base_flags = raw::word(unboxed + W);
        let base = if base_flags & ERL_SUB_BITS_FLAG_VOLATILE == 0 {
            (base_flags & !ERL_SUB_BITS_FLAG_MASK) as usize
        } else {
            // "If the source was writable its underlying binary may move at any point".
            let br = br.expect("a writable sub-bitstring refers to a BinRef");
            let binary = raw::word(br + W) as usize;
            let base = binary + BINARY_ORIG_BYTES;
            if raw::word(binary) & BIN_FLAG_WRITABLE == 0 {
                raw::set_word(unboxed + W, base as u64);
            }
            base
        };
        let start = raw::word(unboxed + 2 * W);
        BitstringRef {
            // `_sb->orig & TAG_PTR_MASK__`
            br_flags: orig & 3,
            br,
            base,
            offset: start,
            size: raw::word(unboxed + 3 * W) - start,
        }
    } else {
        // ErlHeapBits: `thing_word`, `size`, `data[]`.
        BitstringRef {
            br_flags: 0,
            br: None,
            base: unboxed + 2 * W,
            offset: 0,
            size: raw::word(unboxed + W),
        }
    }
}
