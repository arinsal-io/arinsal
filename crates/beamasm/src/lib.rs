//! Runtime ABI for BeamAsm native code.
//!
//! As erts builds erts/emulator/beam/jit/ with exactly one of jit/arm or jit/x86, the crate
//! holds the architecture-neutral port of jit/beam_jit_*.{cpp,hpp} in `common`, the AArch64
//! emitters in `arm` and the x86-64 ABI and native entry in `x86`, re-exported here as the
//! single public facade.

#![deny(unsafe_code)]
#[cfg(test)]
use arinsal_vm as _;

pub mod common;
pub use arinsal_term::exc;
pub use arinsal_term::exc::ExcFields;
pub use common::types;

/// `ERTS_X_REGS_ALLOCATED`: erts reserves three X slots for guard and trapping-length state.
// Port of erts/emulator/beam/erl_vm.h:64, OTP-29.1.1.
pub const ERTS_X_REGS_ALLOCATED: usize = common::args::MAX_REG as usize + 3;

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
pub use arm::*;

#[cfg(target_arch = "aarch64")]
#[allow(unsafe_code)]
mod raw;

#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
pub use x86::*;

/// C-layout process header consumed directly by BeamAsm generated code.
///
/// Native fields live at their fixed erts offsets in the process heap.
pub type ProcessHeader = arinsal_term::NativeAbi;

/// `ErtsMessage` as native code sees it: a message-queue node whose term (`m[0]`) is at the
/// offset the VM provides. Opaque here; the VM owns the node type.
#[repr(C)]
pub struct ErtsMessage {
    _opaque: [u8; 0],
}

const _: () = assert!(
    std::mem::offset_of!(ProcessHeader, fcalls) == 120 - arinsal_term::NO_FRAME_POINTER_SHIFT
);
const _: () =
    assert!(std::mem::offset_of!(ProcessHeader, exc) == 104 - arinsal_term::NO_FRAME_POINTER_SHIFT);
const _: () = assert!(
    std::mem::offset_of!(ProcessHeader, catches) == 256 - arinsal_term::NO_FRAME_POINTER_SHIFT
);
const _: () = assert!(
    std::mem::offset_of!(ProcessHeader, high_water) == 488 - arinsal_term::NO_FRAME_POINTER_SHIFT
);
/// `ERTS_TEMP_MEM_SIZE`: erts `aux_regs.d.TMP_MEM` length.
// Port of erts/emulator/beam/erl_process.h:649 (`UWord TMP_MEM[5]`), OTP-29.1.1.
pub const ERTS_TEMP_MEM_SIZE: usize = 5;

/// `ERTS_CACHE_LINE_SIZE` / `ASSUMED_CACHE_LINE_SIZE` used by
/// `ERTS_ALC_CACHE_LINE_ALIGN_SIZE`.
// Port of erts/emulator/beam/erl_alloc.h:376-377, OTP-29.1.1.
const ERTS_CACHE_LINE_SIZE: usize = 64;

/// Bytes of `x_reg_array.align__` after `Eterm d[ERTS_X_REGS_ALLOCATED]`.
const X_REG_ARRAY_ALIGN: usize = {
    let raw = ERTS_X_REGS_ALLOCATED * 8;
    raw.next_multiple_of(ERTS_CACHE_LINE_SIZE) - raw
};

