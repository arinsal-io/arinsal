//! Closure allocation, lambda entry trampolines, and fun calls.
//! Port of erts/emulator/beam/jit/arm/instr_fun.cpp, OTP-29.1.1.

use crate::common::args::{
    ArgImmed, ArgLabel, ArgLambda, ArgRegister, ArgWord, ArgXRegister, Type,
};
use crate::common::types::{BeamModuleAssemblerCommon, type_id};
use arinsal_a64::enc::{Cond, Gpr};
use arinsal_term::{Term, atoms};

use super::beam_asm::{SUPER_TMP, TMP1};
use crate::arm::raise_frag::{enter_runtime_frame, leave_runtime_frame};
use crate::arm::rt::{self, addr};
use crate::beam_asm_global::{BeamGlobalAssembler, GlobalLabels, runtime_call};
use crate::common::process;
use crate::module::{ArgVal, BeamModuleAssembler};
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

const FUN_SUBTAG: u64 = 0x14;
const ACTIVE_CODE_IX: Gpr = Gpr::x(24);
const TMP2: Gpr = Gpr::x(9);

impl BeamModuleAssembler {
    /// Allocates a local fun with an `ArgLambda` slot resolved by the loader.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:211-251 (emit_i_make_fun3), OTP-29.1.1.
    pub fn emit_i_make_fun3(
        &mut self,
        lambda: ArgLambda,
        dst: ArgRegister,
        arity: ArgWord,
        num_free: ArgWord,
        env: &[ArgVal],
    ) {
        debug_assert_eq!(num_free.get() as usize, env.len());
        debug_assert!(arity.get() + num_free.get() < u64::from(u8::MAX));
        if let Some(relocation) =
            self.code
                .ldr_patched_constant(TMP2, Type::FunEntry as u8, lambda.get())
        {
            self.lambdas
                .entry(lambda.get() as u32)
                .or_default()
                .patches
                .push(super::module::Patch::Pool(relocation));
        }
        let header = FUN_SUBTAG | (arity.get() << FUN_HEADER_ARITY_OFFS) | (num_free.get() << 16);
        self.code.emit(|e| {
            e.mov_const(TMP1, header)?;
            e.stp(TMP1, TMP2, HTOP, 0)
        });

        let (pairs, remainder) = env.as_chunks::<2>();
        for (pair_index, &[first, second]) in pairs.iter().enumerate() {
            if pair_index % 64 == 0 {
                self.check_pending_stubs();
            }
            let (first, second) = self.load_two_sources(first, TMP1, second, TMP2);
            self.safe_stp(first, second, HTOP, 16 + pair_index as u32 * 16);
        }
        if let [source] = remainder {
            let value = self.source_reg_into(*source, SUPER_TMP);
            let offset = 16 + (env.len() as u32 - 1) * 8;
            self.code.emit(|e| e.str_uoff(value, HTOP, offset));
        }

        let destination = self.pair_destination(dst.into(), TMP1);
        self.code.emit(|e| {
            e.orr_imm(destination.reg, HTOP, 2)?;
            e.add_imm(HTOP, HTOP, (16 + num_free.get() * 8) as u16, false)
        });
        self.flush_var(destination)
    }

    /// Emits an environment-unpacking entry for a statically known lambda.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:167-205 (emit_i_lambda_trampoline),
    // OTP-29.1.1.
    pub fn emit_i_lambda_trampoline(
        &mut self,
        lambda: ArgLambda,
        lbl: ArgLabel,
        arity: ArgWord,
        num_free: ArgWord,
    ) {
        const ENV_OFFSET: i16 = 16 - 2;
        let total_arity = arity.get() as u32;
        let num_free = num_free.get() as u32;
        let fun_arity = total_arity - num_free;
        let trampoline = self.lambda_label(lambda.get() as u32);
        self.code.bind(trampoline);
        if num_free == 1 {
            let first = self.pair_destination(ArgXRegister::new(fun_arity).into(), TMP1);
            self.code.emit(|e| e.ldur(first.reg, ARG4, ENV_OFFSET));
            self.flush_var(first);
        } else if num_free >= 2 {
            self.code
                .emit(|e| e.add_imm(ARG4, ARG4, ENV_OFFSET as u16, false));
            let mut index = fun_arity;
            while index < total_arity - 1 {
                let first = self.pair_destination(ArgXRegister::new(index).into(), TMP1);
                let second = self.pair_destination(ArgXRegister::new(index + 1).into(), TMP2);
                self.code
                    .emit(|e| e.ldp_post(first.reg, second.reg, ARG4, 16));
                self.flush_vars(first, second);
                index += 2;
            }
            if index < total_arity {
                let last = self.pair_destination(ArgXRegister::new(index).into(), TMP1);
                self.code.emit(|e| e.ldr_uoff(last.reg, ARG4, 0));
                self.flush_var(last);
            }
        }
        let label = self.resolve_beam_label(lbl);
        self.code.b(label);
        self.code.mark_unreachable();
    }

