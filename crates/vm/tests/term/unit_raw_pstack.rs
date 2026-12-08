//! Unit tests of `arinsal_term::raw::pstack` (`ErtsPStack`, erl_utils.h), on the runtime of the
//! one VM image.

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::pstack::{PStack, SavedPStack};
use std::mem::MaybeUninit;

#[test]
fn pstack_uses_its_inline_array() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut default = [MaybeUninit::uninit(); 2];
    let mut stack = PStack::declare(&mut default);
    assert_eq!(stack.top_mut().copied(), None);
    stack.push(10);
    stack.push(20);
    assert_eq!(stack.top_mut().copied(), Some(20));
    stack.pop();
    assert_eq!(stack.top_mut().copied(), Some(10));
    stack.pop();
    assert!(stack.is_empty());
}

#[test]
fn pstack_growth_preserves_the_stack_order() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut default = [MaybeUninit::uninit(); 2];
    let mut stack = PStack::declare(&mut default);
    for value in [10, 20, 30, 40] {
        stack.push(value);
    }
    for value in [40, 30, 20, 10] {
        assert_eq!(stack.top_mut().copied(), Some(value));
        stack.pop();
    }
    assert_eq!(stack.top_mut().copied(), None);
}

#[test]
fn pstack_save_restore_copies_and_transfers() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut saved = SavedPStack::default();
    let mut default = [MaybeUninit::uninit(); 2];
    let mut stack = PStack::declare(&mut default);
    stack.change_allocator(ErtsAlcType::SAVED_ESTACK);
    stack.push(10);
    stack.save(&mut saved);

    let mut default = [MaybeUninit::uninit(); 2];
    let mut stack = PStack::declare(&mut default);
    assert!(stack.restore(&mut saved));
    assert_eq!(stack.alloc_type(), ErtsAlcType::SAVED_ESTACK);
    assert_eq!(stack.top_mut().copied(), Some(10));
    stack.push(20);
    stack.push(30);
    let grown = stack.pstart();
    stack.save(&mut saved);
    assert_eq!(saved.pstart(), grown);

    let mut default = [MaybeUninit::uninit(); 2];
    let mut stack = PStack::declare(&mut default);
    assert!(stack.restore(&mut saved));
    assert_eq!(stack.alloc_type(), ErtsAlcType::SAVED_ESTACK);
    for value in [30, 20, 10] {
        assert_eq!(stack.top_mut().copied(), Some(value));
        stack.pop();
    }
    assert_eq!(stack.top_mut().copied(), None);
}