/// Scheduler register file, erts `ErtsSchedulerRegisters`: the auxiliary registers first, in
/// one cache line, then the X and float register arrays, then seldom-used data. As in
/// erts, arm64's `scheduler_registers` (x19) points at the start of the struct (positive
/// offsets), while x86-64's `registers` (rbx) points at `x_reg_array`, so its auxiliary
/// registers take short negative displacements ([`scheduler_reg_disp`]). Runtime helpers
/// get `reg` (`x_reg_array`) on both and reach the struct with [`SchedulerRegisters::from_reg`].
// Port of erts/emulator/beam/erl_process.h:626-685 (ErtsSchedulerRegisters), OTP-29.1.1.
#[repr(C, align(64))]
pub struct SchedulerRegisters {
    /// `aux_regs.d.runtime_stack[1]`: on x86-64 the Erlang stack is the native stack, so native
    /// code switches `rsp` back to the runtime (scheduler thread) stack held here before every
    /// runtime call. Unused on arm64, where `E` is a separate register, as in erts.
    // Port of erts/emulator/beam/erl_process.h:641 and jit/x86/beam_asm.hpp (getRuntimeStackRef),
    // OTP-29.1.1. Production erts is built without `ERTS_MSACC_EXTENDED_STATES`, so
    // `erts_msacc_cache` is not present and `TMP_MEM` follows this word.
    pub runtime_stack: u64,
    /// `aux_regs.d.TMP_MEM[5]`: scratch words of instructions and fragments.
    // Port of erts/emulator/beam/erl_process.h:649, OTP-29.1.1.
    pub tmp_mem: [u64; ERTS_TEMP_MEM_SIZE],
    /// `aux_regs.d.erl_bits_state`: binary construction cursor (`erts_current_bin`,
    /// `erts_bin_offset`). Production aux_regs.d is 64 bytes, so this union needs no
    /// `align__` tail (`ERTS_ALC_CACHE_LINE_ALIGN_SIZE(64) == 64`).
    // Port of erts/emulator/beam/erl_bits.h:181 (struct erl_bits_state), OTP-29.1.1.
    pub erl_bits_state: [u64; 2],
    /// X register array (`reg`), including erts' three slots for guard and length trap state.
    // Port of erts/emulator/beam/erl_process.h:658-661 and erl_vm.h:64, OTP-29.1.1.
    pub x_reg_array: [arinsal_term::Term; ERTS_X_REGS_ALLOCATED],
    /// `x_reg_array.align__`: pad the allocated X slots to a cache line before the float array.
    // Port of erts/emulator/beam/erl_process.h:660, OTP-29.1.1.
    _x_reg_align: [u8; X_REG_ARRAY_ALIGN],
    /// Floating point register array (`FloatDef d[MAX_REG]`; 8192 bytes is already a whole
    /// number of cache lines, so the union needs no `align__` tail).
    // Port of erts/emulator/beam/erl_process.h:663-666, OTP-29.1.1.
    pub f_reg_array: [f64; 1024],
    /// `start_time_i`: instruction pointer of the slice `check_monitor_long_schedule` times.
    /// Wiring that check is LONG-SCHED-FLAG-1; process_main zeros the field as erts does.
    // Port of erts/emulator/beam/erl_process.h:670, OTP-29.1.1.
    pub start_time_i: u64,
    /// `start_time`: monotonic start of the slice `check_monitor_long_schedule` times.
    // Port of erts/emulator/beam/erl_process.h:671, OTP-29.1.1.
    pub start_time: u64,
    /// Code index loaded into `active_code_ix` (x24 / r12) on every entry into native code:
    /// the node's active code index, or `ERTS_SAVE_CALLS_CODE_IX` for a process saving calls.
    /// After the erts layout so every erts displacement stays identical.
    // Port of erts/emulator/beam/jit/arm/process_main.cpp:236-247, OTP-29.1.1.
    pub active_code_ix: u64,
    /// Return address the next native entry starts with in `x30`; zero means the exit
    /// bridge. The entry trampoline consumes it.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:256-261 (emit_i_apply_only), OTP-29.1.1:
    // a call entered from the scheduler gets its caller's continuation in LR, like any other
    // call, so the callee's frame holds that one CP.
    pub entry_return: u64,
    /// Native-bridge scratch erts does not have (former `tmp_mem[5..8]`). After the erts
    /// layout: the five `TMP_MEM` words stay at erts' displacements, and these three are
    /// reached through [`tmp_mem_disp`] / ARM `tmp_mem_ref` for indexes 5..=7.
    pub extra_tmp: [u64; 3],
}

