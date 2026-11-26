//! Raw access to code-header coverage and executable line-breakpoint words.
//!
//! Port of erts/emulator/beam/erl_bif_coverage.c (code_reset_coverage_1) and beam_bp.c
//! (erts_is_line_breakpoint_code), OTP-29.1.1.

// Port of erts/emulator/beam/jit/asm_load.c:1225-1237, OTP-29.1.1.
pub(super) fn bind_lambda_literal(literal: u64, entry: &std::sync::Arc<arinsal_term::FunEntry>) {
    // SAFETY: finalize visits the loader's lambda_literals while its module owns the literal
    // heap and its code remains unreachable from running processes. The staged table owns entry.
    unsafe { arinsal_term::raw::bind_lambda_literal(literal, entry) };
}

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

/// Read one native instruction from an active line-breakpoint site.
#[cfg(target_arch = "aarch64")]
pub(crate) fn read_code_u32(address: *const u8) -> u32 {
    // SAFETY: callers provide live readable instruction memory; module readers hold the
    // CompiledVersion memory lock and derive addresses from its line table or validated veneer.
    u32::from_le(unsafe { address.cast::<u32>().read_unaligned() })
}

/// Whether `address` is an enabled or disabled ARM line-breakpoint trampoline.
// Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:350-430
// (BeamGlobalAssembler::is_line_breakpoint_trampoline), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) fn line_breakpoint_state(address: usize, expected_target: usize) -> Option<bool> {
    const OPCODE6_MASK: u32 = 0xfc00_0000;
    const B_OPCODE: u32 = 0x1400_0000;
    const BL_OPCODE: u32 = 0x9400_0000;
    // `SUPER_TMP` is x14 in beam_asm.hpp:172.
    const SUPER_TMP_ID: u32 = 14;

    let first = read_code_u32(address as *const u8);
    let enabled = match first {
        instruction if instruction == (B_OPCODE | 1) => true,
        instruction if instruction == (B_OPCODE | 2) => false,
        _ => return None,
    };

    let mut pc = address + 4;
    let mut instruction = read_code_u32(pc as *const u8);
    if instruction & OPCODE6_MASK != BL_OPCODE {
        return None;
    }
    let bl_offset = ((instruction << 6) as i32 >> 6) as isize;
    pc = pc.wrapping_add_signed(bl_offset * 4);
    if pc == expected_target {
        return Some(enabled);
    }

    instruction = read_code_u32(pc as *const u8);
    if instruction & OPCODE6_MASK == B_OPCODE {
        let b_offset = ((instruction << 6) as i32 >> 6) as isize;
        return (pc.wrapping_add_signed(b_offset * 4) == expected_target).then_some(enabled);
    }

    let mut mov_opcode = 0xd280_0000 | SUPER_TMP_ID;
    let mut target = expected_target as u64;
    for hw in 0..4 {
        let chunk = target & 0xffff;
        target >>= 16;
        if chunk == 0 {
            continue;
        }
        if instruction != (mov_opcode | (hw << 21) | ((chunk as u32) << 5)) {
            return None;
        }
        pc += 4;
        instruction = read_code_u32(pc as *const u8);
        mov_opcode = 0xf280_0000 | SUPER_TMP_ID;
    }
    let expected_br = 0xd61f_0000 | (SUPER_TMP_ID << 5);
    (instruction == expected_br).then_some(enabled)
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;

    #[test]
    fn line_breakpoint_state_matches_the_branch_pair() {
        let mut code = Box::new([0x1400_0002_u32, 0x9400_0001, 0]);
        let address = code.as_ptr() as usize;
        let target = address + 8;

        assert_eq!(line_breakpoint_state(address, target), Some(false));
        code[0] = 0x1400_0001;
        assert_eq!(line_breakpoint_state(address, target), Some(true));
        code[0] = 0x1400_0003;
        assert_eq!(line_breakpoint_state(address, target), None);
    }
}
