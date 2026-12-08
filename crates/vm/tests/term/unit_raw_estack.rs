//! Unit tests of `arinsal_term` (`crates/term/src/raw/estack.rs`), on the runtime of the one VM image.

use arinsal_term::raw::estack::WStack;

#[test]
fn cursor_tracks_frames_across_growth_and_parent_steps() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut stack = WStack::<usize, 1>::new();
    stack.push(10);
    let mut cursor = stack.cursor_at(0);
    cursor.push(20);
    assert_eq!(*cursor.top_mut(), 20);
    cursor.retreat();
    assert_eq!(*cursor.top_mut(), 10);
    cursor.advance();
    assert_eq!(*cursor.top_mut(), 20);
}
