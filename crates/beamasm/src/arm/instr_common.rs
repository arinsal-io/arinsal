//! Common BEAM instructions, including frame operations and register moves.
//!
//! Port of erts/emulator/beam/jit/arm/instr_common.cpp, OTP-29.1.1.

use super::beam_asm::{
    C_P, E, FCALLS, NUM_REGISTER_BACKED_XREGS_U64, SCHEDULER_REGS, SUPER_TMP, TMP1, TMP2 as TMP,
    XREGS, is_register_backed,
};
use super::module::BeamModuleAssembler;
use crate::beam_asm_global::GlobalLabels;
use crate::common::args::{
    ArgLabel, ArgLiteral, ArgRegister, ArgSource, ArgVal, ArgWord, ArgXRegister, ArgYRegister,
    Relation, Type,
};
use crate::common::process;
use crate::regcache::Slot;
use crate::{Update, emit_enter_runtime, emit_leave_runtime};
use arinsal_a64::enc::{Cond, Gpr, Shift, VecReg};

const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);

/// A destination of a paired load or store: a register-backed X register, or a temporary that
/// is written back to the memory slot of `slot`.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1472-1493 (Variable, init_destination),
// OTP-29.1.1.
#[derive(Clone, Copy)]
pub(super) struct PairVar {
    pub(super) reg: Gpr,
    slot: Option<Slot>,
}

