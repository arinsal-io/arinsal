//! Raw words in the compiled match program.

use super::dmc::GuardBif;
use arinsal_term::Term;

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

/// Resolve the static match-spec BIF record stored in a `matchCallN` operand.
#[inline(always)]
pub(super) fn guard_bif(word: u64) -> &'static GuardBif {
    // SAFETY: DMC writes this operand from a `&'static GuardBif` in GUARD_TAB.
    unsafe { &*(word as *const GuardBif) }
}