    /// Calls a fun with arity taken from the `i_call_fun` operand.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:457-462 (emit_i_call_fun), OTP-29.1.1.
    pub fn emit_i_call_fun(&mut self, arity: ArgWord) {
        self.emit_i_call_fun2(
            ArgImmed::new(Term::atom(atoms::UNSAFE).word()).into(),
            arity,
            ArgVal::from(ArgXRegister::new(arity.get() as u32)).r#as(),
        )
    }

    /// Tail-calls a fun with arity taken from the `i_call_fun` operand.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:464-470 (emit_i_call_fun_last),
    // OTP-29.1.1.
    pub fn emit_i_call_fun_last(&mut self, arity: ArgWord, deallocate: ArgWord) {
        self.emit_i_call_fun2_last(
            ArgImmed::new(Term::atom(atoms::UNSAFE).word()).into(),
            arity,
            ArgVal::from(ArgXRegister::new(arity.get() as u32)).r#as(),
            deallocate,
        )
    }

    /// Calls a statically tagged lambda or dynamically resolved fun.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:402-423 (emit_i_call_fun2), OTP-29.1.1.
    pub fn emit_i_call_fun2(&mut self, tag: ArgVal, arity: ArgWord, func: ArgRegister) {
        let func = ArgVal::from(func);
        self.mov_arg_to_reg(ARG4, func);
        if tag.is_atom() {
            let header = (FUN_SUBTAG | (arity.get() << FUN_HEADER_ARITY_OFFS)) & 0xffff;
            self.code.emit(|e| e.mov_const(ARG3, header));
            let safe = tag.r#as::<ArgImmed>().get() == Term::atom(atoms::SAFE).word();
            debug_assert!(
                !safe || self.beam_file.types_fallback() || self.exact_type(func, type_id::FUN)
            );
            let target = self.emit_call_fun(self.always_one_of(func, type_id::ALWAYS_BOXED), safe);
            self.code.emit(|e| e.blr(target));
        } else {
            let trampoline = self.lambda_label(tag.r#as::<ArgLambda>().get() as u32);
            self.code.bl(trampoline);
        }
    }

    /// Deallocates the frame and tail-calls a statically tagged or dynamic fun.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:425-455 (emit_i_call_fun2_last),
    // OTP-29.1.1.
    pub fn emit_i_call_fun2_last(
        &mut self,
        tag: ArgVal,
        arity: ArgWord,
        func: ArgRegister,
        deallocate: ArgWord,
    ) {
        let func = ArgVal::from(func);
        self.mov_arg_to_reg(ARG4, func);
        if tag.is_atom() {
            let header = (FUN_SUBTAG | (arity.get() << FUN_HEADER_ARITY_OFFS)) & 0xffff;
            self.code.emit(|e| e.mov_const(ARG3, header));
            let safe = tag.r#as::<ArgImmed>().get() == Term::atom(atoms::SAFE).word();
            debug_assert!(
                !safe || self.beam_file.types_fallback() || self.exact_type(func, type_id::FUN)
            );
            let target = self.emit_call_fun(self.always_one_of(func, type_id::ALWAYS_BOXED), safe);
            self.emit_deallocate(deallocate);
            self.emit_leave_frame();
            self.code.emit(|e| e.br(target));
        } else {
            self.emit_deallocate(deallocate);
            self.emit_leave_frame();
            let trampoline = self.lambda_label(tag.r#as::<ArgLambda>().get() as u32);
            self.code.b(trampoline);
        }
        self.code.mark_unreachable();
    }

    /// Beyond erts (docs/runtime/maps-in-place-update.md): `i_call_fun2_linear Tag Arity Func
    /// Slot`, a threading site. The code is exactly `i_call_fun2`; its return address and the
    /// Y slot of its fun go to the module's site list, which the loader writes into the
    /// module's site table (`BeamCodeHeader.linear_sites`), as it writes the line table.
    pub fn emit_i_call_fun2_linear(
        &mut self,
        tag: ArgVal,
        arity: ArgWord,
        func: ArgRegister,
        slot: ArgWord,
    ) {
        self.emit_i_call_fun2(tag, arity, func);
        self.linear_site(slot);
    }

    /// Beyond erts: `i_call_fun_linear Arity Slot`, a threading site that is exactly
    /// `i_call_fun Arity`; see [`Self::emit_i_call_fun2_linear`].
    pub fn emit_i_call_fun_linear(&mut self, arity: ArgWord, slot: ArgWord) {
        self.emit_i_call_fun(arity);
        self.linear_site(slot);
    }

    /// Beyond erts (docs/runtime/maps-in-place-update.md): `i_call_fun2_entry Tag Arity Func
    /// Slot Entry`, an entry site. The code is exactly `i_call_fun2`; its return address and
    /// the Y slot of its fun go to the site table when entry site `Entry` of the module hands
    /// the fun's result on to a linear loop, which the loader knows at the end of the module.
    pub fn emit_i_call_fun2_entry(
        &mut self,
        tag: ArgVal,
        arity: ArgWord,
        func: ArgRegister,
        slot: ArgWord,
        entry: ArgWord,
    ) {
        self.emit_i_call_fun2(tag, arity, func);
        self.entry_site(slot, entry);
    }

    /// Beyond erts: `i_call_fun_entry Arity Slot Entry`, an entry site that is exactly
    /// `i_call_fun Arity`; see [`Self::emit_i_call_fun2_entry`].
    pub fn emit_i_call_fun_entry(&mut self, arity: ArgWord, slot: ArgWord, entry: ArgWord) {
        self.emit_i_call_fun(arity);
        self.entry_site(slot, entry);
    }

    /// Records the return address of the call just emitted as entry site `entry` of the
    /// module, whose fun is in Y slot `slot` (see [`Self::linear_site`]). The listing numbers
    /// it (`# entry site N`) for the trailer [`Self::confirm_entry_sites`] writes.
    fn entry_site(&mut self, slot: ArgWord, entry: ArgWord) {
        let slot = u16::try_from(slot.get()).expect("a Y slot index");
        let entry = u32::try_from(entry.get()).expect("an entry site number");
        self.entry_sites.push((self.code.offset(), slot, entry));
        if self.has_logger() {
            self.comment(&format!("entry site {entry}"));
        }
    }

    /// Records the return address of the call just emitted as a threading site whose fun is
    /// in Y slot `slot`. The `blr`/`bl` is the last instruction emitted: the return address is
    /// the offset after it, before anything (a literal pool) can be placed there.
    fn linear_site(&mut self, slot: ArgWord) {
        let slot = u16::try_from(slot.get()).expect("a Y slot index");
        self.linear_sites.push((self.code.offset(), slot));
    }

    /// Beyond erts (docs/runtime/maps-in-place-update.md): the operand of a linear fun's token
    /// test, the return address of the fun's activation (the word above its `frame` Y slots,
    /// which `emit_enter_erlang_frame` pushed), in ARG1.
    pub(crate) fn linear_update_entry(&mut self, frame: u32) {
        self.code.emit(|e| e.ldr_uoff(ARG1, E, frame * 8));
    }

    /// `i_lambda_error Dummy`: a pseudo-instruction that signals a lambda load error and
    /// never runs.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:473-475 (emit_i_lambda_error),
    // OTP-29.1.1.
    pub fn emit_i_lambda_error(&mut self, _dummy: ArgWord) {
        self.emit_nyi(c"emit_i_lambda_error")
    }

    /// Resolves the fun in ARG4 with expected header bits in ARG3, or the fun error fragment.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:349, OTP-29.1.1 (emit_call_fun).
    pub(super) fn emit_call_fun(&mut self, skip_box_test: bool, skip_header_test: bool) -> Gpr {
        let can_fail = !(skip_box_test && skip_header_test);
        let next = self.code.new_label();
        // Speculatively untag the ErlFunThing.
        self.code.emit(|e| e.and_imm(TMP2, ARG4, !7));
        if can_fail {
            // Load the error fragment into TMP1 so that any failed test lands there.
            let error = self.fragment_label(self.ga(GlobalLabels::HandleCallFunError));
            self.code.adr(TMP1, error);
        }
        // The `handle_call_fun_error` and `unloaded_fun` fragments expect the current pc in
        // ARG5 (x4); LR points elsewhere for tail calls.
        self.code.adr(ARG5, next);
        if !skip_box_test {
            // The error fragment uses the flags at the call instruction.
            self.code.emit(|e| e.tst_imm(ARG4, 1));
            self.code.b_cond(Cond::Ne, next);
        }
        if skip_header_test {
            self.code.emit(|e| e.ldr_uoff(ARG1, TMP2, 8));
        } else {
            // Header word and `ErlFunThing->entry`: boxed terms are at least two words.
            self.code.emit(|e| e.ldp(TMP2, ARG1, TMP2, 0));
            // Combined fun type and arity test.
            self.code.emit(|e| {
                e.cmp_ext(
                    ARG3,
                    arinsal_a64::enc::Extended {
                        reg: Gpr::w(9),
                        extend: arinsal_a64::enc::Extend::Uxth,
                        amount: 0,
                    },
                )
            });
            self.code.b_cond(Cond::Ne, next);
        }
        // emit_setup_dispatchable_call: `addresses[active_code_ix]` of the fun or export entry.
        self.code
            .emit(|e| e.ldr_regoff(TMP1, ARG1, ACTIVE_CODE_IX, 3));
        self.code.bind(next);
        TMP1
    }
}

const C_P: Gpr = Gpr::x(21);
const E: Gpr = Gpr::x(20);
const HTOP: Gpr = Gpr::x(23);
const SCHEDULER_REGS: Gpr = Gpr::x(19);
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const ARG5: Gpr = Gpr::x(4);
const XREG0: Gpr = Gpr::x(25);
const XREG1: Gpr = Gpr::x(26);
const TMP_MEM1: u32 = crate::arm::beam_asm::tmp_mem_ref(0);
const TMP_MEM2: u32 = crate::arm::beam_asm::tmp_mem_ref(1);
const PROCESS_FREASON: u32 = process::FREASON as u32;
const _: () = assert!(process::FVALUE == process::FREASON + 8);
/// `FUN_HEADER_ARITY_OFFS`.
const FUN_HEADER_ARITY_OFFS: u8 = 8;

impl BeamGlobalAssembler {
    /// `unloaded_fun`: the address of every code index of a fun entry without code. Entered
    /// from a `call_fun` site: ARG3 = expected header bits, ARG4 = fun, ARG5 = the call site
    /// (LR points elsewhere for tail calls).
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:34-62 (emit_unloaded_fun), OTP-29.1.1.
    pub(super) fn emit_unloaded_fun(&mut self) {
        let raise_exception_shared = self.label(GlobalLabels::RaiseExceptionShared);
        let update = Update::HEAP_ALLOC
            .union(Update::X_REGS)
            .union(Update::REDUCTIONS);
        let code = &mut self.code;
        let error = code.new_label();
        code.emit(|e| e.str_uoff(ARG5, SCHEDULER_REGS, TMP_MEM1));
        enter_runtime_frame(code);
        emit_enter_runtime(code, 6, update);
        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            e.lsr_imm(ARG3, ARG3, FUN_HEADER_ARITY_OFFS)?;
            // ARG4 has already been set.
            e.mov_reg(ARG5, ACTIVE_CODE_IX)?;
            runtime_call(e, addr(rt::beam_jit_handle_unloaded_fun as *const ()))
        });
        emit_leave_runtime(code, 6, update.union(Update::CODE_INDEX));
        leave_runtime_frame(code);
        code.cbz(ARG1, error);
        code.emit(|e| {
            // emit_setup_dispatchable_call(ARG1).
            e.ldr_regoff(TMP1, ARG1, ACTIVE_CODE_IX, 3)?;
            e.br(TMP1)
        });
        code.bind(error);
        code.emit(|e| {
            e.ldr_uoff(ARG2, SCHEDULER_REGS, TMP_MEM1)?;
            e.mov_reg(ARG4, Gpr::xzr())
        });
        code.b(raise_exception_shared);
    }

