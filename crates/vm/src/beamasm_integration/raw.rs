//! Raw access to a module's `hdr->coverage` table.
//!
//! Port of erts/emulator/beam/erl_bif_coverage.c (`p[i]` loads and
//! `sys_memset(hdr->coverage, …)` in `code_reset_coverage_1`), OTP-29.1.1.

/// Zero `len` bytes of the coverage table the JIT counts into.
pub(crate) fn memset(base: *mut u8, len: usize) {
    if base.is_null() || len == 0 {
        return;
    }
    // SAFETY: `base` is `hdr->coverage`, kept alive by the module's CompiledVersion;
    // `len` is the erts size for this coverage_mode (`num_functions` or
    // `line_coverage_len`, times `sizeof(byte)` or `sizeof(Uint)`).
    unsafe { base.write_bytes(0, len) }
}
