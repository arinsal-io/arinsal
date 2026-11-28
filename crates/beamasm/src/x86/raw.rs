//! Direct C ABI imports used by native fragments.
//!
//! Port of erts/emulator/beam/jit/x86/beam_asm_module.cpp:299-317, OTP-29.1.1:
//! `i_line_breakpoint_trampoline_shared` calls the shared prepare and cleanup helpers with the
//! process header, PC, live count, X-register array and Erlang stack pointer.

unsafe extern "C" {
    /// `const Export *erts_line_breakpoint_hit__prepare_call(Process *c_p, ErtsCodePtr pc,
    /// Uint live, Eterm *regs, UWord *stk)` (beam_bp.h).
    #[link_name = "erts_line_breakpoint_hit__prepare_call"]
    fn line_breakpoint_hit_prepare_call(
        header: *mut crate::ProcessHeader,
        pc: u64,
        live: u64,
        registers: *mut u64,
        stack: *mut u64,
    ) -> u64;

    /// `Uint erts_line_breakpoint_hit__cleanup(Eterm *regs, UWord *stk)` (beam_bp.h).
    #[link_name = "erts_line_breakpoint_hit__cleanup"]
    fn line_breakpoint_hit_cleanup(registers: *mut u64, stack: *mut u64) -> u64;
}

pub(crate) fn line_breakpoint_prepare() -> usize {
    line_breakpoint_hit_prepare_call as *const () as usize
}

pub(crate) fn line_breakpoint_cleanup() -> usize {
    line_breakpoint_hit_cleanup as *const () as usize
}

#[cfg(test)]
mod test_symbols {
    #[unsafe(export_name = "erts_line_breakpoint_hit__prepare_call")]
    pub extern "C" fn line_breakpoint_hit_prepare_call(
        _header: *mut crate::ProcessHeader,
        _pc: u64,
        _live: u64,
        _registers: *mut u64,
        _stack: *mut u64,
    ) -> u64 {
        0
    }

    #[unsafe(export_name = "erts_line_breakpoint_hit__cleanup")]
    pub extern "C" fn line_breakpoint_hit_cleanup(_registers: *mut u64, _stack: *mut u64) -> u64 {
        0
    }
}
