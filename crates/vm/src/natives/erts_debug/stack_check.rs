//! The native stack depth probe behind `erts_debug:get_internal_state(stack_check)`: recurses
//! until the stack limit of the thread and reports how many bytes it used.
//!
//! Port of erts/emulator/beam/beam_debug.c (erts_check_stack_recursion_downwards,
//! erts_check_stack_recursion_upwards, erts_is_above_stack_limit), OTP-29.1.1.

// Port of erts/emulator/beam/beam_debug.c (erts_check_stack_recursion_downwards), OTP-29.1.1:
// body recursive on purpose, to measure how deep the native stack reaches before the limit.
#[inline(never)]
pub(super) fn erts_check_stack_recursion_downwards(start_c: usize, prev_c: usize) -> usize {
    use arinsal_alloc::ethr;
    let limit = ethr::erts_get_stacklimit();
    let c = ethr::stack_marker();
    if prev_c == c {
        return 0;
    }
    if ethr::erts_check_below_limit(c, limit.wrapping_add(1024)) {
        return start_c - c;
    }
    let res = erts_check_stack_recursion_downwards(start_c, c);
    std::hint::black_box(c);
    res
}

// Port of erts/emulator/beam/beam_debug.c (erts_check_stack_recursion_upwards), OTP-29.1.1.
#[inline(never)]
pub(super) fn erts_check_stack_recursion_upwards(start_c: usize, prev_c: usize) -> usize {
    use arinsal_alloc::ethr;
    let limit = ethr::erts_get_stacklimit();
    let c = ethr::stack_marker();
    if prev_c == c {
        return 0;
    }
    if ethr::erts_check_above_limit(c, limit.wrapping_sub(1024)) {
        return c - start_c;
    }
    let res = erts_check_stack_recursion_upwards(start_c, c);
    std::hint::black_box(c);
    res
}

// Port of erts/emulator/beam/beam_debug.c (erts_is_above_stack_limit), OTP-29.1.1.
pub(super) fn erts_is_above_stack_limit(ptr: usize) -> bool {
    ptr > arinsal_alloc::ethr::erts_get_stacklimit()
}
