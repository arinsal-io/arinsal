//! Debug checks that boxed and list pointers stay inside live allocations.
//!
//! Automatic checks are compiled with the `validate-terms` feature.
//! Validation errors receive their phase label from the caller.

use crate::raw::{Cons, Tuple};
use crate::{ProcessHeap, Term};
use std::sync::Mutex;

#[allow(unsafe_code)]
mod raw;
pub use raw::check_heap_bits_if_active;

struct Range {
    start: usize,
    end: usize,
}

static STABLE: Mutex<Vec<Range>> = Mutex::new(Vec::new());

/// Whether heap reads should check pointer terms.
#[inline(always)]
pub fn active() -> bool {
    cfg!(feature = "validate-terms")
}

/// Record the address and size of a live, stable heap or literal allocation.
/// The allocation owner removes the range before freeing or moving it.
pub fn note_stable_range(start: usize, bytes: usize) {
    if !active() || bytes == 0 {
        return;
    }
    let mut ranges = STABLE.lock().unwrap_or_else(|error| error.into_inner());
    ranges.push(Range {
        start,
        end: start.saturating_add(bytes),
    });
}

/// Remove the live heap or literal range recorded by [`note_stable_range`].
pub fn forget_stable_range(start: usize) {
    if !active() {
        return;
    }
    let mut ranges = STABLE.lock().unwrap_or_else(|error| error.into_inner());
    ranges.retain(|range| range.start != start);
}

fn stable_contains(addr: usize) -> bool {
    if !active() {
        return false;
    }
    let ranges = STABLE.lock().unwrap_or_else(|error| error.into_inner());
    ranges
        .iter()
        .any(|range| addr >= range.start && addr < range.end)
}

fn stable_count() -> usize {
    if !active() {
        return 0;
    }
    STABLE
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .len()
}

fn in_span(start: usize, bytes: usize, addr: usize) -> bool {
    bytes > 0 && addr >= start && addr < start.saturating_add(bytes)
}

fn heap_contains(heap: &ProcessHeap, addr: usize) -> bool {
    let young = heap.capacity_words() * 8;
    if in_span(heap.abi.heap as usize, young, addr) {
        return true;
    }
    let old = heap.old_heap_words() * 8;
    if in_span(heap.abi.old_heap as usize, old, addr) {
        return true;
    }
    heap.heap_frag_areas()
        .any(|(start, used)| in_span(start, used * 8, addr))
}

fn accepted(heap: &ProcessHeap, term: Term) -> bool {
    if !term.is_pointer() {
        return true;
    }
    let addr = usize::try_from(term.0 & !7).unwrap();
    heap_contains(heap, addr) || stable_contains(addr)
}

fn describe(heap: &ProcessHeap) -> String {
    let young = describe_block(
        heap.abi.heap as usize,
        heap.capacity_words(),
        heap.htop_index(),
        heap.stop_index(),
    );
    let old = if heap.abi.old_heap.is_null() {
        "<empty>".to_owned()
    } else {
        let start = heap.abi.old_heap as usize;
        let end = heap.abi.old_hend as usize;
        let used = heap.abi.old_htop as usize;
        format!("{start:#x}..{end:#x} used={start:#x}..{used:#x}")
    };
    let fragments = heap
        .heap_frag_areas()
        .map(|(start, used)| format!("{start:#x}..{:#x}", start + used * 8))
        .collect::<Vec<_>>();
    let fragments = if fragments.is_empty() {
        "<none>".to_owned()
    } else {
        fragments.join(", ")
    };
    format!(
        "young: {young}\n  old: {old}\n  fragments: {fragments}\n  stable_heaps: {}",
        stable_count()
    )
}

fn describe_block(start: usize, words: usize, htop: usize, stop: usize) -> String {
    if words == 0 {
        return "<empty>".to_owned();
    }
    let end = start + words * 8;
    let used = start + htop * 8;
    let stack = start + stop * 8;
    format!("{start:#x}..{end:#x} used={start:#x}..{used:#x} stack={stack:#x}..{end:#x}")
}

fn fail(heap: &ProcessHeap, term: Term, context: &str) -> ! {
    let word = term.0;
    let ranges = describe(heap);
    panic!("term validation failed\n  word: {word:#x}\n  context: {context}\n  {ranges}");
}

/// Check one term load whether or not the checker is active: panics with the word, `context`
/// and the heap's areas when `term` points outside every live allocation.
pub fn check_term(heap: &ProcessHeap, term: Term, context: &str) {
    if accepted(heap, term) {
        return;
    }
    fail(heap, term, context);
}

/// Check one term load. Immediates and an inactive checker return.
#[inline(always)]
pub fn check_if_active(heap: &ProcessHeap, term: Term, context: &str) {
    if !active() || !term.is_pointer() {
        return;
    }
    if accepted_with_saved_messages(heap, term) {
        return;
    }
    fail(heap, term, context);
}

