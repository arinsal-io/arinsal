//! Continuations and Y frames on the process stack.

#[inline]
pub(crate) fn trace_boot_enabled() -> bool {
    crate::debug_env::slice::get() & crate::debug_env::slice::TRACE_BOOT != 0
}

// VM calls implementation.

use super::*;

impl Vm {}
