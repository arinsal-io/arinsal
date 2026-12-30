//! Port of erts/emulator/beam/jit/beam_asm.h (function prologue, native function wrapper and
//! breakpoint flag definitions), OTP-29.1.1, with the `BEAMASM` sizes it depends on from
//! code_ix.h (`ErtsCodeInfo`), beam_code.h (`BEAM_NATIVE_MIN_FUNC_SZ`) and erl_nif.c
//! (`ErtsNifBeamStub`). As in erts, one header serves both targets; the sizes that differ are
//! chosen by target architecture.

pub use arinsal_term::ErtsCodeInfo;

/// `sizeof(ErtsCodeInfo)`: the `i_func_info` block in front of every function's code.
pub const FUNC_INFO_BYTES: usize = core::mem::size_of::<ErtsCodeInfo>();
const _: () = assert!(FUNC_INFO_BYTES == 40);

/// `offsetof(ErtsCodeInfo, u.metadata.breakpoint_flag)`: the last byte of the metadata word
/// (`raise_function_clause[sizeof(BeamInstr) - 1]` precedes it).
// Port of erts/emulator/beam/code_ix.h:104-125 (ErtsCodeInfo, BEAMASM), OTP-29.1.1.
pub const BREAKPOINT_FLAG_OFFSET: usize = core::mem::size_of::<usize>() - 1;

pub use arinsal_term::erl_nfunc_sched::{BEAM_ASM_FUNC_PROLOGUE_SIZE, BEAM_ASM_NFUNC_SIZE};

/// `enum erts_asm_bp_flag`: what the breakpoint trampoline of a function does.
// Port of erts/emulator/beam/jit/beam_asm.h:172-178 (erts_asm_bp_flag), OTP-29.1.1, without
// the flags of `erts_call_nif_early`: `load_nif` replaces the function itself.
pub const ERTS_ASM_BP_FLAG_NONE: u8 = 0;
/// See [`ERTS_ASM_BP_FLAG_NONE`]: a call breakpoint (`erts_generic_breakpoint`).
pub const ERTS_ASM_BP_FLAG_BP: u8 = 1 << 1;
/// Beyond erts: the function's tier-2 region is entered through the shared breakpoint
/// trampoline. Never set together with a breakpoint, which unlinks the region first
/// (`erts_install_breakpoints`).
pub const ERTS_ASM_BP_FLAG_TIER2: u8 = 1 << 2;

/// Minimum size, in words, of a function `load_nif` can replace: its body must hold the
/// `call_nif` code that `load_nif` copies over it.
// Port of erts/emulator/beam/beam_code.h:44-48 (BEAM_NATIVE_MIN_FUNC_SZ, BEAMASM), OTP-29.1.1.
pub const BEAM_NATIVE_MIN_FUNC_SZ: usize = 30;

/// Size of `ErtsNifBeamStub.code.call_nif` (`BEAMASM`).
// Port of erts/emulator/beam/erl_nif.c:4628-4641 (ErtsNifBeamStub), OTP-29.1.1.
pub const NIF_STUB_CODE_BYTES: usize = 64;
const _: () = assert!(NIF_STUB_CODE_BYTES <= BEAM_NATIVE_MIN_FUNC_SZ * 8);

/// Bytes from the entry of a function `load_nif` can replace to the first address of its Erlang
/// body a process can resume at.
///
/// `load_nif` copies the `call_nif` stub over the first [`NIF_STUB_CODE_BYTES`]. No scheduler runs
/// while it does, but a process that is scheduled out keeps
/// the address it resumes at: the end of `i_test_yield`, the return address of a call, the wait
/// label of a receive. erts puts these addresses under the stub, and such a process resumes in the
/// stub's data words. Here the body starts behind the stub, and the process completes the Erlang
/// function it was called in.
pub const NIFABLE_BODY_OFFSET: usize = NIF_STUB_CODE_BYTES;
const _: () = assert!(NIFABLE_BODY_OFFSET >= NIF_STUB_CODE_BYTES);
