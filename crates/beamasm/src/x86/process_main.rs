//! Port of erts/emulator/beam/jit/x86/process_main.cpp (emit_process_main), OTP-29.1.1: the
//! scheduler thread's loop. `process_main(esdp)` allocates `ErtsSchedulerRegisters` on its own
//! C stack, then loops over `erts_schedule` and `jmp c_p->i`; native code comes back through
//! `context_switch`, `context_switch_simplified` and `do_schedule`, which lead back to
//! `schedule_next`. A process that returns from its first function returns to the
//! `beam_normal_exit` CP erl_create_process put at its stack bottom, which goes to
//! `do_schedule` too.
//!
//! Deviation (Step D of the generated_process_main plan): between `copy_in_registers` /
//! `REDS_IN` and `jmp c_p->i` the loop calls the Rust slice (`arinsal_slice_step`), which
//! prepares the entry or ends the slice in Rust; an ended slice takes erts'
//! `context_switch_simplified` tail (`reds_used`, `copy_out_registers`) into
//! `schedule_next`. The schedule-out half is erts': `context_switch*` and `do_schedule` go
//! to `schedule_next`, and `erts_schedule` reads the outcome from `p->state`.

use arinsal_x64::enc::{CondCode, Mem, byte_ptr, dword_ptr, qword_ptr};

use super::beam_asm::register::{
    ACTIVE_CODE_IX, ARG1, ARG1D, ARG2, ARG3, ARG3D, C_P, E, FCALLS, REGISTERS, RET, RETD,
};
use super::beam_asm::{
    AsmError, ERTS_SAVE_CALLS_CODE_IX, Update, get_scheduler_reg_ref, process, process_ref,
};
use super::beam_asm_global::{BeamGlobalAssembler, GlobalLabels};
use super::rt::addr;
pub use super::rt::copy_out_registers;
use crate::{SchedulerRegisters, X_REG_ARRAY_OFFSET};

pub use crate::common::process_offsets::ERTS_PSFLG_EXITING;

/// `ERTS_CACHE_LINE_SIZE`.
const CACHE_LINE_SIZE: i64 = 64;

/// `ERTS_PSD_SAVED_CALLS_BUF` (erl_process.h).
const ERTS_PSD_SAVED_CALLS_BUF: u64 = 1;