/// Offset of `x_reg_array` (`getXRef(0)` on arm64, the x86-64 `registers` base).
pub const X_REG_ARRAY_OFFSET: usize = std::mem::offset_of!(SchedulerRegisters, x_reg_array);

/// Displacement from the x86-64 `registers` base (`x_reg_array`) of the field at `offset`.
// Port of erts/emulator/beam/jit/x86/beam_asm.hpp:232-242 (getSchedulerRegRef), OTP-29.1.1.
pub const fn scheduler_reg_disp(offset: usize) -> i32 {
    offset as i32 - X_REG_ARRAY_OFFSET as i32
}

/// Displacement of `tmp_mem[index]` from the x86-64 `registers` base.
/// Indexes 0..5 are erts `TMP_MEM`; 5..8 are [`SchedulerRegisters::extra_tmp`].
pub const fn tmp_mem_disp(index: usize) -> i32 {
    let offset = match index {
        0..=4 => std::mem::offset_of!(SchedulerRegisters, tmp_mem) + index * 8,
        5..=7 => std::mem::offset_of!(SchedulerRegisters, extra_tmp) + (index - 5) * 8,
        _ => panic!("TMP_MEM index out of range"),
    };
    scheduler_reg_disp(offset)
}

/// Displacement of `erl_bits_state` from the x86-64 `registers` base.
pub const ERL_BITS_STATE_DISP: i32 =
    scheduler_reg_disp(std::mem::offset_of!(SchedulerRegisters, erl_bits_state));
/// Displacement of `runtime_stack` from the x86-64 `registers` base.
pub const RUNTIME_STACK_DISP: i32 =
    scheduler_reg_disp(std::mem::offset_of!(SchedulerRegisters, runtime_stack));
/// Displacement of `f_reg_array` from the x86-64 `registers` base.
pub const F_REG_ARRAY_DISP: i32 =
    scheduler_reg_disp(std::mem::offset_of!(SchedulerRegisters, f_reg_array));
/// Displacement of `start_time_i` from the x86-64 `registers` base.
pub const START_TIME_I_DISP: i32 =
    scheduler_reg_disp(std::mem::offset_of!(SchedulerRegisters, start_time_i));
/// Displacement of `start_time` from the x86-64 `registers` base.
pub const START_TIME_DISP: i32 =
    scheduler_reg_disp(std::mem::offset_of!(SchedulerRegisters, start_time));
/// Displacement of `active_code_ix`, read by the native entry trampoline.
pub const ACTIVE_CODE_IX_DISP: i32 =
    scheduler_reg_disp(std::mem::offset_of!(SchedulerRegisters, active_code_ix));
/// Displacement of `entry_return`, read by the native entry trampoline.
pub const ENTRY_RETURN_DISP: i32 =
    scheduler_reg_disp(std::mem::offset_of!(SchedulerRegisters, entry_return));

// Port of erts/emulator/beam/jit/x86/beam_asm.hpp:236-239 (getSchedulerRegRef), OTP-29.1.1:
// the whole aux_regs field is addressable with an 8-bit displacement from the register base.
const _: () = {
    assert!(X_REG_ARRAY_OFFSET == 64);
    assert!(X_REG_ARRAY_OFFSET <= 128);
    assert!(X_REG_ARRAY_OFFSET.is_multiple_of(64));
    assert!(RUNTIME_STACK_DISP == -64);
    assert!(tmp_mem_disp(0) == -56);
    assert!(tmp_mem_disp(4) == -24);
    assert!(ERL_BITS_STATE_DISP == -16);
    assert!(F_REG_ARRAY_DISP == 8256);
    assert!(START_TIME_I_DISP == 16448);
    assert!(START_TIME_DISP == 16456);
};