/// Check every pointer reachable through cons cells and tuples of `term` (debug builds with
/// validation active). A message about to be copied must only name live allocations; the
/// first dangling child is reported with the path depth so the step that left it stale can be
/// named. Not an erts function: erts relies on `erts_check_heap` in debug builds.
pub fn check_deep_if_active(heap: &ProcessHeap, term: Term, context: &str) {
    if !active() || !term.is_pointer() {
        return;
    }
    let mut stack = vec![term];
    let mut seen = 0usize;
    while let Some(t) = stack.pop() {
        if !t.is_pointer() {
            continue;
        }
        seen += 1;
        if seen > 4_000_000 {
            return;
        }
        if !accepted_with_saved_messages(heap, t) {
            fail(
                heap,
                t,
                &format!("{context} (deep, after {seen} nodes, root {:#x})", term.0),
            );
        }
        if let Ok(cons) = Cons::try_from(t) {
            let (head, tail) = cons.pair();
            stack.push(head);
            stack.push(tail);
        } else if let Ok(tuple) = Tuple::try_from(t) {
            stack.extend(tuple.elements());
        }
    }
}

/// Check every root the collector just rewrote, including the live stack.
#[inline]
pub fn check_roots_if_active(heap: &ProcessHeap, roots: &[Term], extra: &[Term], context: &str) {
    if !active() {
        return;
    }
    for (index, term) in roots.iter().copied().enumerate() {
        if !accepted_with_saved_messages(heap, term) {
            fail(heap, term, &format!("{context} after GC root[{index}]"));
        }
    }
    for (index, term) in extra.iter().copied().enumerate() {
        if !accepted_with_saved_messages(heap, term) {
            fail(heap, term, &format!("{context} after GC extra[{index}]"));
        }
    }
    for (index, term) in heap.stack_terms().enumerate() {
        if !accepted_with_saved_messages(heap, term) {
            fail(heap, term, &format!("{context} after GC stack[{index}]"));
        }
    }
}

fn accepted_with_saved_messages(heap: &ProcessHeap, term: Term) -> bool {
    accepted(heap, term)
        || heap.for_each_saved_message_fragment(|words| {
            let start = words.as_ptr() as usize;
            (start..start + std::mem::size_of_val(words))
                .contains(&usize::try_from(term.0 & !7).unwrap())
        })
}

/// Verify every root after collection in debug builds with term validation enabled.
#[cfg(debug_assertions)]
pub(crate) fn verify_roots_after_collection(heap: &ProcessHeap, roots: &[Term], extra: &[Term]) {
    if !active() {
        return;
    }
    for (index, term) in roots.iter().copied().enumerate() {
        if !accepted(heap, term) {
            fail(heap, term, &format!("after GC root[{index}]"));
        }
    }
    for (index, term) in extra.iter().copied().enumerate() {
        if !accepted(heap, term) {
            fail(heap, term, &format!("after GC extra[{index}]"));
        }
    }
    for index in 0..heap.stack_words() {
        let Some(term) = heap.stack_get(index) else {
            continue;
        };
        if !accepted(heap, term) {
            fail(heap, term, &format!("after GC stack[{index}]"));
        }
    }
}

#[cfg(debug_assertions)]
pub(crate) fn verify_copied_term_after_collection(
    term: Term,
    young: std::ops::Range<usize>,
    old: std::ops::Range<usize>,
) {
    if active() && term.is_pointer() {
        let address = usize::try_from(term.0 & !7).unwrap();
        assert!(
            young.contains(&address) || old.contains(&address) || stable_contains(address),
            "term validation failed after GC heap field: {:#x}, young {young:#x?}, old {old:#x?}",
            term.0,
        );
    }
}

/// The used areas of a process heap: young `0..htop`, old `0..old_htop` and every fragment.
fn used_areas(heap: &ProcessHeap) -> Vec<(usize, usize, &'static str)> {
    let mut areas = Vec::new();
    if !heap.abi.heap.is_null() {
        areas.push((heap.abi.heap as usize, heap.abi.htop as usize, "young"));
    }
    if !heap.abi.old_heap.is_null() {
        areas.push((
            heap.abi.old_heap as usize,
            heap.abi.old_htop as usize,
            "old",
        ));
    }
    for (start, used) in heap.heap_frag_areas() {
        areas.push((start, start + used * 8, "fragment"));
    }
    areas
}

fn area_of(areas: &[(usize, usize, &'static str)], address: usize) -> Option<&'static str> {
    areas
        .iter()
        .find(|&&(start, end, _)| address >= start && address < end)
        .map(|&(_, _, name)| name)
}
