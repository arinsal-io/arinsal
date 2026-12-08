//! Unit tests of `arinsal_term` (`crates/term/src/raw.rs`), on the runtime of the one VM image.

use arinsal_alloc::instances::{ThreadKind, register_thread};
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::{SavedWordStack, WStackDefault, WordStack};
use similar_asserts::assert_eq;

#[test]
fn declare_push_pop_matches_wstack_macros() {
    let mut default = WStackDefault::<16>::new();
    let mut stack = WordStack::declare(&mut default);
    assert!(stack.is_empty());
    stack.push2(1, 2);
    stack.push3(3, 4, 5);
    assert_eq!(stack.len(), 5);
    assert_eq!(stack.pop_word(), 5);
    assert_eq!(stack.pop_word(), 4);
    assert_eq!(stack.pop(), Some(3));
    assert_eq!(stack.pop(), Some(2));
    assert_eq!(stack.pop(), Some(1));
    assert!(stack.is_empty());
}

#[test]
fn grow_leaves_default_array_and_preserves_words() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut default = WStackDefault::<2>::new();
    let mut stack = WordStack::declare(&mut default);
    stack.push4(10, 20, 30, 40);
    assert_eq!(stack.len(), 4);
    assert_eq!(stack.pop_word(), 40);
    assert_eq!(stack.pop_word(), 30);
    assert_eq!(stack.pop_word(), 20);
    assert_eq!(stack.pop_word(), 10);
    assert!(stack.is_empty());
}

#[test]
fn save_restore_transfers_the_saved_stack() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut default = WStackDefault::<4>::new();
    let mut stack = WordStack::declare(&mut default);
    stack.push2(7, 8);
    let mut saved = SavedWordStack::new();
    stack.save(&mut saved);
    let mut default = WStackDefault::<4>::new();
    let mut stack = WordStack::declare(&mut default);
    stack.restore(&mut saved);
    assert_eq!(stack.pop_word(), 8);
    assert_eq!(stack.pop_word(), 7);
}

#[test]
fn save_restore_transfers_a_grown_stack_block() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut default = WStackDefault::<2>::new();
    let mut stack = WordStack::declare(&mut default);
    stack.push4(10, 20, 30, 40);
    let mut saved = SavedWordStack::new();
    stack.save(&mut saved);
    let mut default = WStackDefault::<2>::new();
    let mut stack = WordStack::declare(&mut default);
    stack.restore(&mut saved);
    assert_eq!(stack.pop_word(), 40);
    assert_eq!(stack.pop_word(), 30);
    assert_eq!(stack.pop_word(), 20);
    assert_eq!(stack.pop_word(), 10);
    assert!(stack.is_empty());
}

#[test]
fn saved_word_stack_can_grow_and_be_destroyed_on_another_scheduler() {
    arinsal_alloc::typed::configure(2, 0).unwrap();
    arinsal_erts_process::ssi::init_sched_sleep_info(2, 0);
    register_thread(ThreadKind::Scheduler(1)).unwrap();
    let mut default = WStackDefault::<2>::new();
    let mut stack = WordStack::declare(&mut default);
    stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
    stack.push2(10, 20);
    stack.push2(30, 40);
    let mut saved = SavedWordStack::new();
    stack.save(&mut saved);

    let mut inline_default = WStackDefault::<2>::new();
    let mut inline = WordStack::declare(&mut inline_default);
    inline.change_allocator(ErtsAlcType::SAVED_ESTACK);
    inline.push(7);
    let mut saved_inline = SavedWordStack::new();
    inline.save(&mut saved_inline);

    std::thread::spawn(move || {
        register_thread(ThreadKind::Scheduler(2)).unwrap();
        drop(saved_inline);
        let mut default = WStackDefault::<2>::new();
        let mut stack = WordStack::declare(&mut default);
        stack.restore(&mut saved);
        similar_asserts::assert_eq!(stack.alloc_type, ErtsAlcType::SAVED_ESTACK);
        stack.push4(50, 60, 70, 80);
        for expected in [80, 70, 60, 50, 40, 30, 20, 10] {
            similar_asserts::assert_eq!(stack.pop_word(), expected);
        }
    })
    .join()
    .unwrap();
}

#[test]
fn erts_code_ptr_make_cp_and_cp_val_match_erl_term_h() {
    use arinsal_term::{ErtsCodePtr, Term, cp_val, is_cp, make_cp};

    assert_eq!(
        std::mem::size_of::<ErtsCodePtr>(),
        std::mem::size_of::<*const core::ffi::c_void>()
    );
    assert_eq!(
        std::mem::align_of::<ErtsCodePtr>(),
        std::mem::align_of::<*const core::ffi::c_void>()
    );
    assert!(ErtsCodePtr::NULL.is_null());
    assert_eq!(ErtsCodePtr::NULL.non_null_addr(), None);
    assert!(ErtsCodePtr::NULL.is_legal_cp());
    assert_eq!(cp_val(make_cp(ErtsCodePtr::NULL)), ErtsCodePtr::NULL);

    let aligned = ErtsCodePtr::from_addr(0x1004);
    assert!(!aligned.is_null());
    assert_eq!(aligned.non_null_addr(), Some(0x1004));
    assert!(aligned.is_legal_cp());
    let cp = make_cp(aligned);
    assert!(is_cp(cp.tagged_word()));
    assert_eq!(cp_val(cp), aligned);

    let unaligned = ErtsCodePtr::from_addr(0x1001);
    assert!(!unaligned.is_legal_cp());
    assert!(!is_cp(0x1001));
    assert!(!is_cp(Term::NIL.tagged_word()));
}