    /// `handle_call_fun_error`: raises `badfun` or `badarity` for a failed `call_fun` test.
    /// Runs on the Erlang stack with ARG3 = expected header bits, ARG4 = fun and ARG5 = the
    /// call site.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:77, OTP-29.1.1.
    pub(super) fn emit_handle_call_fun_error(&mut self) {
        let raise_exception_shared = self.label(GlobalLabels::RaiseExceptionShared);
        let garbage_collect = self.label(GlobalLabels::GarbageCollect);
        let code = &mut self.code;
        let bad_arity = code.new_label();
        let bad_fun = code.new_label();
        // emit_is_boxed(bad_fun, ARG4).
        code.tbnz(ARG4, 0, bad_fun);
        code.emit(|e| {
            // emit_boxed_val(emit_ptr_val(ARG4)): the low header byte.
            e.ldurb(Gpr::w(8), ARG4, -2)?;
            e.cmp_imm(TMP1, FUN_SUBTAG as u16, false)
        });
        code.b_cond(Cond::Eq, bad_arity);

        code.bind(bad_fun);
        code.emit(|e| {
            e.mov_const(TMP1, arinsal_term::exc::EXC_BADFUN)?;
            e.stp(TMP1, ARG4, C_P, PROCESS_FREASON as i16)?;
            e.mov_reg(ARG2, ARG5)?;
            e.mov_reg(ARG4, Gpr::xzr())
        });
        code.b(raise_exception_shared);

        code.bind(bad_arity);
        code.emit(|e| e.stp(ARG4, ARG5, SCHEDULER_REGS, TMP_MEM1 as i16));
        emit_enter_runtime(code, 6, Update::HEAP_ALLOC.union(Update::X_REGS));
        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            e.lsr_imm(ARG3, ARG3, FUN_HEADER_ARITY_OFFS)?;
            runtime_call(e, addr(rt::beam_jit_build_argument_list as *const ()))
        });
        emit_leave_runtime(code, 6, Update::HEAP_ALLOC.union(Update::X_REGS));
        code.emit(|e| {
            e.ldr_uoff(XREG0, SCHEDULER_REGS, TMP_MEM1)?;
            e.mov_reg(XREG1, ARG1)
        });
        // Create the {Fun, Args} tuple.
        let after_gc = code.new_label();
        code.emit(|e| {
            e.add_imm(
                ARG3,
                HTOP,
                ((3 + arinsal_term::s_reserved()) * 8) as u16,
                false,
            )?;
            e.cmp_reg(ARG3, E, arinsal_a64::enc::Shift::Lsl, 0)
        });
        code.b_cond(Cond::Ls, after_gc);
        code.emit(|e| e.mov_const(ARG4, 2));
        code.bl(garbage_collect);
        code.bind(after_gc);
        code.emit(|e| {
            e.add_imm(ARG1, HTOP, 2, false)?;
            // make_arityval(2).
            e.mov_const(TMP1, 2 << 6)?;
            e.str_post(TMP1, HTOP, 8)?;
            e.stp_post(XREG0, XREG1, HTOP, 16)?;
            e.mov_const(TMP1, arinsal_term::exc::EXC_BADARITY)?;
            e.stp(TMP1, ARG1, C_P, PROCESS_FREASON as i16)?;
            e.ldr_uoff(ARG2, SCHEDULER_REGS, TMP_MEM2)?;
            e.mov_reg(ARG4, Gpr::xzr())
        });
        code.b(raise_exception_shared);
    }
}
