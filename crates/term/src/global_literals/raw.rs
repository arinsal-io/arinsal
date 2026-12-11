//! Port of erts/emulator/beam/erl_global_literals.c, OTP-29.1.1.
use crate::{ARITY, Term, raw::Uninit};
use std::sync::atomic::{AtomicU64, Ordering};

/// Words in `struct global_literal_chunk` before `area.start[]`.
pub(super) const HEADER_WORDS: usize = 4;

#[inline(always)]
fn load(address: usize) -> usize {
    // SAFETY: callers name initialized header fields of an allocated literal chunk. The
    // build holds the global literal lock and crash-dump iteration holds the node stopped.
    unsafe { (address as *const usize).read() }
}

#[inline(always)]
fn store(address: usize, value: usize) {
    // SAFETY: callers write fresh fields before publication or own the chunk under the lock.
    unsafe { (address as *mut usize).write(value) }
}

/// `chunk->next`.
pub(super) fn next(chunk: usize) -> usize {
    load(chunk)
}

/// `chunk->next = next`.
pub(super) fn set_next(chunk: usize, next: usize) {
    store(chunk, next);
}

/// `chunk->chunk_end`.
pub(super) fn chunk_end(chunk: usize) -> usize {
    load(chunk + 8)
}

/// `chunk->chunk_end = end`.
pub(super) fn set_chunk_end(chunk: usize, end: usize) {
    store(chunk + 8, end);
}

/// `chunk->area.off_heap`, owned by the build that holds the global literal lock.
pub(super) fn off_heap(chunk: usize) -> usize {
    load(chunk + 16)
}

/// Set `chunk->area.off_heap` under the lock or before publishing the chunk.
pub(super) fn set_off_heap(chunk: usize, head: usize) {
    store(chunk + 16, head);
}

/// `chunk->area.end`.
pub(super) fn end(chunk: usize) -> usize {
    load(chunk + 24)
}

/// `chunk->area.end = end`.
pub(super) fn set_end(chunk: usize, end: usize) {
    store(chunk + 24, end);
}

/// `chunk->area.start`.
pub(super) fn start(chunk: usize) -> usize {
    chunk + size_of::<u64>() * HEADER_WORDS
}

/// Initialize the two words reserved by `init_empty_tuple`.
pub(super) fn init_empty_tuple(words: Uninit<'_>) -> Term {
    let hp = words.into_ptr(2);
    // SAFETY: the reservation owns both uninitialized words until register publishes them.
    unsafe { hp.write(ARITY) };
    // SAFETY: the reservation includes the padding word after the empty tuple header.
    let padding = unsafe { hp.add(1) };
    // SAFETY: the padding word is still exclusively owned by the reservation.
    unsafe { padding.write(ARITY) };
    Term::from_ptr(hp, 2)
}

/// Read a published `ERTS_GLOBAL_LIT_*` slot whose literal storage lives for the node.
#[inline(always)]
pub(super) fn read(slot: &AtomicU64) -> Term {
    Term(slot.load(Ordering::Relaxed))
}
