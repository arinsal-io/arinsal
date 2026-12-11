//! Raw direct-fill cursor for a process's young heap.
//!
//! Port of `lists_reverse_onheap` in `erts/emulator/beam/erl_bif_lists.c`, OTP-29.1.1.

use crate::{ProcessHeap, Term};

pub(super) struct ProcessHeapCursor<'a> {
    heap: &'a mut ProcessHeap,
    top: *mut u64,
    end: *mut u64,
    cells: usize,
}

impl<'a> ProcessHeapCursor<'a> {
    pub(super) fn new(heap: &'a mut ProcessHeap, max_cells: usize) -> Option<Self> {
        let words_left = heap.halloc_words_left()?;
        if words_left <= 8 {
            return None;
        }
        let (top, _) = heap.heap_cursor();
        let limit = top.wrapping_add(words_left);
        let budget_end = top.wrapping_add(max_cells.saturating_mul(2));
        let end = budget_end.min(limit.wrapping_sub(2));
        Some(Self {
            heap,
            top,
            end,
            cells: 0,
        })
    }

    #[inline(always)]
    pub(super) fn has_room(&self) -> bool {
        self.top < self.end
    }

    #[inline(always)]
    pub(super) fn push_cons(&mut self, head: Term, tail: Term) -> Option<Term> {
        self.push_cons_with(|| Some((head, tail, ())))
            .map(|(term, ())| term)
    }

    #[inline(always)]
    pub(super) fn push_cons_with<R>(
        &mut self,
        make: impl FnOnce() -> Option<(Term, Term, R)>,
    ) -> Option<(Term, R)> {
        if !self.has_room() {
            return None;
        }
        let (head, tail, value) = make()?;
        let cell = self.top;
        // SAFETY: construction holds a unique mutable borrow and top is below the cursor limit.
        unsafe { cell.write(head.tagged_word()) };
        // SAFETY: the limit leaves at least two words for the cons.
        let cdr = unsafe { cell.add(1) };
        // SAFETY: the cursor exclusively owns the second reserved word.
        unsafe { cdr.write(tail.tagged_word()) };
        let term = Term::from_ptr(cell, 1);
        self.top = self.top.wrapping_add(2);
        self.cells += 1;
        Some((term, value))
    }

    #[inline(always)]
    pub(super) fn finish(self) -> usize {
        self.heap.set_heap_top(self.top);
        self.cells
    }
}
