//! Raw access to code-header coverage and executable line-breakpoint words.
//!
//! Port of erts/emulator/beam/erl_bif_coverage.c (code_reset_coverage_1) and beam_bp.c
//! (erts_is_line_breakpoint_code), OTP-29.1.1.

/// Zero `len` bytes of the coverage table the JIT counts into.
#[cfg(target_arch = "x86_64")]
pub(crate) fn memset(base: *mut u8, len: usize) {
    if base.is_null() || len == 0 {
        return;
    }
    // SAFETY: `base` is `hdr->coverage`, kept alive by the module's CompiledVersion;
    // `len` is the erts size for this coverage_mode (`num_functions` or
    // `line_coverage_len`, times `sizeof(byte)` or `sizeof(Uint)`).
    unsafe { base.write_bytes(0, len) }
}

/// Read one native instruction from an active line-breakpoint site.
#[cfg(target_arch = "aarch64")]
pub(crate) fn read_code_u32(address: *const u8) -> u32 {
    // SAFETY: callers hold the CompiledVersion memory lock and derive `address` from `ptr_at`
    // for a four-byte instruction recorded in that live version's line-breakpoint table.
    u32::from_le(unsafe { address.cast::<u32>().read_unaligned() })
}
