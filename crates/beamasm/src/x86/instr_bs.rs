//! Port of erts/emulator/beam/jit/x86/instr_bs.cpp, OTP-29.1.1: the bit syntax matching
//! instructions (`i_bs_start_match3`, `i_bs_match`, `i_bs_match_test_heap`, `bs_get_*`,
//! `i_bs_get_*`, `i_bs_skip_*`, `bs_set_position`, ...), `bs_init_writable`, and the global
//! fragments `bs_size_check_shared`, `bs_get_tail_shared`, `bs_get_utf8_shared`,
//! `bs_get_utf8_short_shared`, `bs_create_bin_error_shared`, `get_sint64_shared`,
//! `construct_utf8_shared` and `store_unaligned`. Every `emit_*` is one erts
//! `BeamModuleAssembler::emit_*` or
//! `BeamGlobalAssembler::emit_*`; segment planning is the arch-neutral port of
//! jit/beam_jit_bs.cpp in `common::bs`.

mod create_bin;
mod get_segments;
mod get_unicode;
mod match_context;
mod match_segments;
mod shared_construct;
mod shared_match;

use super::beam_asm;
use crate::common::args::{ArgLabel, ArgVal};
use crate::common::bs::{ERL_SUB_BITS_SIZE, heap_bits_size};
use crate::x86::beam_asm::emit_boxed_val;
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::BeamModuleAssembler;
use arinsal_term::{Atom, Term};
use arinsal_x64::buf::Label;
use arinsal_x64::enc::{Gp, Mem};

// erl_term.h, erl_bits.h, big.h (64-bit, OTP-29.1.1).
const TAG_IMMED1_SIZE: i64 = 4;
const TAG_IMMED1_MASK: i64 = 0x0f;
const TAG_IMMED1_SMALL: i64 = 0x0f;
/// `TAG_PTR_MASK__` (erl_term.h, `ARCH_64`).
pub(super) const TAG_PTR_MASK: i64 = 0x7;
const TAG_HEADER_HEAP_BITS: u64 = 0x20;
pub(super) const BITSTRING_TAG_MASK: i64 = 0x3b;
const POS_BIG_SUBTAG: i64 = 0x08;
const NEG_BIG_SUBTAG: i64 = 0x0c;
const HEADER_ARITY_OFFS: u32 = 6;
/// `ERL_SUB_BITS_FLAG_MASK` and `ERL_SUB_BITS_FLAGS_MATCH_CONTEXT` (erl_bits.h).
pub(super) const ERL_SUB_BITS_FLAG_MASK: i64 = 3;
pub(super) const ERL_SUB_BITS_FLAGS_MATCH_CONTEXT: i64 = 1;
/// `HEADER_SUB_BITS`: `_make_header(ERL_SUB_BITS_SIZE - 1, _TAG_HEADER_SUB_BITS)`.
pub(super) const HEADER_SUB_BITS: i64 =
    (((ERL_SUB_BITS_SIZE - 1) << HEADER_ARITY_OFFS) | 0x24) as i64;
/// `BSF_LITTLE`, `BSF_SIGNED`, `BSF_NATIVE` (erl_bits.h).
pub(super) const BSF_LITTLE: u64 = 2;
pub(super) const BSF_SIGNED: u64 = 4;
pub(super) const BSF_NATIVE: u64 = 16;

/// `ArgAtom(atom)`.
fn atom_arg(atom: Atom) -> ArgVal {
    ArgVal::immed(Term::atom(atom).word())
}

/// `offsetof(ErlSubBits, field)` (erl_bits.h): `thing_word`, `base_flags`, `start`, `end`,
/// `orig`, one word each.
pub(super) const SUB_BITS_BASE_FLAGS: i32 = 8;
pub(super) const SUB_BITS_START: i32 = 16;
pub(super) const SUB_BITS_END: i32 = 24;
pub(super) const SUB_BITS_ORIG: i32 = 32;

const fn make_small(value: u64) -> i64 {
    ((value << TAG_IMMED1_SIZE) | TAG_IMMED1_SMALL as u64) as i64
}

/// `_make_header(sz, tag)`.
const fn make_header(size: u64, tag: u64) -> u64 {
    (size << HEADER_ARITY_OFFS) | tag
}

/// `header_heap_bits(num_bits)` (erl_bits.h).
pub(super) fn header_heap_bits(bits: u64) -> i64 {
    make_header(heap_bits_size(bits) - 1, TAG_HEADER_HEAP_BITS) as i64
}

/// `x86::qword_ptr(0, index, shift)`: an index-only address.
const fn index_ptr(index: Gp, shift: u8) -> Mem {
    Mem {
        base: None,
        index: Some(index),
        shift,
        disp: 0,
        size: 8,
    }
}

pub(super) fn boxed(src: Gp, offset: i32) -> Mem {
    emit_boxed_val(src, offset, 8)
}

impl BeamModuleAssembler {
    fn beam_label(&self, label: ArgLabel) -> Label {
        self.resolve_beam_label(label)
    }

    /// `safe_fragment_call(ga->get_<label>())`.
    fn safe_fragment_call_ga(&mut self, label: GlobalLabels) {
        let fragment = self.ga_get(label);
        self.safe_fragment_call(fragment);
    }
}

#[cfg(test)]
mod tests;
