//! Unit tests of `arinsal_term::validate` (the heap pointer checks), on the runtime of the one VM
//! image.

use arinsal_term::validate::{active, check_if_active, check_term};
use arinsal_term::{ProcessHeap, Term, TermBuilder, VecHeap};

/// Turn the checker on (`ARINSAL_VALIDATE=1`) before the runtime boots, so the stable literal
/// areas the runtime creates are recorded.
fn start_with_active_checker() {
    // SAFETY: the variable is set before the runtime starts any thread of this test process
    // (nextest runs one test per process) and before the checker first reads it.
    unsafe { std::env::set_var("ARINSAL_VALIDATE", "1") };
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    assert!(active());
}

#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "the checker exists in debug builds or with the validate-terms feature"
)]
fn immediates_and_heap_pointers_pass() {
    start_with_active_checker();
    let mut heap = ProcessHeap::with_words(64);
    let list = TermBuilder::new(&mut heap).cons(Term::small(1).unwrap(), Term::NIL);
    let empty = TermBuilder::new(&mut heap).tuple(&[]).unwrap();
    check_term(&heap, Term::NIL, "term:imm/0 move");
    check_term(&heap, Term::small(3).unwrap(), "term:imm/0 move");
    check_term(&heap, list, "term:imm/0 move");
    check_term(&ProcessHeap::new(), empty, "term:empty/0 move");
}

#[test]
#[cfg_attr(
    not(debug_assertions),
    ignore = "the checker exists in debug builds or with the validate-terms feature"
)]
fn literal_and_fragment_pointers_pass() {
    start_with_active_checker();
    let mut literals = VecHeap::new();
    let literal = TermBuilder::new(&mut literals)
        .tuple(&[Term::small(7).unwrap()])
        .unwrap();
    let heap = ProcessHeap::with_words(64);
    check_term(&heap, literal, "lit:mod/0 move");

    let mut owner = ProcessHeap::with_words(64);
    let raw = owner.heap_fragment(2);
    // SAFETY: the fragment reserves two words and stays live until `owner` drops; the term is
    // the cons cell written there.
    let fragment_term = unsafe {
        *raw = Term::small(1).unwrap().word();
        *raw.add(1) = Term::NIL.word();
        Term::from_raw_bits(raw as u64 | 1)
    };
    check_term(&owner, fragment_term, "frag:bif/2 move");
}

#[test]
fn roots_after_collection_stay_in_the_new_heap() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = ProcessHeap::with_words(128);
    let term = TermBuilder::new(&mut heap).cons(Term::small(1).unwrap(), Term::NIL);
    let mut roots = [term];
    heap.collect(&mut roots, &mut [], 0);
    check_term(&heap, roots[0], "gc:root/1 after GC");
}

/// A boxed term at address 0x1000, inside no allocation.
fn dangling_boxed() -> Term {
    // SAFETY: the checker only compares the address with the heap's areas.
    unsafe { Term::from_raw_bits(0x1002) }
}

fn panic_message(error: &(dyn std::any::Any + Send)) -> &str {
    error
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| error.downcast_ref::<&str>().copied())
        .unwrap_or("")
}

#[test]
fn dangling_pointer_reports_word_context_and_ranges() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let heap = ProcessHeap::new();
    let dangling = dangling_boxed();
    let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        check_term(&heap, dangling, "demo:run/0 move");
    }))
    .expect_err("dangling boxed pointer");
    let message = panic_message(&*error);
    assert!(message.contains("word: 0x1002"), "{message}");
    assert!(message.contains("context: demo:run/0 move"), "{message}");
    assert!(message.contains("young:"), "{message}");
    assert!(message.contains("old:"), "{message}");
    assert!(message.contains("fragments:"), "{message}");
}

#[test]
fn inactive_checker_ignores_dangling_pointers() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    if active() {
        return;
    }
    let heap = ProcessHeap::new();
    check_if_active(&heap, dangling_boxed(), "test");
}

#[cfg(target_os = "macos")]
#[test]
fn nonzero_image_word_is_not_an_empty_tuple() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    static NONZERO: u64 = 0x11;
    let heap = ProcessHeap::new();
    // SAFETY: the checker only compares the address with the heap's areas.
    let term = unsafe { Term::from_raw_bits((std::ptr::from_ref(&NONZERO) as u64) | 2) };
    let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        check_term(&heap, term, "term:static/0 move");
    }))
    .expect_err("nonzero static");
    let message = panic_message(&*error);
    assert!(message.contains("term:static/0 move"), "{message}");
}
