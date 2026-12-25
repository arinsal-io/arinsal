//! Where a lookup puts the rows it returns, and what it does when they do not fit
//! (docs/runtime/ets-collect-first.md).
//! Port of erts/emulator/beam/erl_vm.h (HAlloc, HeapWordsLeft) as used by erl_db_hash.c
//! (build_term_list) and erl_db_tree.c (db_get_tree_common), OTP-29.1.1.

use super::StoredTerm;
use crate::process::gc::collects_for_copy;
use arinsal_term::{ProcessHeap, ProcessHeapHandle};

/// The heap of the process that looks up.
pub(crate) struct LookupHeap<'a> {
    pub(in crate::db) heap: ProcessHeapHandle<'a>,
    /// Where a caller that can collect wants the words of rows that do not fit; without it they
    /// go to a heap fragment.
    no_room: Option<&'a mut usize>,
}

impl<'a> LookupHeap<'a> {
    #[inline(always)]
    pub(crate) fn new(heap: ProcessHeapHandle<'a>, no_room: Option<&'a mut usize>) -> Self {
        Self { heap, no_room }
    }

    /// `HAlloc` of the `words` words that a copy of `rows` takes; `None` when the caller has to
    /// collect first, and the lookup then returns the non-value.
    // Port of erts/emulator/beam/erl_vm.h (HAlloc), OTP-29.1.1.
    #[inline(always)]
    pub(in crate::db) fn halloc<'r>(
        &mut self,
        words: usize,
        rows: impl Iterator<Item = &'r StoredTerm>,
    ) -> Option<*mut u64> {
        if self.heap.0.heap_words_left() < words {
            if let Some(no_room) = self.no_room.as_deref_mut()
                && collects_first(self.heap.0, words, rows.map(binary_words).sum(), no_room)
            {
                return None;
            }
            return Some(self.heap.0.heap_fragment_with_extra(words, 0));
        }
        Some(self.heap.0.heap_only_alloc(words).into_words().1)
    }
}

/// Report `words` to a caller that is to collect first. A process that cannot collect now does not.
#[cold]
#[inline(never)]
fn collects_first(heap: &ProcessHeap, words: usize, binaries: u64, no_room: &mut usize) -> bool {
    let collects = collects_for_copy(heap, binaries);
    if collects {
        *no_room = words;
    }
    collects
}

/// The words that the large binaries of a row add to the virtual binary heap of its reader. The
/// binaries of a row that can be reached are never replaced, only the row as a whole.
#[cold]
#[inline(never)]
fn binary_words(row: &StoredTerm) -> u64 {
    let mut words = 0;
    row.for_each_binary(|_, size, _| words += size as u64 / 8);
    words
}
