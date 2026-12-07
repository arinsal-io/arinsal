//! Raw access to code-header coverage and executable line-breakpoint words.
//!
//! Port of erts/emulator/beam/erl_bif_coverage.c (code_reset_coverage_1) and beam_bp.c
//! (erts_is_line_breakpoint_code), OTP-29.1.1.

// Port of erts/emulator/beam/jit/asm_load.c:1225-1237, OTP-29.1.1.
pub(super) fn bind_lambda_literal(literal: u64, entry: &arinsal_term::FunEntry) {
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

    // The module's dispatch-table thunk for `expected_target`: erts recomputes its `mov`/`br`
    // words from the expected address; here the words come from the one encoder that emits the
    // table (`emit_dispatch_stub`), so the reader cannot drift from the emitted register or
    // halfword count.
    let mut stub = arinsal_a64::enc::Emitter::new();
    arinsal_beamasm::module::emit_dispatch_stub(&mut stub, expected_target).ok()?;
    stub.words
        .iter()
        .enumerate()
        .all(|(index, &word)| read_code_u32((pc + 4 * index) as *const u8) == word)
        .then_some(enabled)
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

    #[test]
    fn line_breakpoint_state_follows_the_dispatch_table_thunk() {
        // `b next; bl thunk; next: ..; thunk: mov/br`, as `emit_i_line_breakpoint_trampoline`
        // and `flush_dispatch_fragments` lay it out for a fragment beyond the module.
        let fragment = 0x0000_ffff_a1b2_c3d4_usize;
        let mut stub = arinsal_a64::enc::Emitter::new();
        arinsal_beamasm::module::emit_dispatch_stub(&mut stub, fragment).unwrap();
        let mut code = vec![0x1400_0002_u32, 0x9400_0002, 0];
        code.extend(&stub.words);
        let address = code.as_ptr() as usize;
        assert_eq!(line_breakpoint_state(address, fragment), Some(false));
        assert_eq!(line_breakpoint_state(address, fragment + 4), None);
        code[0] = 0x1400_0001;
        assert_eq!(line_breakpoint_state(address, fragment), Some(true));
    }
}

/// The writable view of a module's code span, addressed by executable address: erts
/// `finish_line_table`/`finish_debug_table` store through `getMutableData` plus pointer
/// arithmetic from the executable address (`beamasm_get_rw_from_rx`).
// Port of erts/emulator/beam/jit/asm_load.c:795-944 (finish_line_table, finish_debug_table)
// and beam_jit_common.cpp (beamasm_get_rw_from_rx), OTP-29.1.1.
pub(super) struct ModuleRw<'a> {
    rw: &'a mut [u8],
    rx_base: usize,
}

/// A plain scalar the line and debug tables hold.
pub(super) trait RwStore: Copy {
    /// The value's bytes in memory order.
    fn bytes(self) -> impl AsRef<[u8]>;
}

macro_rules! rw_store {
    ($($ty:ty),*) => {$(
        impl RwStore for $ty {
            fn bytes(self) -> impl AsRef<[u8]> {
                self.to_ne_bytes()
            }
        }
    )*};
}
rw_store!(u16, i16, u32, i32, u64);

impl<'a> ModuleRw<'a> {
    /// The view of `rw`, the writable alias of the span whose executable alias starts at
    /// `rx_base`.
    pub(super) fn new(rw: &'a mut [u8], rx_base: usize) -> Self {
        Self { rw, rx_base }
    }

    /// `*(T *)beamasm_get_rw_from_rx(rx) = value`.
    pub(super) fn put<T: RwStore>(&mut self, rx: usize, value: T) {
        let bytes = value.bytes();
        let bytes = bytes.as_ref();
        let at = rx - self.rx_base;
        self.rw[at..at + bytes.len()].copy_from_slice(bytes);
    }
}
