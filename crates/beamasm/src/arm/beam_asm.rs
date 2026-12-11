//! Port of erts/emulator/beam/jit/arm/beam_asm.hpp (register assignments, `emit_enter_runtime`,
//! `emit_leave_runtime`) and erts/emulator/beam/jit/arm/instr_common.cpp (`emit_validate`),
//! OTP-29.1.1.

use crate::common::args::Type;
use arinsal_a64::{
    buf::CodeBuffer,
    enc::{Emitter, EncodeError, Gpr, Shift},
};

use crate::common::process;

pub mod register {
    /// Scheduler X register array base.
    pub const SCHEDULER_REGISTERS: &str = "x19";
    /// Erlang stack pointer.
    pub const E: &str = "x20";
    /// Process header.
    pub const C_P: &str = "x21";
    /// Remaining reductions.
    pub const FCALLS: &str = "w22";
    /// Young heap bump pointer.
    pub const HTOP: &str = "x23";
    /// Active code generation index.
    pub const ACTIVE_CODE_IX: &str = "x24";
    /// Register backed X registers, in logical order.
    pub const XREGS: [&str; 6] = ["x25", "x26", "x27", "x28", "x15", "x16"];
    /// Float registers.
    pub const FREGS: [&str; 8] = ["d8", "d9", "d10", "d11", "d12", "d13", "d14", "d15"];
    /// Runtime helper arguments and return value.
    pub const ARG: [&str; 8] = ["x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7"];
    /// Scratch registers.
    pub const TMP: [&str; 6] = ["x8", "x9", "x10", "x11", "x12", "x13"];
}

// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:126-172, OTP-29.1.1.
pub(super) const E: Gpr = Gpr::x(20);
pub(super) const FCALLS: Gpr = Gpr::w(22);
pub(super) const C_P: Gpr = Gpr::x(21);
pub(super) const SCHEDULER_REGS: Gpr = Gpr::x(19);
pub(super) const XREGS: [Gpr; 6] = [
    Gpr::x(25),
    Gpr::x(26),
    Gpr::x(27),
    Gpr::x(28),
    Gpr::x(15),
    Gpr::x(16),
];
pub(super) const TMP2: Gpr = Gpr::x(9);

/// First caller-saved scratch register and the target register of `runtime_call`.
pub(crate) const TMP1: Gpr = Gpr::x(8);
/// Scratch destroyed by emitter helpers, dispatch thunks and absolute jumps.
pub(crate) const SUPER_TMP: Gpr = Gpr::x(14);

/// `getSchedulerRegRef`: x19 points at the start of `SchedulerRegisters`, so a field is
/// addressed by its own (positive) offset.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:240-243 (getSchedulerRegRef), OTP-29.1.1.
pub(crate) const fn sched_ref(offset: usize) -> u32 {
    offset as u32
}

/// `getXRef(index)`: X registers start at `x_reg_array`'s offset from x19.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:252-259 (getXRef), OTP-29.1.1.
pub(crate) const fn x_ref(index: u32) -> u32 {
    sched_ref(crate::X_REG_ARRAY_OFFSET) + index * 8
}

/// `TMP_MEM{index+1}q`.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:194-203 (TMP_MEM1q..TMP_MEM5q), OTP-29.1.1.
pub(crate) const fn tmp_mem_ref(index: usize) -> u32 {
    assert!(index < crate::ERTS_TEMP_MEM_SIZE);
    sched_ref(std::mem::offset_of!(crate::SchedulerRegisters, tmp_mem) + index * 8)
}

/// `aux_regs.d.erl_bits_state` from x19.
pub(crate) const ERL_BITS_STATE_REF: u32 = sched_ref(std::mem::offset_of!(
    crate::SchedulerRegisters,
    erl_bits_state
));
/// `f_reg_array` from x19 (`getFRef(0)`).
pub(crate) const F_REG_ARRAY_REF: u32 =
    sched_ref(std::mem::offset_of!(crate::SchedulerRegisters, f_reg_array));
/// `load_x_reg_array(to)`: `reg` for a runtime helper, the address of `getXRef(0)`.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:276-282 (load_x_reg_array), OTP-29.1.1.
pub(crate) fn load_x_reg_array(e: &mut Emitter, to: Gpr) -> Result<(), EncodeError> {
    e.add_imm(to, Gpr::x(19), x_ref(0) as u16, false)
}

/// `lea dst, [x19, #offset]` when `offset` may sit past add_imm's 12-bit reach (native-bridge
/// extra slots after the erts layout).
pub(crate) fn lea_sched_ref(e: &mut Emitter, dst: Gpr, offset: u32) -> Result<(), EncodeError> {
    if offset < 4096 {
        e.add_imm(dst, Gpr::x(19), offset as u16, false)
    } else {
        e.mov_const(dst, u64::from(offset))?;
        e.add_reg(dst, Gpr::x(19), dst, Shift::Lsl, 0)
    }
}

/// X registers arm64 keeps in machine registers (`num_register_backed_xregs`).
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:136-139, OTP-29.1.1.
pub(crate) const NUM_REGISTER_BACKED_XREGS: u32 = 6;
/// [`NUM_REGISTER_BACKED_XREGS`] as the type of an `ArgVal`'s `val`, for patterns.
pub(crate) const NUM_REGISTER_BACKED_XREGS_U64: u64 = NUM_REGISTER_BACKED_XREGS as u64;

/// Whether `arg` is an X register cached in a machine register.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1460-1469 (isRegisterBacked), OTP-29.1.1.
pub(crate) fn is_register_backed(arg: crate::common::args::ArgVal) -> bool {
    matches!(arg.untyped(), crate::common::args::ArgVal { ty: Type::XReg, val: index } if index < NUM_REGISTER_BACKED_XREGS as u64)
}