impl PairVar {
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1682-1694 (memory_relation), OTP-29.1.1.
    fn memory_relation(self, other: Self) -> Relation {
        if let (Some(first), Some(second)) = (self.slot, other.slot)
            && first.base == second.base
        {
            if first.offset + 8 == second.offset {
                return Relation::Consecutive;
            }
            if first.offset == second.offset + 8 {
                return Relation::ReverseConsecutive;
            }
        }
        Relation::None
    }
}
/// Byte offset of a word from its base register for the operands that live in memory.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1461-1469 (isRegisterBacked) and
// 252-259 (getXRef), OTP-29.1.1.
fn memory_slot(arg: ArgVal) -> Option<Slot> {
    match arg.ty {
        Type::YReg => Some(Slot {
            base: E,
            offset: arg.r#as::<ArgYRegister>().get() * 8,
        }),
        Type::XReg if !is_register_backed(arg) => Some(Slot {
            base: SCHEDULER_REGS,
            offset: crate::arm::beam_asm::x_ref(arg.r#as::<ArgXRegister>().get()),
        }),
        _ => None,
    }
}

impl BeamModuleAssembler {
    /// `normal_exit`: the CP at the bottom of every process's stack (`beam_normal_exit`).
    /// The process's first function returned to it: the process exits with reason `normal`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:236-256 (emit_normal_exit),
    // OTP-29.1.1.
    pub fn emit_normal_exit(&mut self) {
        let update = Update::HEAP_ALLOC
            .union(Update::X_REGS)
            .union(Update::REDUCTIONS);
        emit_enter_runtime(&mut self.code, 6, update);
        // emit_proc_lc_unrequire / emit_proc_lc_require compile to nothing without
        // ERTS_ENABLE_LOCK_CHECK.
        self.code.emit(|e| {
            // `EXC_NORMAL` (error.h): EXC_EXIT with the `normal` index.
            e.mov_const(
                TMP1,
                arinsal_term::exc::EXC_EXIT | (1 << arinsal_term::exc::EXC_OFFSET),
            )?;
            e.str_uoff(TMP1, C_P, crate::common::process::FREASON as u32)?;
            e.strb_uoff(Gpr::wzr(), C_P, crate::common::process::ARITY as u16)?;
            e.mov_reg(ARG1, C_P)?;
            e.mov_const(
                ARG2,
                arinsal_term::Term::atom(arinsal_term::atoms::NORMAL).tagged_word(),
            )
        });
        self.fragment_call(crate::rt::addr(
            crate::raw::erts_do_exit_process as *const (),
        ));
        emit_leave_runtime(&mut self.code, 6, update);
        self.fragment_branch(self.ga(GlobalLabels::DoSchedule))
    }

    /// `continue_exit`: where an exit that yielded (`p->u.terminate`) resumes
    /// (`beam_continue_exit`).
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:258-272 (emit_continue_exit),
    // OTP-29.1.1.
    pub fn emit_continue_exit(&mut self) {
        let update = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
        emit_enter_runtime(&mut self.code, 0, update);
        self.code.emit(|e| e.mov_reg(ARG1, C_P));
        self.fragment_call(crate::rt::addr(
            crate::raw::erts_continue_exit_process as *const (),
        ));
        emit_leave_runtime(&mut self.code, 0, update);
        self.fragment_branch(self.ga(GlobalLabels::DoSchedule))
    }

    /// Loads `erts_this_node->sysname`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:701-705, OTP-29.1.1.
    pub fn emit_node(&mut self, dst: ArgRegister) {
        self.code
            .ldr_literal(TMP1, arinsal_term::erts_this_node_addr() as u64);
        let dst = self.pair_destination(dst.into(), SUPER_TMP);
        self.code.emit(|e| {
            e.ldr_uoff(TMP1, TMP1, 0)?;
            e.ldr_uoff(dst.reg, TMP1, arinsal_term::ERL_NODE_SYSNAME_OFFSET as u32)
        });
        self.flush_var(dst)
    }
    /// Records line metadata, loads the live count into `TMP1`, and aligns the next
    /// line-breakpoint trampoline so its branch can be rewritten atomically.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3203-3222 (emit_i_debug_line),
    // OTP-29.1.1.
    pub fn emit_i_debug_line(&mut self, _loc: ArgWord, _index: ArgWord, live: ArgWord) {
        // `emit_validate(Live)` only emits code in DEBUG builds.
        self.code.emit(|e| e.mov_const(Gpr::x(8), live.get()));
        self.align_code(8)
    }
    /// Reads a process-dictionary value through the process runtime.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:319-329 (`emit_i_get`), OTP-29.1.1.
    // `emit_enter_runtime<>()` is an empty update set: `get/1` does not allocate, so
    // HTOP, E, FCALLS and the callee-saved X cache are not stored or reloaded.
    pub fn emit_process_dictionary_get(
        &mut self,
        source: ArgVal,
        destination: ArgVal,
        helper: usize,
    ) {
        self.mov_arg_to_reg(Gpr::x(1), source);
        crate::emit_enter_runtime(&mut self.code, 6, crate::Update::NONE);
        self.code.emit(|e| e.mov_reg(Gpr::x(0), C_P));
        self.fragment_call(helper);
        crate::emit_leave_runtime(&mut self.code, 6, crate::Update::NONE);
        self.store_register(destination, Gpr::x(0))
    }

    /// Emits one OTP function or line coverage update.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3172 (`emit_coverage`), OTP-29.1.1.
    pub fn emit_coverage(&mut self, address: usize, flags: bool) {
        let address_reg = Gpr::x(8);
        let value_reg = Gpr::x(9);
        self.code
            .emit(|encoder| encoder.mov_const(address_reg, address as u64));
        if flags {
            if address & 0xff != 0 {
                self.code
                    .emit(|encoder| encoder.strb_uoff(address_reg, address_reg, 0));
            } else {
                self.code.emit(|encoder| encoder.mov_const(value_reg, 1));
                self.code
                    .emit(|encoder| encoder.strb_uoff(value_reg, address_reg, 0));
            }
        } else if self.coverage_lse {
            self.code.emit(|encoder| encoder.mov_const(value_reg, 1));
            self.code
                .emit(|encoder| encoder.ldaddal(value_reg, value_reg, address_reg));
        } else {
            let retry = self.code.new_label();
            self.code.bind(retry);
            self.code
                .emit(|encoder| encoder.ldaxr(value_reg, address_reg));
            self.code
                .emit(|encoder| encoder.add_imm(value_reg, value_reg, 1, false));
            self.code
                .emit(|encoder| encoder.stlxr(Gpr::w(10), value_reg, address_reg));
            self.code.cbnz(Gpr::w(10), retry);
        }
    }

    /// `erlang:yield/0`: `true` in XREG0, then a context switch through `dispatch_return`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3121-3124 (emit_i_yield),
    // OTP-29.1.1.
    pub fn emit_i_yield(&mut self) {
        let true_word = arinsal_term::Term::atom(arinsal_term::atoms::TRUE).tagged_word();
        self.code.emit(|e| e.mov_const(XREGS[0], true_word));
        self.fragment_call(self.ga(GlobalLabels::DispatchReturn))
    }
    /// Emits an unconditional local branch without changing frame or reduction state.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1127-1129, OTP-29.1.1
    pub fn jump(&mut self, target: u32) {
        let target = self.resolve_beam_label(ArgLabel::new(target));
        self.code.b(target);
        self.code.mark_unreachable();
    }

    /// Branches to a module label when an X register contains zero.
    pub fn branch_if_zero(&mut self, reg: ArgVal, target: u32) {
        let index = reg.r#as::<ArgXRegister>().get() as usize;
        let label = self.resolve_beam_label(ArgLabel::new(target));
        self.code.cbz(XREGS[index], label);
    }

    /// Branches to a module label when the supplied hardware register is zero.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1127-1129, OTP-29.1.1.
    pub fn branch_if_zero_register(&mut self, reg: Gpr, target: u32) {
        let label = self.resolve_beam_label(ArgLabel::new(target));
        self.code.cbz(reg, label);
    }

    /// Branches when the immediately preceding comparison guard failed.
    ///
    /// Comparison guards use x10 for their predicate so their X-register
    /// operands remain available on the failure edge.
    pub fn branch_if_guard_false(&mut self, target: u32) {
        let label = self.resolve_beam_label(ArgLabel::new(target));
        self.code.cbz(Gpr::x(10), label);
    }
    /// Reserves stack words for a Y frame and initializes them to nil.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:218-221, OTP-29.1.1
    pub fn allocate(&mut self, words: u32, _live: u32) {
        if words != 0 {
            let bytes = words.checked_mul(8).expect("stack allocation overflow");
            // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:738-758 (sub), OTP-29.1.1.
            if bytes < (1 << 24) {
                let low = (bytes & 0xfff) as u16;
                let high = (bytes >> 12) as u16;
                if low != 0 {
                    self.code.emit(|e| e.sub_imm(E, E, low, false));
                }
                if high != 0 {
                    self.code.emit(|e| e.sub_imm(E, E, high, true));
                }
            } else {
                self.code.emit(|e| {
                    e.mov_const(SUPER_TMP, u64::from(bytes))?;
                    e.sub_reg(E, E, SUPER_TMP, Shift::Lsl, 0)
                });
            }
        }
    }

    /// Checks stack and heap space before reserving a Y frame.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:218-221, OTP-29.1.1.
    pub fn allocate_checked(&mut self, words: u32, live: u32) {
        self.emit_stack_check(words, live);
        self.allocate(words, live)
    }

    /// Stack allocation variant with explicit nil initialization.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:218-221, OTP-29.1.1
    pub fn allocate_zero(&mut self, words: u32, _live: u32) {
        self.allocate(words, 0);
        self.init_yregs(0, words)
    }

    /// Checks stack and heap space before reserving and initializing a Y frame.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:218-221, OTP-29.1.1.
    pub fn allocate_zero_checked(&mut self, words: u32, live: u32) {
        self.emit_stack_check(words, live);
        self.allocate_zero(words, live)
    }

    /// Releases stack words.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:223-230, OTP-29.1.1
    pub fn deallocate(&mut self, words: u32) {
        if words != 0 {
            let bytes = words.checked_mul(8).expect("stack deallocation overflow");
            // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:760-780 (add), OTP-29.1.1.
            if bytes < (1 << 24) {
                let low = (bytes & 0xfff) as u16;
                let high = (bytes >> 12) as u16;
                if low != 0 {
                    self.code.emit(|e| e.add_imm(E, E, low, false));
                }
                if high != 0 {
                    self.code.emit(|e| e.add_imm(E, E, high, true));
                }
            } else {
                self.code.emit(|e| {
                    e.mov_const(SUPER_TMP, u64::from(bytes))?;
                    e.add_reg(E, E, SUPER_TMP, Shift::Lsl, 0)
                });
            }
        }
    }

    /// Removes words from the top of a frame by advancing the stack cursor.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:511-514 (emit_trim), OTP-29.1.1.
    pub fn trim(&mut self, words: u32, _remaining: u32) {
        self.trim_preserve_cache(words)
    }

    /// `move` fused with a trim: a post-index `ldr` when the source is Y0, a pre-index `str`
    /// when the destination is the first slot that survives the trim.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:559-600 (emit_move_trim), OTP-29.1.1.
    pub fn move_trim(&mut self, src: ArgVal, dst: ArgVal, words: u32) {
        let trim = words
            .checked_mul(8)
            .and_then(|bytes| i16::try_from(bytes).ok())
            .filter(|bytes| *bytes < 256);
        if src.is_y_register()
            && src.r#as::<ArgYRegister>().get() == 0
            && let Some(trim) = trim
            && let Some(trimmed) = dst.trimmed(words)
        {
            let to = self.pair_destination(trimmed, Gpr::x(8));
            self.code.emit(|e| e.ldr_post(to.reg, E, trim));
            return self.flush_var(to);
        }
        if dst.is_y_register()
            && dst.r#as::<ArgYRegister>().get() == words
            && let Some(trim) = trim
        {
            let value = self.source_reg_into(src, Gpr::x(8));
            self.code.emit(|e| e.str_pre(value, E, trim));
            return;
        }
        self.move_(src, dst);
        self.trim_preserve_cache(words)
    }

    /// Two Y moves fused with a trim: one `ldp` (post-index when the sources start at Y0) and a
    /// pre-index `str` when a destination is the first slot that survives the trim.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:521-557 (emit_move_two_trim),
    // OTP-29.1.1.
    pub fn move_two_trim(&mut self, src1: u32, dst1: ArgVal, src2: u32, dst2: ArgVal, words: u32) {
        let trim = words
            .checked_mul(8)
            .and_then(|bytes| i16::try_from(bytes).ok())
            .filter(|bytes| *bytes < 256);
        if src2 != src1 + 1 {
            self.emit_store_two_values(
                ArgVal::yreg(src1).into(),
                dst1.into(),
                ArgVal::yreg(src2).into(),
                dst2.into(),
            );
            return self.trim_preserve_cache(words);
        }
        let first = self.pair_destination(dst1, Gpr::x(8));
        let second = self.pair_destination(dst2, Gpr::x(9));
        if src1 == 0
            && let Some(trim) = trim
            && let (Some(trimmed1), Some(trimmed2)) = (dst1.trimmed(words), dst2.trimmed(words))
        {
            self.code
                .emit(|e| e.ldp_post(first.reg, second.reg, E, trim));
            let first = self.pair_destination(trimmed1, Gpr::x(8));
            let second = self.pair_destination(trimmed2, Gpr::x(9));
            return self.flush_vars(first, second);
        }
        self.safe_ldp(first.reg, second.reg, E, src1 * 8);
        if dst1.is_y_register()
            && dst1.r#as::<ArgYRegister>().get() == words
            && let Some(trim) = trim
        {
            self.flush_var(second);
            self.code.emit(|e| e.str_pre(first.reg, E, trim));
        } else if dst2.is_y_register()
            && dst2.r#as::<ArgYRegister>().get() == words
            && let Some(trim) = trim
        {
            self.flush_var(first);
            self.code.emit(|e| e.str_pre(second.reg, E, trim));
        } else {
            self.flush_vars(first, second);
            self.trim_preserve_cache(words);
        }
    }

    /// Initializes `count` consecutive Y slots starting at `first`.
    pub fn init_yregs(&mut self, first: u32, count: u32) {
        let registers: Vec<ArgVal> = (first..first.saturating_add(count))
            .map(ArgVal::yreg)
            .collect();
        self.emit_init_yregs(ArgVal::word(registers.len() as u64).r#as(), &registers);
    }

    /// Initializes Y slots: runs of four or more slots with vector stores of the all-ones
    /// word, shorter runs with `stp` and `str` of the nil immediate.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:424-508 (emit_init_yregs), OTP-29.1.1.
    pub fn emit_init_yregs(&mut self, size: ArgWord, registers: &[ArgVal]) {
        const MAX_LDP_STP_DISPLACEMENT: u32 = 0x3f;
        const MAX_LDUR_STUR_DISPLACEMENT: u32 = 0xff;
        let count = usize::try_from(size.get()).expect("Y register count fits usize");
        debug_assert_eq!(count, registers.len());
        let nil = Gpr::x(8);
        let vector = VecReg(0);
        let mut x_initialized = false;
        let mut q_initialized = false;
        let mut index = 0;
        while index < count {
            let mut first_y = registers[index].r#as::<ArgYRegister>().get();
            let mut slots = 1u32;
            while index + (slots as usize) < count {
                let current_y = registers[index + slots as usize]
                    .r#as::<ArgYRegister>()
                    .get();
                if first_y + slots != current_y {
                    break;
                }
                slots += 1;
            }
            index += slots as usize;
            while slots >= 4 && first_y.is_multiple_of(2) && first_y <= 2 * MAX_LDP_STP_DISPLACEMENT
            {
                if !q_initialized {
                    self.code.emit(|e| e.movi_2d(vector, u64::MAX));
                    q_initialized = true;
                }
                let offset = first_y_offset(first_y);
                self.code
                    .emit(|e| e.stp_q(vector, vector, E, offset as i16));
                first_y += 4;
                slots -= 4;
            }
            while slots >= 2
                && q_initialized
                && (first_y.is_multiple_of(2) || first_y * 8 <= MAX_LDUR_STUR_DISPLACEMENT)
            {
                let offset = first_y_offset(first_y);
                if offset.is_multiple_of(16) && offset / 16 <= 0xfff {
                    self.code.emit(|e| e.str_q_uoff(vector, E, offset));
                } else {
                    self.code.emit(|e| e.stur_q(vector, E, offset as i16));
                }
                first_y += 2;
                slots -= 2;
            }
            while slots >= 2 {
                if !x_initialized {
                    self.mov_value(nil, 0x3b);
                    x_initialized = true;
                }
                let offset = first_y_offset(first_y);
                if first_y <= MAX_LDP_STP_DISPLACEMENT {
                    self.code.emit(|e| e.stp(nil, nil, E, offset as i16));
                    first_y += 2;
                    slots -= 2;
                } else {
                    self.code.emit(|e| e.str_uoff(nil, E, offset));
                    first_y += 1;
                    slots -= 1;
                }
            }
            if slots == 1 {
                let offset = first_y_offset(first_y);
                if q_initialized {
                    self.code.emit(|e| e.str_d_uoff(vector, E, offset));
                } else {
                    if !x_initialized {
                        self.mov_value(nil, 0x3b);
                        x_initialized = true;
                    }
                    self.code.emit(|e| e.str_uoff(nil, E, offset));
                }
            }
        }
    }

    /// Moves a typed value between X registers, Y slots, and immediates.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1731-1743 (mov_arg), OTP-29.1.1.
    pub fn move_(&mut self, src: ArgVal, dst: ArgVal) {
        match dst.ty {
            Type::XReg if is_register_backed(dst) => {
                let to = XREGS[dst.r#as::<ArgXRegister>().get() as usize];
                let from = self.source_reg_into(src, to);
                if from != to {
                    self.preserve_cache(&[to], |this| {
                        this.code.emit(|e| e.mov_reg(to, from));
                    });
                }
                self.cache_invalidate_reg(to);
            }
            Type::YReg | Type::XReg => {
                let from = self.source_reg_into(src, SUPER_TMP);
                self.store_operand(dst, from)
            }
            _ => unreachable!("destination must be X or Y"),
        }
    }

    /// Loads any source operand (cached X, X array, Y, immediate, literal, export or label)
    /// into `dst`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1757-1762 (mov_arg(Gp, ArgVal)), OTP-29.1.1.
    pub fn mov_arg_to_reg(&mut self, dst: Gpr, src: ArgVal) {
        let reg = self.source_reg_into(src, dst);
        if reg != dst {
            self.code.emit(|e| e.mov_reg(dst, reg));
        }
    }

    /// Stores `src` into a register operand (cached X, X array or Y).
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1764-1767 (mov_arg(ArgVal, Gp)), OTP-29.1.1.
    pub fn mov_reg_to_arg(&mut self, dst: ArgVal, src: Gpr) {
        self.store_operand(dst, src)
    }

    /// Parallel move of two values: both sources are read before either destination is
    /// written (`load_two_xregs x10 x11 x11 x0` must read the old X11).
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:602-630 (emit_store_two_values,
    // emit_load_two_xregs), OTP-29.1.1.
    pub fn emit_store_two_values(
        &mut self,
        src1: ArgSource,
        dst1: ArgRegister,
        src2: ArgSource,
        dst2: ArgRegister,
    ) {
        let (src1, dst1, src2, dst2): (ArgVal, ArgVal, ArgVal, ArgVal) =
            (src1.into(), dst1.into(), src2.into(), dst2.into());
        if let (Some(slot1), Some(slot2)) = (memory_slot(dst1), memory_slot(dst2)) {
            let (first, second) = self.load_two_sources(src1, Gpr::x(8), src2, Gpr::x(9));
            let first = PairVar {
                reg: first,
                slot: Some(slot1),
            };
            let second = PairVar {
                reg: second,
                slot: Some(slot2),
            };
            return self.flush_vars(first, second);
        }
        self.mov_arg_to_reg(TMP, src1);
        self.mov_arg_to_reg(Gpr::x(10), src2);
        self.store_operand(dst1, TMP);
        self.store_operand(dst2, Gpr::x(10))
    }

    /// Picks the register a destination is computed in: the register itself for a
    /// register-backed X register, `tmp` for one that lives in memory.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1482-1493 (init_destination), OTP-29.1.1.
    pub(super) fn pair_destination(&self, dst: ArgVal, tmp: Gpr) -> PairVar {
        match dst.ty {
            Type::XReg if is_register_backed(dst) => PairVar {
                reg: XREGS[dst.r#as::<ArgXRegister>().get() as usize],
                slot: None,
            },
            Type::YReg | Type::XReg => PairVar {
                reg: tmp,
                slot: Some(memory_slot(dst).expect("destination lives in memory")),
            },
            _ => unreachable!("destination must be an X or Y register"),
        }
    }

    /// Writes a destination back to memory when it does not live in a register.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1667-1673 (flush_var), OTP-29.1.1.
    pub(super) fn flush_var(&mut self, var: PairVar) {
        if let Some(slot) = var.slot {
            self.str_cache(var.reg, slot);
        } else {
            self.cache_invalidate_reg(var.reg);
        }
    }

    /// Writes two destinations back to memory, as one `stp` when their slots are adjacent.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1696-1714 (flush_vars), OTP-29.1.1.
    pub(super) fn flush_vars(&mut self, first: PairVar, second: PairVar) {
        match first.memory_relation(second) {
            Relation::Consecutive => {
                let slot = first.slot.expect("consecutive memory slots");
                self.stp_cache(first.reg, second.reg, slot.base, slot.offset);
            }
            Relation::ReverseConsecutive => {
                let slot = second.slot.expect("consecutive memory slots");
                self.stp_cache(second.reg, first.reg, slot.base, slot.offset);
            }
            Relation::None => {
                self.flush_var(first);
                self.flush_var(second);
            }
        }
    }

    /// Writes three destinations back, preferring a pair that includes the third slot.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1716-1729 (flush_vars), OTP-29.1.1.
    pub(super) fn flush_three_vars(&mut self, first: PairVar, second: PairVar, third: PairVar) {
        if second.memory_relation(third) != Relation::None {
            self.flush_vars(second, third);
            self.flush_var(first);
        } else if first.memory_relation(third) != Relation::None {
            self.flush_vars(first, third);
            self.flush_var(second);
        } else {
            self.flush_vars(first, second);
            self.flush_var(third);
        }
    }
    /// Materializes a byte address beyond the load/store displacement range.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1809-1826,1872-1896, OTP-29.1.1.
    fn far_address(&mut self, base: Gpr, offset: u32) -> Gpr {
        self.add(SUPER_TMP, base, u64::from(offset));
        SUPER_TMP
    }

    /// Adds a nonnegative immediate with the ARM assembler's split displacement encoding.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:760-780, OTP-29.1.1.
    pub(super) fn add(&mut self, to: Gpr, src: Gpr, value: u64) {
        let mut src = src;
        if value == 0 {
            if to != src {
                self.code.emit(|e| e.mov_reg(to, src));
            }
        } else if value < (1 << 24) {
            let low = (value & 0xfff) as u16;
            let high = (value >> 12) as u16;
            if low != 0 {
                self.code.emit(|e| e.add_imm(to, src, low, false));
                src = to;
            }
            if high != 0 {
                self.code.emit(|e| e.add_imm(to, src, high, true));
            }
        } else {
            self.code.emit(|e| {
                e.mov_const(SUPER_TMP, value)?;
                e.add_reg(to, src, SUPER_TMP, Shift::Lsl, 0)
            });
        }
    }

    /// Loads two consecutive words, as one `ldp` when the offset is in its range.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1872-1896 (safe_ldp), OTP-29.1.1.
    pub(super) fn safe_ldp(&mut self, first: Gpr, second: Gpr, base: Gpr, offset: u32) {
        if offset <= 8 * 0x3F {
            self.preserve_cache(&[first, second], |this| {
                this.code
                    .emit(|e| e.ldp(first, second, base, offset as i16));
            });
        } else if offset < 8 * 0xFFF {
            self.code.emit(|e| {
                e.ldr_uoff(first, base, offset)?;
                e.ldr_uoff(second, base, offset + 8)
            });
        } else {
            let address = self.far_address(base, offset);
            self.code.emit(|e| e.ldp(first, second, address, 0));
        }
    }

    /// Stores two consecutive words, as one `stp` when the offset is in its range.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1809-1826 (safe_stp), OTP-29.1.1.
    pub(super) fn safe_stp(&mut self, first: Gpr, second: Gpr, base: Gpr, offset: u32) {
        if offset <= 8 * 0x3F {
            self.code
                .emit(|e| e.stp(first, second, base, offset as i16));
        } else if offset < 8 * 0xFFF {
            self.code.emit(|e| {
                e.str_uoff(first, base, offset)?;
                e.str_uoff(second, base, offset + 8)
            });
        } else {
            let address = self.far_address(base, offset);
            self.code.emit(|e| e.stp(first, second, address, 0));
        }
    }

    /// Loads two consecutive memory words into two distinct X registers with one `ldp`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:616-630 (emit_load_two_xregs),
    // OTP-29.1.1.
    pub fn emit_load_two_xregs(
        &mut self,
        src1: ArgRegister,
        dst1: ArgXRegister,
        src2: ArgRegister,
        dst2: ArgXRegister,
    ) {
        let (src1, dst1, src2, dst2): (ArgVal, ArgVal, ArgVal, ArgVal) =
            (src1.into(), dst1.into(), src2.into(), dst2.into());
        let (
            Some(Slot { base, offset }),
            Some(Slot {
                base: base2,
                offset: offset2,
            }),
        ) = (memory_slot(src1), memory_slot(src2))
        else {
            unreachable!("load_two_xregs sources must be memory words")
        };
        debug_assert!(
            !(base != base2 || offset + 8 != offset2),
            "load_two_xregs sources must be consecutive"
        );
        let first = self.pair_destination(dst1, TMP);
        let second = self.pair_destination(dst2, Gpr::x(10));
        self.safe_ldp(first.reg, second.reg, base, offset);
        self.flush_vars(first, second)
    }

    /// Loads an operand into any register: the cached register of a memory operand when the
    /// cache holds it and the emitter does not write that register (`avoid`), otherwise `tmp`.
    ///
    /// The result must be consumed without writing a register outside `avoid` first.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1575-1584 (load_source without a tmp),
    // OTP-29.1.1.
    pub(super) fn load_source_any(&mut self, src: ArgVal, tmp: Gpr, avoid: &[Gpr]) -> Gpr {
        if let Some(slot) = memory_slot(src)
            && let Some(reg) = self.cache_find(slot)
            && !avoid.contains(&reg)
        {
            self.ldr_cached(reg, slot);
            return reg;
        }
        self.source_reg_into(src, tmp)
    }

    /// Loads an unsigned term word with `mov` if it fits 32 bits, otherwise from the literal pool.
    /// The register cache survives except for `dst`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1498-1553 (load_source for literals,
    // immediates and words), OTP-29.1.1.
    pub(super) fn mov_value(&mut self, dst: Gpr, value: u64) {
        self.preserve_cache(&[dst], |this| {
            if value == 0 {
                this.code.emit(|e| e.mov_reg(dst, Gpr::xzr()));
            } else if u32::try_from(value).is_ok() {
                this.code.emit(|e| e.mov_const(dst, value));
            } else {
                this.code.ldr_literal(dst, value);
            }
        });
    }

    /// Loads two operands into `tmp1` and `tmp2`, with one `ldp` when both live in consecutive
    /// memory slots, in either order.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1586-1604 (load_sources), OTP-29.1.1.
    pub(super) fn load_two_sources(
        &mut self,
        src1: ArgVal,
        tmp1: Gpr,
        src2: ArgVal,
        tmp2: Gpr,
    ) -> (Gpr, Gpr) {
        if let (
            Some(Slot {
                base: base1,
                offset: offset1,
            }),
            Some(Slot {
                base: base2,
                offset: offset2,
            }),
        ) = (memory_slot(src1), memory_slot(src2))
            && base1 == base2
        {
            if offset1 + 8 == offset2 {
                self.safe_ldp(tmp1, tmp2, base1, offset1);
                return (tmp1, tmp2);
            } else if offset2 + 8 == offset1 {
                self.safe_ldp(tmp2, tmp1, base1, offset2);
                return (tmp1, tmp2);
            }
        }
        let first = self.source_reg_into(src1, tmp1);
        let second = self.source_reg_into(src2, tmp2);
        (first, second)
    }

    /// Calls the process-wide `garbage_collect` fragment.
    ///
    /// ARG3 (x2) holds `HTOP` plus the bytes the check needed, ARG4 (x3) the live X count.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:150-157 (emit_gc_test:
    // `fragment_call(ga->get_garbage_collect())`), OTP-29.1.1.
    pub(super) fn gc_fragment_call(&mut self) {
        let garbage_collect = self.ga(GlobalLabels::GarbageCollect);
        debug_assert!(
            garbage_collect != 0,
            "heap check needs the process-wide garbage_collect fragment"
        );
        self.fragment_call(garbage_collect)
    }
    /// Like [`Self::source_reg`], but materializes memory and immediate operands in `scratch`
    /// so that two operands can be live at once.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1504-1548 (load_source), OTP-29.1.1.
    pub(super) fn source_reg_into(&mut self, src: ArgVal, scratch: Gpr) -> Gpr {
        match src.ty {
            Type::XReg if is_register_backed(src) => {
                let reg = XREGS[src.r#as::<ArgXRegister>().get() as usize];
                // The caller may overwrite the register it is handed.
                self.cache_invalidate_reg(reg);
                reg
            }
            // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:252-259
            // (getXRef), OTP-29.1.1.
            Type::XReg => {
                let offset = crate::arm::beam_asm::x_ref(src.r#as::<ArgXRegister>().get());
                self.ldr_cached(
                    scratch,
                    crate::regcache::Slot {
                        base: SCHEDULER_REGS,
                        offset,
                    },
                );
                scratch
            }
            Type::YReg => {
                let offset = src.r#as::<ArgYRegister>().get() * 8;
                self.ldr_cached(scratch, crate::regcache::Slot { base: E, offset });
                scratch
            }
            // `mov_arg`: `isImmed()` and `isWord()` are both `mov_imm`.
            Type::Immediate | Type::Word => {
                self.mov_value(scratch, src.val);
                scratch
            }
            Type::Literal => {
                self.load_literal(scratch, src.r#as::<ArgLiteral>().get());
                scratch
            }
            // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:955-958, OTP-29.1.1.
            Type::BytePtr => {
                let index = src.val;
                self.preserve_cache(&[scratch], |this| {
                    let ldr = this.code.offset();
                    if let Some(relocation) =
                        this.code
                            .ldr_patched_constant(scratch, Type::BytePtr as u8, index)
                    {
                        this.strings.push((index, relocation, ldr));
                    }
                });
                scratch
            }
            // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:968-972 (emit_constant,
            // `ArgVal::Type::Export`), OTP-29.1.1: the pool word receives the `Export *` of
            // the import entry from `patchImport`.
            Type::Export => {
                let index = src.val as u32;
                self.preserve_cache(&[scratch], |this| this.load_import(scratch, index));
                scratch
            }
            // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:948-949 (emit_constant,
            // `value.isLabel()`), OTP-29.1.1: the pool word holds the label's address.
            Type::Label => {
                let label = self.resolve_beam_label(src.r#as());
                self.preserve_cache(&[scratch], |this| {
                    this.code.ldr_label_constant(scratch, label);
                });
                scratch
            }
            _ => unreachable!("invalid move source"),
        }
    }

    /// `init_destination`: the cached register of an X destination, otherwise `scratch`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1479-1491, OTP-29.1.1.
    pub(super) fn init_destination(&self, dst: ArgVal, scratch: Gpr) -> Gpr {
        if is_register_backed(dst) {
            XREGS[dst.r#as::<ArgXRegister>().get() as usize]
        } else {
            scratch
        }
    }
    /// Swaps two X/Y register values, including mixed register pairs.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:632-648 (emit_swap), OTP-29.1.1
    pub fn swap(&mut self, left: ArgVal, right: ArgVal) {
        let left = self.register_value(left);
        let right = self.register_value(right);
        if let ArgVal {
            ty: Type::XReg,
            val: index @ 0..NUM_REGISTER_BACKED_XREGS_U64,
        } = left
        {
            let register = XREGS[index as usize];
            self.load_register(right, TMP);
            self.store_register(right, register);
            self.code.emit(|e| e.mov_reg(register, TMP));
            return;
        }
        if is_register_backed(right) {
            return self.swap(right, left);
        }
        let second_tmp = Gpr::x(10);
        let left_slot = memory_slot(left);
        let right_slot = memory_slot(right);
        match (left_slot, right_slot) {
            (
                Some(Slot {
                    base: base1,
                    offset: offset1,
                }),
                Some(Slot {
                    base: base2,
                    offset: offset2,
                }),
            ) if base1 == base2 => {
                if offset1 + 8 == offset2 {
                    self.safe_ldp(TMP, second_tmp, base1, offset1);
                } else if offset1 == offset2 + 8 {
                    self.safe_ldp(second_tmp, TMP, base1, offset2);
                } else {
                    self.load_register(left, TMP);
                    self.load_register(right, second_tmp);
                }
            }
            _ => {
                self.load_register(left, TMP);
                self.load_register(right, second_tmp);
            }
        }
        let into_right = PairVar {
            reg: TMP,
            slot: right_slot,
        };
        let into_left = PairVar {
            reg: second_tmp,
            slot: left_slot,
        };
        self.flush_vars(into_right, into_left)
    }

    fn register_value(&self, arg: ArgVal) -> ArgVal {
        let arg = arg.untyped();
        match arg {
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i < 6 => arg,
            ArgVal { ty: Type::YReg, .. } => arg,
            ArgVal {
                ty: Type::XReg,
                val: i,
            } if i < 1024 => arg,
            _ => unreachable!("swap operands must be X or Y registers"),
        }
    }

    fn load_register(&mut self, src: ArgVal, dst: Gpr) {
        self.load_operand(src, dst)
    }

    pub(super) fn store_register(&mut self, dst: ArgVal, src: Gpr) {
        self.store_operand(dst, src)
    }

    /// Loads an X register (cached or in the scheduler register array) or a Y slot into `dst`.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:252-276 (getXRef, getYRef), OTP-29.1.1.
    pub(super) fn load_operand(&mut self, src: ArgVal, dst: Gpr) {
        match src.ty {
            Type::XReg if is_register_backed(src) => {
                let reg = XREGS[src.r#as::<ArgXRegister>().get() as usize];
                if dst != reg {
                    self.preserve_cache(&[dst], |this| {
                        this.code.emit(|e| e.mov_reg(dst, reg));
                    });
                }
            }
            Type::XReg => {
                self.ldr_cached(
                    dst,
                    crate::regcache::Slot {
                        base: SCHEDULER_REGS,
                        offset: crate::arm::beam_asm::x_ref(src.r#as::<ArgXRegister>().get()),
                    },
                );
            }
            Type::YReg => {
                let offset = src.r#as::<ArgYRegister>().get() * 8;
                self.ldr_cached(dst, crate::regcache::Slot { base: E, offset });
            }
            _ => {
                unreachable!("operand must be an X or Y register")
            }
        }
    }

    /// Stores `src` into an X register (cached or in the scheduler register array) or a Y slot.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:252-276 (getXRef, getYRef), OTP-29.1.1.
    pub(super) fn store_operand(&mut self, dst: ArgVal, src: Gpr) {
        match dst.ty {
            Type::XReg if is_register_backed(dst) => {
                let target = XREGS[dst.r#as::<ArgXRegister>().get() as usize];
                if src != target {
                    self.preserve_cache(&[target], |this| {
                        this.code.emit(|e| e.mov_reg(target, src));
                    });
                }
            }
            Type::XReg => {
                self.str_cache(
                    src,
                    crate::regcache::Slot {
                        base: SCHEDULER_REGS,
                        offset: crate::arm::beam_asm::x_ref(dst.r#as::<ArgXRegister>().get()),
                    },
                );
            }
            Type::YReg => {
                let offset = dst.r#as::<ArgYRegister>().get() * 8;
                self.str_cache(src, crate::regcache::Slot { base: E, offset });
            }
            _ => {
                unreachable!("destination must be an X or Y register")
            }
        }
    }
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3168-3170 (emit_mark_unreachable),
    // OTP-29.1.1.
    pub fn emit_mark_unreachable(&mut self) {
        self.code.mark_unreachable();
    }
    /// `emit_validate(Arity)` only emits code in DEBUG builds.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:202-204 (emit_i_validate), OTP-29.1.1.
    pub fn emit_i_validate(&mut self, _arity: ArgWord) {}

    /// `i_test_yield`: the reduction test of a function prologue, right after its breakpoint
    /// trampoline; out of reductions, `i_test_yield_shared` switches out with the function's
    /// entry in ARG3.
    ///
    /// Beyond erts: in a module that can load NIFs the test ends at `NIFABLE_BODY_OFFSET`. It
    /// branches to the body instead of the yield, so it runs as many instructions.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3097-3119 (emit_i_test_yield),
    // OTP-29.1.1.
    pub fn emit_i_test_yield(&mut self) {
        let current = self.current_label.expect("i_test_yield outside a function");
        debug_assert_eq!(
            self.code
                .label_offset(current)
                .map(|entry| self.code.offset() - entry),
            Some(crate::beam_asm_global::FUNC_PROLOGUE_SIZE)
        );
        self.code.adr(Gpr::x(2), current);
        if arinsal_alloc::erts_alcu_enable_code_atags() {
            // Point-of-origin allocation tags improve when `c_p->i` is updated often.
            self.code
                .emit(|e| e.str_uoff(Gpr::x(2), C_P, process::I as u32));
        }
        self.code.emit(|e| e.subs_imm(FCALLS, FCALLS, 1, false));
        if self.may_load_nif {
            // The body starts behind the stub `load_nif` copies here (`NIFABLE_BODY_OFFSET`).
            let body = self.code.new_label();
            self.code.b_cond(Cond::Gt, body);
            self.fragment_branch(self.ga(GlobalLabels::ITestYieldNifableShared));
            let entry = self.code.label_offset(current).expect("function entry");
            while self.code.offset() - entry < crate::common::beam_asm_h::NIFABLE_BODY_OFFSET {
                self.code.emit(|e| {
                    e.nop();
                    Ok(())
                });
            }
            debug_assert_eq!(
                self.code.offset() - entry,
                crate::common::beam_asm_h::NIFABLE_BODY_OFFSET
            );
            self.code.bind(body);
        } else {
            self.fragment_branch_cond(Cond::Le, self.ga(GlobalLabels::ITestYieldShared))
        }
    }

    /// `emit_error(SYSTEM_LIMIT)`: `c_p->freason`, then the shared raise.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_system_limit_body,
    // emit_error), OTP-29.1.1.
    pub fn emit_system_limit_body(&mut self) {
        self.code.emit(|e| {
            e.mov_const(TMP1, crate::exc::EXC_SYSTEM_LIMIT)?;
            e.str_uoff(TMP1, C_P, process::FREASON as u32)
        });
        self.branch_error();
        self.code.mark_unreachable();
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:218-221 (emit_allocate), OTP-29.1.1.
    pub fn emit_allocate(&mut self, need_stack: ArgWord, live: ArgWord) {
        let need_stack = u32::try_from(need_stack.get()).expect("stack size fits u32");
        let live = u32::try_from(live.get()).expect("live count fits u32");
        self.allocate_checked(need_stack, live)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:223-225 (emit_deallocate), OTP-29.1.1.
    pub fn emit_deallocate(&mut self, deallocate: ArgWord) {
        self.deallocate(u32::try_from(deallocate.get()).expect("stack size fits u32"))
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:511-514 (emit_trim), OTP-29.1.1.
    pub fn emit_trim(&mut self, words: ArgWord, _remaining: ArgWord) {
        self.trim_preserve_cache(u32::try_from(words.get()).expect("stack size fits u32"))
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_move), OTP-29.1.1.
    pub fn emit_i_move(&mut self, src: ArgSource, dst: ArgRegister) {
        self.move_(src.into(), dst.into())
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:568-600 (emit_move_trim), OTP-29.1.1.
    pub fn emit_move_trim(&mut self, src: ArgSource, dst: ArgRegister, words: ArgWord) {
        self.move_trim(
            src.into(),
            dst.into(),
            u32::try_from(words.get()).expect("stack size fits u32"),
        )
    }

    /// Both Y sources are read before either destination is written, then the frame is
    /// trimmed.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:521-566 (emit_move_two_trim), OTP-29.1.1.
    pub fn emit_move_two_trim(
        &mut self,
        src1: ArgYRegister,
        dst1: ArgRegister,
        src2: ArgYRegister,
        dst2: ArgRegister,
        words: ArgWord,
    ) {
        self.move_two_trim(
            src1.get(),
            dst1.into(),
            src2.get(),
            dst2.into(),
            u32::try_from(words.get()).expect("stack size fits u32"),
        )
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_swap), OTP-29.1.1.
    pub fn emit_swap(&mut self, r1: ArgRegister, r2: ArgRegister) {
        self.swap(r1.into(), r2.into())
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:650-662, OTP-29.1.1.
    pub fn emit_swap2(&mut self, r1: ArgRegister, r2: ArgRegister, r3: ArgRegister) {
        let (r1, r2, r3) = (r1.into(), r2.into(), r3.into());
        let (a, b) = self.load_two_sources(r1, TMP1, r2, TMP);
        let c = self.source_reg_into(r3, Gpr::x(10));
        let tmp = Gpr::x(11);
        self.preserve_cache(&[tmp, a, b, c], |this| {
            this.mov_var(tmp, a);
            this.mov_var(a, b);
            this.mov_var(b, c);
            this.mov_var(c, tmp);
        });
        self.flush_three_vars(
            self.pair_destination(r1, a),
            self.pair_destination(r2, b),
            self.pair_destination(r3, c),
        );
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:664-679, OTP-29.1.1.
    pub fn emit_swap3(
        &mut self,
        r1: ArgRegister,
        r2: ArgRegister,
        r3: ArgRegister,
        r4: ArgRegister,
    ) {
        let (r1, r2, r3, r4) = (r1.into(), r2.into(), r3.into(), r4.into());
        let (a, b) = self.load_two_sources(r1, TMP1, r2, TMP);
        let (c, d) = self.load_two_sources(r3, Gpr::x(10), r4, Gpr::x(11));
        let tmp = Gpr::x(12);
        self.preserve_cache(&[tmp, a, b, c, d], |this| {
            this.mov_var(tmp, a);
            this.mov_var(a, b);
            this.mov_var(b, c);
            this.mov_var(c, d);
            this.mov_var(d, tmp);
        });
        self.flush_three_vars(
            self.pair_destination(r1, a),
            self.pair_destination(r2, b),
            self.pair_destination(r3, c),
        );
        self.flush_var(self.pair_destination(r4, d));
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:681-699, OTP-29.1.1.
    pub fn emit_swap4(
        &mut self,
        r1: ArgRegister,
        r2: ArgRegister,
        r3: ArgRegister,
        r4: ArgRegister,
        r5: ArgRegister,
    ) {
        let (r1, r2, r3, r4, r5) = (r1.into(), r2.into(), r3.into(), r4.into(), r5.into());
        let (a, b) = self.load_two_sources(r1, TMP1, r2, TMP);
        let (c, d) = self.load_two_sources(r3, Gpr::x(10), r4, Gpr::x(11));
        let e = self.source_reg_into(r5, Gpr::x(12));
        let tmp = Gpr::x(13);
        self.preserve_cache(&[tmp, a, b, c, d, e], |this| {
            this.mov_var(tmp, a);
            this.mov_var(a, b);
            this.mov_var(b, c);
            this.mov_var(c, d);
            this.mov_var(d, e);
            this.mov_var(e, tmp);
        });
        self.flush_three_vars(
            self.pair_destination(r1, a),
            self.pair_destination(r2, b),
            self.pair_destination(r3, c),
        );
        self.flush_vars(self.pair_destination(r4, d), self.pair_destination(r5, e));
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:378-388 (emit_i_get_tuple_element),
    // OTP-29.1.1.
    pub fn emit_i_get_tuple_element(&mut self, src: ArgSource, element: ArgWord, dst: ArgRegister) {
        self.emit_get_tuple_element(src, element, dst)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_get), OTP-29.1.1.
    pub fn emit_i_get(&mut self, src: ArgSource, dst: ArgRegister) {
        let dst: ArgVal = dst.into();
        self.mov_arg_to_reg(Gpr::x(1), src.into());
        crate::emit_enter_runtime(&mut self.code, 6, crate::Update::NONE);
        self.code.emit(|e| e.mov_reg(Gpr::x(0), C_P));
        self.fragment_call(crate::rt::addr(crate::raw::erts_pd_hash_get as *const ()));
        crate::emit_leave_runtime(&mut self.code, 6, crate::Update::NONE);
        self.store_register(dst, Gpr::x(0))
    }

    /// `erts_pd_hash_get_with_hx(c_p, Hash, Src)`: the loader computed the key's hash.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:333-348 (emit_i_get_hash), OTP-29.1.1.
    pub fn emit_i_get_hash(&mut self, src: ArgVal, hash: ArgWord, dst: ArgRegister) {
        let dst: ArgVal = dst.into();
        self.mov_value(Gpr::x(1), hash.get());
        self.mov_arg_to_reg(Gpr::x(2), src);
        crate::emit_enter_runtime(&mut self.code, 6, crate::Update::NONE);
        self.code.emit(|e| e.mov_reg(Gpr::x(0), C_P));
        self.fragment_call(crate::rt::addr(
            crate::raw::erts_pd_hash_get_with_hx as *const (),
        ));
        crate::emit_leave_runtime(&mut self.code, 6, crate::Update::NONE);
        self.store_register(dst, Gpr::x(0))
    }
}

fn first_y_offset(index: u32) -> u32 {
    index * 8
}
