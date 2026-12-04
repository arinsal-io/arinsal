//! Raw words in the compiled match program.
// Port of erts/emulator/beam/erl_db_util.c, OTP-29.1.1.

use super::MatchProg;
use super::dmc::{GuardBif, GuardBifFn};
use arinsal_term::{MagicBin, Term};

// Port of erts/emulator/beam/erl_db_util.c (db_match_compile), OTP-29.1.1.
pub(super) fn make_match_program(header: MatchProg, text: &[u64]) -> MagicBin {
    let word_align = std::mem::align_of::<u64>();
    let bytes = std::mem::size_of_val(text);
    let orig_size = arinsal_term::MAGIC_BIN_DATA_OFFSET + std::mem::size_of::<MatchProg>() + bytes;
    let owner = MagicBin::with_uninit_trailing_and_refn(
        header,
        bytes,
        word_align,
        orig_size,
        arinsal_erts_process::unique::next_ref_words(),
    );
    let address = owner
        .trailing_ptr::<MatchProg>(word_align)
        .expect("match program words");
    // SAFETY: the unpublished binary owns this aligned span of bytes, sized for all the text.
    unsafe {
        address
            .cast::<u64>()
            .copy_from_nonoverlapping(text.as_ptr(), text.len())
    };
    owner
}

/// Read a compiled DMC word while `pc` remains in the live program allocation.
#[inline(always)]
pub(super) fn word_at(pc: *const u64) -> u64 {
    // SAFETY: the DMC compiler emits every operand and inline literal before the program ends.
    unsafe { *pc }
}

/// Read an `Eterm` through db_prog_match's `ep` or `esp` cursor.
#[inline(always)]
pub(super) fn term_at(pointer: *const u64) -> Term {
    // SAFETY: `ep` points into a live object or root slot; `esp` points into PamState's stack.
    term(unsafe { *pointer })
}

// Port of erts/emulator/beam/erl_db_util.c (db_prog_match, matchCall2/3), OTP-29.1.1.
#[inline(always)]
pub(super) fn bif_arg_at(pointer: *const u64) -> Term {
    // SAFETY: the compiler pushes all BIF operands onto the live expression stack. Keep
    // the loads word-sized, as in erts: adjacent operands arrive via separate word stores.
    term(unsafe { pointer.read_volatile() })
}

/// Write one expression-stack term.
#[inline(always)]
pub(super) fn write_term(pointer: *mut u64, value: Term) {
    // SAFETY: `esp` points into the stack region sized by the DMC compiler.
    unsafe { *pointer = value.word() };
}

/// Mutably borrow the top expression-stack term.
#[inline(always)]
pub(super) fn term_mut<'a>(pointer: *mut u64) -> &'a mut Term {
    // SAFETY: `esp - 1` is the live top slot; its unique mutable borrow lasts for this operation.
    unsafe { &mut *pointer.cast::<Term>() }
}

/// Save a `const Eterm*` cursor in db_prog_match's pointer stack.
#[inline(always)]
pub(super) fn write_pointer(pointer: *mut u64, value: *const u64) {
    // SAFETY: `sp` points into the stack region sized by the DMC compiler.
    unsafe { *pointer.cast::<*const u64>() = value };
}

/// Restore a cursor from db_prog_match's pointer stack.
#[inline(always)]
pub(super) fn pointer_at(pointer: *const u64) -> *const u64 {
    // SAFETY: `sp - 1` contains a cursor saved by `write_pointer`.
    unsafe { *pointer.cast::<*const u64>() }
}

/// Borrow `n` consecutive expression-stack terms for a heap builder.
#[inline(always)]
pub(super) fn terms<'a>(pointer: *const u64, n: usize) -> &'a [Term] {
    // SAFETY: the DMC stack analysis reserves each live range before it is emitted.
    unsafe { std::slice::from_raw_parts(pointer.cast::<Term>(), n) }
}

/// Reverse `n` terms at the top of db_prog_match's expression stack.
#[inline(always)]
pub(super) fn reverse_terms(pointer: *mut u64, n: usize) {
    // SAFETY: the DMC stack analysis reserves each live range before it is emitted.
    unsafe { std::slice::from_raw_parts_mut(pointer.cast::<Term>(), n).reverse() };
}

/// Form the boxed term used by `make_boxed(ep)` after `matchMap`.
#[inline(always)]
pub(super) fn boxed_term(pointer: *const u64) -> Term {
    // SAFETY: matchMap sets `ep` to the validated boxed map object.
    unsafe { Term::from_raw_bits(pointer as u64 | 2) }
}

/// Compare an object with the inline literal at `pc` in a compiled DMC program.
#[inline(always)]
pub(super) fn boxed_words_equal(term: Term, pc: *const u64, words: usize) -> bool {
    // SAFETY: the compiler emits the whole object immediately after the match instruction.
    let literal = unsafe { std::slice::from_raw_parts(pc, words) };
    arinsal_term::raw::boxed_object_words_equal(term, literal)
}

/// Interpret a DMC word emitted from a live term in the program heap.
#[inline(always)]
pub(super) fn term(word: u64) -> Term {
    // SAFETY: DMC stores only tagged terms rooted by the MatchProgram heap.
    unsafe { Term::from_raw_bits(word) }
}

/// Resolve the entry for a context-aware match call.
#[inline(always)]
pub(super) fn guard_bif(word: u64) -> &'static GuardBif {
    // SAFETY: DMC writes this operand from a `&'static GuardBif` in GUARD_TAB.
    unsafe { &*(word as *const GuardBif) }
}

// Port of erts/emulator/beam/erl_db_util.c (db_prog_match matchCall2/3), OTP-29.1.1.
#[inline(always)]
pub(super) fn guard_entry(word: u64) -> GuardBifFn {
    // SAFETY: DMC emits a GuardBifFn address as the operand of each matchCall2/3.
    unsafe { std::mem::transmute::<usize, GuardBifFn>(word as usize) }
}
