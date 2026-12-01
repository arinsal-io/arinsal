//! Debug checks that boxed and list pointers stay inside live allocations.
//!
//! Release builds omit every call unless the `validate-terms` feature is on.
//! Debug builds consult `ARINSAL_VALIDATE=1` once and otherwise return
//! immediately. Validation errors receive their phase label from the caller.

use crate::{ProcessHeap, Term};
use std::sync::Mutex;
#[cfg(debug_assertions)]
use std::sync::OnceLock;

struct Range {
    start: usize,
    end: usize,
}

static STABLE: Mutex<Vec<Range>> = Mutex::new(Vec::new());

/// Whether heap reads should check pointer terms.
#[inline(always)]
pub fn active() -> bool {
    #[cfg(feature = "validate-terms")]
    {
        true
    }
    #[cfg(all(debug_assertions, not(feature = "validate-terms")))]
    {
        debug_flag()
    }
    #[cfg(not(any(feature = "validate-terms", debug_assertions)))]
    {
        false
    }
}

#[cfg(all(debug_assertions, not(feature = "validate-terms")))]
fn debug_flag() -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    static FLAG: AtomicU8 = AtomicU8::new(0);
    match FLAG.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let enabled = std::env::var_os("ARINSAL_VALIDATE").is_some_and(|value| value == "1");
            FLAG.store(if enabled { 1 } else { 2 }, Ordering::Relaxed);
            enabled
        }
    }
}

#[cfg(debug_assertions)]
fn tracking() -> bool {
    cfg!(test) || active() || gc_verify_active()
}

#[cfg(debug_assertions)]
fn gc_verify_active() -> bool {
    static VERIFY: OnceLock<bool> = OnceLock::new();
    *VERIFY.get_or_init(|| {
        std::env::var_os("ARINSAL_GC_VERIFY").as_deref() == Some(std::ffi::OsStr::new("1"))
    })
}

#[cfg(not(debug_assertions))]
fn tracking() -> bool {
    cfg!(test) || active()
}

/// Record a live `VecHeap` chunk. Literal areas, persistent terms, and the
/// process dictionary are all `VecHeap`s; module literals are private, so the
/// checker recognizes them by this table instead of a back-pointer.
#[cfg(any(feature = "validate-terms", debug_assertions, test))]
pub(crate) fn note_stable_range(start: usize, bytes: usize) {
    if !tracking() || bytes == 0 {
        return;
    }
    let mut ranges = STABLE.lock().unwrap_or_else(|error| error.into_inner());
    ranges.push(Range {
        start,
        end: start.saturating_add(bytes),
    });
}

/// Drop a chunk previously passed to [`note_stable_range`].
#[cfg(any(feature = "validate-terms", debug_assertions, test))]
pub(crate) fn forget_stable_range(start: usize) {
    if !tracking() {
        return;
    }
    let mut ranges = STABLE.lock().unwrap_or_else(|error| error.into_inner());
    ranges.retain(|range| range.start != start);
}

fn stable_contains(addr: usize) -> bool {
    if !tracking() {
        return false;
    }
    let ranges = STABLE.lock().unwrap_or_else(|error| error.into_inner());
    ranges
        .iter()
        .any(|range| addr >= range.start && addr < range.end)
}