impl BeamGlobalAssembler {
    /// `process_main(esdp)`: binds the `context_switch`, `context_switch_simplified` and
    /// `do_schedule` labels.
    ///
    /// Called (System V) with `ARG1` = `&esdp->registers`; never returns.
    // Port of erts/emulator/beam/jit/x86/process_main.cpp:53-353 (emit_process_main),
    // OTP-29.1.1.
    pub(crate) fn emit_process_main(&mut self) -> Result<(), AsmError> {
        let context_switch_local = self.asm.new_label();
        let context_switch_simplified_local = self.asm.new_label();
        let do_schedule_local = self.asm.new_label();
        let schedule_next = self.asm.new_label();
        let slice_ended = self.asm.new_label();
        let process_exit = self.label(GlobalLabels::ProcessExit);
        let dispatch_nif = self.label(GlobalLabels::DispatchNif);
        let dispatch_bif = self.label(GlobalLabels::DispatchBif);
        let state = dword_ptr(C_P, self.offsets.state as i32);
        let def_arg_reg5 = qword_ptr(C_P, self.offsets.def_arg_reg5 as i32);
        let start_time =
            get_scheduler_reg_ref(core::mem::offset_of!(SchedulerRegisters, start_time), 8);
        let start_time_i =
            get_scheduler_reg_ref(core::mem::offset_of!(SchedulerRegisters, start_time_i), 8);
        let a = &mut self.asm;

        // Allocate the register structure on the stack to allow computing the runtime stack
        // address from it, greatly reducing the cost of stack swapping.
        let size = core::mem::size_of::<SchedulerRegisters>() as i64;
        a.emit(|e| e.sub_ri(E, size + CACHE_LINE_SIZE))?;
        a.emit(|e| e.and_ri(E, !(CACHE_LINE_SIZE - 1)))?;
        a.emit(|e| e.mov_mr(qword_ptr(ARG1, 0), E))?;
        // Center `registers` at the base of x_reg_array so we can use negative 8-bit
        // displacement to address the commonly used aux_regs.
        a.emit(|e| e.lea(REGISTERS, qword_ptr(E, X_REG_ARRAY_OFFSET as i32)))?;
        // Port of erts/emulator/beam/jit/x86/process_main.cpp:108-109: zero the long_schedule
        // timestamps.
        a.emit(|e| e.mov_mi(start_time_i, 0))?;
        a.emit(|e| e.mov_mi(start_time, 0))?;
        a.mov_imm(C_P, 0)?;
        a.mov_imm(FCALLS, 0)?;
        a.mov_imm(ARG3, 0)?;
        a.jmp(schedule_next)?;

        a.bind(do_schedule_local)?;
        // Deviation: erts computes reds_used and jumps to schedule_next without
        // copy_out_registers (every do_schedule site left `c_p->arity` = 0). Arinsal's
        // copy_out_registers also ends the X file's attachment to `esdp->registers`
        // (`XRegs::copy_out`), which copy_in_registers asserts at the next schedule-in.
        a.jmp(slice_ended)?;

        a.bind(context_switch_local)?;
        // Context switch, unknown arity/MFA.
        {
            let mfa_size = core::mem::size_of::<arinsal_term::ErtsCodeMfa>() as i32;
            let arity_offset =
                core::mem::offset_of!(arinsal_term::ErtsCodeMfa, arity) as i32 - mfa_size;
            a.emit(|e| e.movzx_rm(ARG1D, byte_ptr(ARG3, arity_offset)))?;
            a.emit(|e| e.mov_mr(process_ref(process::ARITY, 1), ARG1.r8()))?;
            a.emit(|e| e.lea(ARG1, qword_ptr(ARG3, -mfa_size)))?;
            a.emit(|e| e.mov_mr(process_ref(process::CURRENT, 8), ARG1))?;
        }

        a.bind(context_switch_simplified_local)?;
        // Context switch, known arity and MFA.
        {
            let not_exiting = a.new_label();
            // ERLANG_FRAME_POINTERS: kill the current frame pointer to avoid confusing `perf`.
            #[cfg(target_os = "linux")]
            {
                use super::beam_asm::register::FRAME_POINTER;
                a.emit(|e| e.sub_rr(FRAME_POINTER, FRAME_POINTER))?;
            }
            a.emit(|e| e.mov_mr(process_ref(process::I, 8), ARG3))?;
            a.emit(|e| e.mov_rm(ARG1D, state))?;
            a.emit(|e| e.test_ri(ARG1D, i64::from(ERTS_PSFLG_EXITING)))?;
            a.short_jcc(CondCode::E, not_exiting)?;
            {
                // Process exiting.
                a.a.emit_rip_label(process_exit, |e| e.lea(ARG1, Mem::rip(0, 8)))?;
                a.emit(|e| e.mov_mr(process_ref(process::I, 8), ARG1))?;
                a.emit(|e| e.mov_mi(process_ref(process::ARITY, 1), 0))?;
                a.emit(|e| e.mov_mi(process_ref(process::CURRENT, 8), 0))?;
                a.jmp(do_schedule_local)?;
            }
            a.bind(not_exiting)?;
        }

        // The tail of context_switch_simplified; also where a slice the Rust slice ended
        // continues (module documentation), with FCALLS reloaded from `p->fcalls`.
        a.bind(slice_ended)?;
        {
            // Figure out reds_used. def_arg_reg[5] = REDS_IN.
            a.emit(|e| e.mov_rm(ARG3, def_arg_reg5))?;
            a.emit(|e| e.sub_rr(ARG3D, FCALLS))?;
            // Spill reds_used to FCALLS as we no longer need that value.
            a.emit(|e| e.mov_rr(FCALLS, ARG3D))?;
            a.emit(|e| e.mov_rr(ARG1, C_P))?;
            a.load_x_reg_array(ARG2)?;
            a.runtime_call(addr(copy_out_registers as *const ()))?;
            // Restore reds_used from FCALLS.
            a.emit(|e| e.mov_rr(ARG3D, FCALLS))?;
        }

        a.bind(schedule_next)?;
        // schedule_next. erts' ERTS_MSACC_EXTENDED_STATES cache update is not part of the
        // default build, so it is not emitted.
        {
            let not_nif = a.new_label();
            let not_bif = a.new_label();
            let schedule = a.new_label();
            let skip_long_schedule = a.new_label();
            // ARG3 contains reds_used at this point.
            a.emit(|e| e.cmp_mi(start_time, 0))?;
            a.short_jcc(CondCode::E, schedule)?;
            {
                a.emit(|e| e.mov_rr(ARG1, C_P))?;
                a.emit(|e| e.mov_rm(ARG2, start_time))?;
                // Spill reds_used in start_time slot.
                a.emit(|e| e.mov_mr(start_time, ARG3))?;
                a.emit(|e| e.mov_rm(ARG3, start_time_i))?;
                a.runtime_call(addr(super::rt::check_monitor_long_schedule as *const ()))?;
                // Restore reds_used.
                a.emit(|e| e.mov_rm(ARG3, start_time))?;
            }
            a.bind(schedule)?;
            a.mov_imm(ARG1, 0)?;
            a.emit(|e| e.mov_rr(ARG2, C_P))?;
            a.runtime_call(addr(super::rt::erts_schedule as *const ()))?;
            a.emit(|e| e.mov_rr(C_P, RET))?;

            a.mov_imm(
                ARG1,
                &raw const super::rt::erts_system_monitor_long_schedule as u64,
            )?;
            a.emit(|e| e.cmp_mi(qword_ptr(ARG1, 0), 0))?;
            a.emit(|e| e.mov_mi(start_time, 0))?;
            a.short_jcc(CondCode::E, skip_long_schedule)?;
            {
                // Enable long schedule test.
                a.runtime_call(addr(super::rt::erts_timestamp_millis as *const ()))?;
                a.emit(|e| e.mov_mr(start_time, RET))?;
                a.emit(|e| e.mov_rm(RET, process_ref(process::I, 8)))?;
                a.emit(|e| e.mov_mr(start_time_i, RET))?;
            }
            a.bind(skip_long_schedule)?;

            // Copy arguments.
            a.emit(|e| e.mov_rr(ARG1, C_P))?;
            a.load_x_reg_array(ARG2)?;
            a.runtime_call(addr(super::rt::copy_in_registers as *const ()))?;

            // Setup reduction counting.
            a.emit(|e| e.mov_rm(FCALLS, process_ref(process::FCALLS, 4)))?;
            a.emit(|e| e.mov_mr(def_arg_reg5, FCALLS.r64()))?;

            // The Rust slice starts (module documentation).
            let enter = a.new_label();
            a.emit(|e| e.mov_rr(ARG1, C_P))?;
            a.runtime_call(addr(super::rt::arinsal_slice_step as *const ()))?;
            a.emit(|e| e.test_rr(RETD, RETD))?;
            a.short_jcc(CondCode::NE, enter)?;
            // The slice ended in Rust: it may have charged reductions to `p->fcalls`.
            a.emit(|e| e.mov_rm(FCALLS, process_ref(process::FCALLS, 4)))?;
            a.jmp(slice_ended)?;
            a.bind(enter)?;
            // The Rust slice may have charged reductions to `p->fcalls` before the entry.
            a.emit(|e| e.mov_rm(FCALLS, process_ref(process::FCALLS, 4)))?;

            // Port of jit/x86/process_main.cpp:289-300, OTP-29.1.1: `erts_psd_get(c_p,
            // ERTS_PSD_SAVED_CALLS_BUF)` then `the_active_code_index`, overridden with
            // `ERTS_SAVE_CALLS_CODE_IX` when save_calls is on.
            a.emit(|e| e.mov_rr(ARG1, C_P))?;
            a.mov_imm(ARG2, ERTS_PSD_SAVED_CALLS_BUF)?;
            a.runtime_call(addr(super::rt::erts_psd_get as *const ()))?;
            a.emit(|e| e.test_rr(RET, RET))?;
            a.mov_imm(ARG1, &raw const super::rt::the_active_code_index as u64)?;
            a.mov_imm(ARG2, u64::from(ERTS_SAVE_CALLS_CODE_IX))?;
            a.emit(|e| e.mov_rm(ACTIVE_CODE_IX.r32(), dword_ptr(ARG1, 0)))?;
            a.emit(|e| e.cmovcc_rr(CondCode::NZ, ACTIVE_CODE_IX, ARG2))?;

            // Start executing the Erlang process.
            a.emit_leave_runtime(Update::STACK.union(Update::HEAP))?;

            // Returning from a dirty nif/bif call: continue in dispatch_nif or dispatch_bif
            // (process_main.cpp:307-312).
            a.emit(|e| e.mov_rm(ARG3, process_ref(process::I, 8)))?;
            a.emit(|e| e.cmp_mi(qword_ptr(ARG3, 0), arinsal_term::OP_CALL_NIF_WWW as i64))?;
            a.short_jcc(CondCode::NE, not_nif)?;
            a.a.emit_rip_label(dispatch_nif, |e| e.lea(ARG3, Mem::rip(0, 8)))?;
            a.short_jmp(not_bif)?;
            a.bind(not_nif)?;
            a.emit(|e| e.cmp_mi(qword_ptr(ARG3, 0), arinsal_term::OP_CALL_BIF_W as i64))?;
            a.short_jcc(CondCode::NE, not_bif)?;
            a.a.emit_rip_label(dispatch_bif, |e| e.lea(ARG3, Mem::rip(0, 8)))?;
            a.bind(not_bif)?;
            // A scheduler re-entry can target a BIF continuation, whose result is in RET.
            a.emit(|e| e.mov_rm(RET, qword_ptr(REGISTERS, 0)))?;
            a.emit(|e| e.jmp_r(ARG3))?;
        }

        // Processes may jump to the exported entry points below, executing on the Erlang
        // stack when entering.
        for (label, local) in [
            (GlobalLabels::ContextSwitch, context_switch_local),
            (
                GlobalLabels::ContextSwitchSimplified,
                context_switch_simplified_local,
            ),
            (GlobalLabels::DoSchedule, do_schedule_local),
        ] {
            let exported = self.label(label);
            let a = &mut self.asm;
            a.bind(exported)?;
            a.emit_enter_runtime(Update::STACK.union(Update::HEAP))?;
            a.jmp(local)?;
        }
        Ok(())
    }
}
