//! Unit tests of `arinsal_term` (`crates/term/src/stack.rs`), on the runtime of the one VM image.

use arinsal_term::stack::*;

#[test]
fn spills_and_unwinds_in_order() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut stack = WStack::<u64, 4>::new();
    for value in 0..20 {
        stack.push(value);
        assert_eq!(stack.len(), value as usize + 1);
    }
    assert_eq!(stack[3], 3);
    assert_eq!(stack[19], 19);
    assert_eq!(stack.last(), Some(&19));
    stack.truncate(6);
    assert_eq!(stack.len(), 6);
    stack.push(100);
    for expected in [100, 5, 4, 3, 2, 1, 0] {
        assert_eq!(stack.pop(), Some(expected));
    }
    assert!(stack.is_empty());
    assert_eq!(stack.pop(), None);
}

#[test]
fn heap_storage_remains_active_after_it_drains() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut stack = WStack::<u8, 2>::new();
    for value in 0..5 {
        stack.push(value);
    }
    assert_eq!(stack.pop(), Some(4));
    assert_eq!(stack.pop(), Some(3));
    assert_eq!(stack.pop(), Some(2));
    stack.push(9);
    stack.push(8);
    assert_eq!(stack.pop(), Some(8));
    assert_eq!(stack.pop(), Some(9));
    assert_eq!(stack.pop(), Some(1));
}

#[test]
fn grows_past_sixteen_and_thirty_two_entries() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut stack = WStack::<usize, 16>::new();
    stack.extend(0..33);
    assert_eq!(stack.len(), 33);
    assert_eq!(stack.get(16), Some(&16));
    assert_eq!(stack.get(32), Some(&32));
    for expected in (0..33).rev() {
        assert_eq!(stack.pop(), Some(expected));
    }
    assert!(stack.is_empty());
}

#[test]
fn truncate_crosses_inline_boundary_and_retains_active_buffer() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut stack = WStack::<usize, 16>::new();
    stack.extend(0..40);
    stack.truncate(12);
    assert_eq!(stack.len(), 12);
    assert_eq!(stack.last(), Some(&11));
    stack.push(99);
    assert_eq!(stack.pop(), Some(99));
    assert_eq!(stack.pop(), Some(11));
}