impl SchedulerRegisters {
    /// The register file whose `x_reg_array` starts at `reg`, the `reg` pointer native code
    /// passes to BIFs and runtime helpers (erts reaches the same struct through
    /// `erts_proc_sched_data(c_p)->registers`).
    pub fn from_reg<T>(reg: *mut T) -> *mut SchedulerRegisters {
        reg.cast::<u8>()
            .wrapping_sub(X_REG_ARRAY_OFFSET)
            .cast::<SchedulerRegisters>()
    }

    /// The `reg` pointer (`x_reg_array`) native code addresses this register file through.
    pub fn reg_ptr(registers: *mut SchedulerRegisters) -> *mut u64 {
        registers
            .cast::<u8>()
            .wrapping_add(X_REG_ARRAY_OFFSET)
            .cast::<u64>()
    }
}

impl Default for SchedulerRegisters {
    fn default() -> Self {
        Self {
            runtime_stack: 0,
            tmp_mem: [0; ERTS_TEMP_MEM_SIZE],
            erl_bits_state: [0, 0],
            x_reg_array: [arinsal_term::Term::NIL; ERTS_X_REGS_ALLOCATED],
            _x_reg_align: [0; X_REG_ARRAY_ALIGN],
            f_reg_array: [0.0; 1024],
            start_time_i: 0,
            start_time: 0,
            active_code_ix: 0,
            entry_return: 0,
            extra_tmp: [0; 3],
        }
    }
}

// ProcessHeader is a fixed prefix copied from the OTP Process offsets used by BeamAsm
// (x86-64 Linux numbers, one word lower after `frame_pointer` elsewhere).
const _: () = {
    assert!(core::mem::offset_of!(ProcessHeader, common.id) == 0);
    assert!(core::mem::offset_of!(ProcessHeader, htop) == 80);
    assert!(core::mem::offset_of!(ProcessHeader, stop) == 88);
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    assert!(core::mem::offset_of!(ProcessHeader, frame_pointer) == 96);
    assert!(
        core::mem::offset_of!(ProcessHeader, heap) == 192 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    assert!(
        core::mem::offset_of!(ProcessHeader, hend) == 200 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    assert!(
        core::mem::offset_of!(ProcessHeader, fcalls) == 120 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    assert!(
        core::mem::offset_of!(ProcessHeader, exc.freason)
            == 104 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    assert!(
        core::mem::offset_of!(ProcessHeader, exc.fvalue)
            == 112 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    assert!(
        core::mem::offset_of!(ProcessHeader, ftrace) == 288 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    assert!(
        core::mem::offset_of!(ProcessHeader, catches) == 256 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    assert!(core::mem::offset_of!(ProcessHeader, i) == 248 - arinsal_term::NO_FRAME_POINTER_SHIFT);
    assert!(
        core::mem::offset_of!(ProcessHeader, arity) == 133 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    assert!(
        core::mem::offset_of!(ProcessHeader, current) == 464 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    assert!(
        core::mem::offset_of!(ProcessHeader, flags) == 124 - arinsal_term::NO_FRAME_POINTER_SHIFT
    );
    assert!(core::mem::offset_of!(SchedulerRegisters, x_reg_array) == 64);
    assert!(core::mem::offset_of!(SchedulerRegisters, f_reg_array) == 8320);
    assert!(core::mem::offset_of!(SchedulerRegisters, tmp_mem) == 8);
    assert!(core::mem::offset_of!(SchedulerRegisters, erl_bits_state) == 48);
    assert!(core::mem::offset_of!(SchedulerRegisters, start_time_i) == 16512);
    assert!(core::mem::offset_of!(SchedulerRegisters, start_time) == 16520);
};

#[cfg(test)]
pub(crate) fn init_test_runtime() {
    // The tables codegen reads (code_ix, atoms, exports, node tables, beamfile) are set up by
    // erl_init on the booted test runtime, as erts has no emulator without schedulers.
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
}