/// Selects process fields synchronized at a native/runtime boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Update(u8);

impl Update {
    /// No state synchronization (erts: an empty update set).
    pub const NONE: Self = Self(0);
    /// Synchronize the Erlang stack pointer.
    pub const STACK: Self = Self(1 << 0);
    /// Synchronize the young heap pointer.
    pub const HEAP: Self = Self(1 << 1);
    /// Synchronize reductions.
    pub const REDUCTIONS: Self = Self(1 << 2);
    /// Synchronize the six register-backed X values.
    pub const X_REGS: Self = Self(1 << 4);
    /// Reload the local `active_code_ix` from `the_active_code_index` on leave, keeping
    /// `ERTS_SAVE_CALLS_CODE_IX` (erts `Update::eCodeIndex`).
    pub const CODE_INDEX: Self = Self(1 << 5);
    /// Synchronize stack and heap pointers together.
    pub const HEAP_ALLOC: Self = Self(Self::HEAP.0 | Self::STACK.0);

    /// Combines synchronization flags.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub(crate) const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Publishes register-backed state before a runtime or scheduler call.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:459-536, OTP-29.1.1
/// Machine registers caching X0..X5.
const X_REG_CACHE: [u8; 6] = [25, 26, 27, 28, 15, 16];

/// X registers a runtime call saves and restores, paired for `stp`/`ldp`.
///
/// X4 and X5 live in the caller-saved x15/x16. As in erts, only the registers below `live` are
/// saved: with `Update::X_REGS` the callee-saved X0..X3 as well, otherwise just the fragile ones.
/// Registers at or above `live` are dead across the call, so a caller that still needs them
/// passes a larger count (erts defaults to all six).
fn cached_x_regs(live: usize, update: Update) -> impl Iterator<Item = (usize, Option<usize>)> {
    // The saved registers are the contiguous run `start..end` of the six cached ones (X0..X3
    // when `X_REGS`, then X4 and X5), so there are three pairs at most and no list is needed.
    let start = if update.contains(Update::X_REGS) {
        0
    } else {
        4
    };
    let end = live.min(6).max(start);
    let mut next = start;
    std::iter::from_fn(move || {
        if next >= end {
            return None;
        }
        let first = next;
        if first % 2 == 0 && first + 1 < end {
            next += 2;
            Some((first, Some(first + 1)))
        } else {
            next += 1;
            Some((first, None))
        }
    })
}

pub fn emit_enter_runtime(code: &mut CodeBuffer, live: usize, update: Update) {
    code.emit(|e| {
        if update.contains(Update::STACK) && update.contains(Update::HEAP) {
            e.stp(Gpr::x(23), Gpr::x(20), Gpr::x(21), process::HTOP as i16)?;
        } else {
            if update.contains(Update::STACK) {
                e.str_uoff(Gpr::x(20), Gpr::x(21), process::STOP as u32)?;
            }
            if update.contains(Update::HEAP) {
                e.str_uoff(Gpr::x(23), Gpr::x(21), process::HTOP as u32)?;
            }
        }
        if update.contains(Update::REDUCTIONS) {
            e.str_uoff(Gpr::w(22), Gpr::x(21), process::FCALLS as u32)?;
        }
        for (first, second) in cached_x_regs(live, update) {
            let offset = x_ref(first as u32);
            match second {
                Some(second) => e.stp(
                    Gpr::x(X_REG_CACHE[first]),
                    Gpr::x(X_REG_CACHE[second]),
                    Gpr::x(19),
                    offset as i16,
                )?,
                None => e.str_uoff(Gpr::x(X_REG_CACHE[first]), Gpr::x(19), offset)?,
            }
        }
        Ok(())
    });
}

/// Reloads state changed by a runtime or scheduler call.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:539-601, OTP-29.1.1
pub fn emit_leave_runtime(code: &mut CodeBuffer, live: usize, update: Update) {
    code.emit(|e| {
        if update.contains(Update::STACK) && update.contains(Update::HEAP) {
            e.ldp(Gpr::x(23), Gpr::x(20), Gpr::x(21), process::HTOP as i16)?;
        } else {
            if update.contains(Update::HEAP) {
                e.ldr_uoff(Gpr::x(23), Gpr::x(21), process::HTOP as u32)?;
            }
            if update.contains(Update::STACK) {
                e.ldr_uoff(Gpr::x(20), Gpr::x(21), process::STOP as u32)?;
            }
        }
        if update.contains(Update::REDUCTIONS) {
            e.ldr_uoff(Gpr::w(22), Gpr::x(21), process::FCALLS as u32)?;
        }
        if update.contains(Update::CODE_INDEX) {
            // Updates the local copy of the active code index, retaining save_calls if active.
            let active = &raw const crate::raw::the_active_code_index;
            e.mov_const(SUPER_TMP, active as u64)?;
            e.ldr_uoff(Gpr::w(SUPER_TMP.number), SUPER_TMP, 0)?;
            e.cmp_imm(
                Gpr::x(24),
                arinsal_term::ERTS_SAVE_CALLS_CODE_IX as u16,
                false,
            )?;
            e.csel(
                Gpr::x(24),
                Gpr::x(24),
                SUPER_TMP,
                arinsal_a64::enc::Cond::Eq,
            )?;
        }
        for (first, second) in cached_x_regs(live, update) {
            let offset = x_ref(first as u32);
            match second {
                Some(second) => e.ldp(
                    Gpr::x(X_REG_CACHE[first]),
                    Gpr::x(X_REG_CACHE[second]),
                    Gpr::x(19),
                    offset as i16,
                )?,
                None => e.ldr_uoff(Gpr::x(X_REG_CACHE[first]), Gpr::x(19), offset)?,
            }
        }
        Ok(())
    });
}