fn stable_count() -> usize {
    if !tracking() {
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
    let addr = (term.0 & !7) as usize;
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

#[cfg(test)]
pub(crate) fn check_term(heap: &ProcessHeap, term: Term, context: &str) {
    if accepted(heap, term) {
        return;
    }
    fail(heap, term, context);
}

/// Check one term load. Immediates and an inactive checker return.
#[inline(always)]
pub fn check_if_active(
    heap: &ProcessHeap,
    messages: &dyn crate::GcMessageQueue,
    term: Term,
    context: &str,
) {
    if !active() || !term.is_pointer() {
        return;
    }
    if accepted_with_saved_messages(heap, messages, term) {
        return;
    }
    fail(heap, term, context);
}

/// Check every pointer reachable through cons cells and tuples of `term` (debug builds with
/// validation active). A message about to be copied must only name live allocations; the
/// first dangling child is reported with the path depth so the step that left it stale can be
/// named. Not an erts function: erts relies on `erts_check_heap` in debug builds.
pub fn check_deep_if_active(
    heap: &ProcessHeap,
    messages: &dyn crate::GcMessageQueue,
    term: Term,
    context: &str,
) {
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
        if !accepted_with_saved_messages(heap, messages, t) {
            fail(
                heap,
                t,
                &format!("{context} (deep, after {seen} nodes, root {:#x})", term.0),
            );
        }
        let ptr = (t.0 & !7) as *const u64;
        // SAFETY: `accepted` just confirmed `ptr` lies in a live allocation.
        unsafe {
            if t.0 & 3 == 1 {
                stack.push(Term(*ptr));
                stack.push(Term(*ptr.add(1)));
            } else if t.0 & 3 == 2 && *ptr & 63 == crate::ARITY {
                let n = (*ptr >> 6) as usize;
                for i in 1..=n {
                    stack.push(Term(*ptr.add(i)));
                }
            }
        }
    }
}

/// Check every root the collector just rewrote, including the live stack.
#[inline]
pub fn check_roots_if_active(
    heap: &ProcessHeap,
    messages: &dyn crate::GcMessageQueue,
    roots: &[Term],
    extra: &[Term],
    context: &str,
) {
    if !active() {
        return;
    }
    for (index, term) in roots.iter().copied().enumerate() {
        if !accepted_with_saved_messages(heap, messages, term) {
            fail(heap, term, &format!("{context} after GC root[{index}]"));
        }
    }
    for (index, term) in extra.iter().copied().enumerate() {
        if !accepted_with_saved_messages(heap, messages, term) {
            fail(heap, term, &format!("{context} after GC extra[{index}]"));
        }
    }
    for (index, term) in heap.stack_terms().enumerate() {
        if !accepted_with_saved_messages(heap, messages, term) {
            fail(heap, term, &format!("{context} after GC stack[{index}]"));
        }
    }
}

fn accepted_with_saved_messages(
    heap: &ProcessHeap,
    messages: &dyn crate::GcMessageQueue,
    term: Term,
) -> bool {
    accepted(heap, term)
        || messages.for_each_saved_fragment(heap, &mut |words| {
            let start = words.as_ptr() as usize;
            (start..start + std::mem::size_of_val(words)).contains(&((term.0 & !7) as usize))
        })
}

/// Verify every root after collection in debug builds, even when load-time
/// term validation is disabled.
#[cfg(debug_assertions)]
pub(crate) fn verify_roots_after_collection(heap: &ProcessHeap, roots: &[Term], extra: &[Term]) {
    if !gc_verify_active() {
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
    if gc_verify_active() && term.is_pointer() {
        let address = (term.0 & !7) as usize;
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

/// Check the writable-binary structure of a process heap (debug builds with validation
/// active): every `SUB_BITS` `orig` names a `BinRef` or heap-bits header in a used heap area
/// or a literal, no old-generation object points into the young generation, and every
/// `wrt_bins` node is a `BinRef` in a used heap area. Not an erts function: erts checks the
/// same heap shape in debug builds with `erts_check_heap` and `disallow_heap_frag_ref_in_old_heap`.
pub fn check_heap_bits_if_active(
    heap: &ProcessHeap,
    messages: &dyn crate::GcMessageQueue,
    context: &str,
) {
    if !active() {
        return;
    }
    let mut areas = used_areas(heap);
    messages.for_each_saved_fragment(heap, &mut |words| {
        let start = words.as_ptr() as usize;
        areas.push((
            start,
            start + std::mem::size_of_val(words),
            "message fragment",
        ));
        false
    });
    let literals = crate::literal::literal_area();
    let valid_target = |address: usize| -> Result<&'static str, String> {
        let area = if let Some(area) = area_of(&areas, address) {
            area
        } else if address >= literals.0 && address < literals.1 || stable_contains(address) {
            "literal"
        } else {
            return Err(format!("{address:#x} outside every used heap area"));
        };
        let header = crate::raw::load(address);
        if header & 3 != 0 || !matches!(header & 63, crate::BIN_REF | crate::HEAP_BITS) {
            return Err(format!(
                "{address:#x} ({area}) has header {header:#x}, not BinRef/heap bits"
            ));
        }
        Ok(area)
    };
    for &(start, end, name) in &areas {
        let mut at = start;
        while at < end {
            let word = crate::raw::load(at);
            if word & 3 != 0 {
                at += 8;
                continue;
            }
            let words = if word & 63 == crate::ARITY || word & 63 == crate::RECORD {
                1 + (word >> 6) as usize
            } else {
                crate::raw::boxed_words(word, at)
            };
            if word & 63 == crate::SUB_BITS {
                let orig = crate::raw::load(at + 32);
                let result = if orig & 3 != 2 {
                    Err(format!("orig {orig:#x} is not boxed"))
                } else {
                    valid_target((orig & !7) as usize)
                };
                match result {
                    Ok(target) if name == "old" && matches!(target, "young" | "fragment") => {
                        panic!(
                            "heap bits validation failed ({context}): old SUB_BITS at {at:#x} \
                             has orig {orig:#x} in {target}\n  {}",
                            describe(heap)
                        );
                    }
                    Ok(_) => {}
                    Err(error) => panic!(
                        "heap bits validation failed ({context}): SUB_BITS at {at:#x} ({name}) \
                         flags {:#x}: {error}\n  {}",
                        crate::raw::load(at + 8) & 3,
                        describe(heap)
                    ),
                }
            }
            at += words.max(1) * 8;
        }
    }
    if !heap.old_generation_is_closed() {
        panic!(
            "heap bits validation failed ({context}): the old generation points into the \
             young generation\n  {}",
            describe(heap)
        );
    }
    let (_, mut node) = heap.owners.chain_heads();
    let mut count = 0usize;
    while node != 0 {
        let header = if area_of(&areas, node).is_some() {
            crate::raw::load(node)
        } else {
            0
        };
        if header & 3 != 0 || header & 63 != crate::BIN_REF {
            panic!(
                "heap bits validation failed ({context}): wrt_bins node {node:#x} #{count} \
                 (area {:?}) has header {header:#x}\n  {}",
                area_of(&areas, node),
                describe(heap)
            );
        }
        node = crate::raw::load(node + 16) as usize;
        count += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::check_term;
    use crate::{ProcessHeap, Term, TermBuilder, VecHeap};

    #[test]
    fn immediates_and_heap_pointers_pass() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(64);
        let list = TermBuilder::new(&mut heap).cons(Term::small(1).unwrap(), Term::NIL);
        let empty = TermBuilder::new(&mut heap).tuple(&[]).unwrap();
        check_term(&heap, Term::NIL, "term:imm/0 move");
        check_term(&heap, Term::small(3).unwrap(), "term:imm/0 move");
        check_term(&heap, list, "term:imm/0 move");
        check_term(&ProcessHeap::new(), empty, "term:empty/0 move");
    }

    #[test]
    fn literal_and_fragment_pointers_pass() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut literals = VecHeap::new();
        let literal = TermBuilder::new(&mut literals)
            .tuple(&[Term::small(7).unwrap()])
            .unwrap();
        let heap = ProcessHeap::with_words(64);
        check_term(&heap, literal, "lit:mod/0 move");

        let mut owner = ProcessHeap::with_words(64);
        let raw = owner.heap_fragment(2);
        // SAFETY: the fragment reserves two words and stays live until `owner` drops.
        unsafe {
            *raw = Term::small(1).unwrap().0;
            *raw.add(1) = Term::NIL.0;
        }
        let fragment_term = Term::from_ptr(raw, 1);
        check_term(&owner, fragment_term, "frag:bif/2 move");
    }

    #[test]
    fn roots_after_collection_stay_in_the_new_heap() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let mut heap = ProcessHeap::with_words(128);
        let term = TermBuilder::new(&mut heap).cons(Term::small(1).unwrap(), Term::NIL);
        let mut roots = [term];
        heap.collect(&mut roots, &mut [], 0);
        check_term(&heap, roots[0], "gc:root/1 after GC");
    }

    #[test]
    fn dangling_pointer_reports_word_context_and_ranges() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        let heap = ProcessHeap::new();
        let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            check_term(&heap, Term(0x1002), "demo:run/0 move");
        }))
        .expect_err("dangling boxed pointer");
        let message = error
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| error.downcast_ref::<&str>().copied())
            .unwrap_or("");
        assert!(message.contains("word: 0x1002"), "{message}");
        assert!(message.contains("context: demo:run/0 move"), "{message}");
        assert!(message.contains("young:"), "{message}");
        assert!(message.contains("old:"), "{message}");
        assert!(message.contains("fragments:"), "{message}");
    }

    #[test]
    fn inactive_checker_ignores_dangling_pointers() {
        arinsal_alloc::typed::configure(1, 0).unwrap();
        if super::active() {
            return;
        }
        let heap = ProcessHeap::new();
        super::check_if_active(&heap, &(), Term(0x1002), "test");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn nonzero_image_word_is_not_an_empty_tuple() {
        static NONZERO: u64 = 0x11;
        let heap = ProcessHeap::new();
        let term = Term((std::ptr::from_ref(&NONZERO) as u64) | 2);
        let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            check_term(&heap, term, "term:static/0 move");
        }))
        .expect_err("nonzero static");
        let message = error.downcast_ref::<String>().map(String::as_str).unwrap();
        assert!(message.contains("term:static/0 move"), "{message}");
    }
}
