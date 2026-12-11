//! Catch records, exception transfer, and error instructions.
// Port of erts/emulator/beam/jit/arm/instr_common.cpp:2855-3078, OTP-29.1.1.

use crate::arm::beam_asm::{SUPER_TMP, TMP1};
use crate::common::args::{ArgCatch, ArgRegister, ArgSource, ArgWord, ArgYRegister, Type};
use arinsal_a64::enc::Gpr;

use crate::beam_asm_global::GlobalLabels;
use crate::{common::process, module::BeamModuleAssembler};
use arinsal_term::atoms;

const E: Gpr = Gpr::x(20);
const C_P: Gpr = Gpr::x(21);
const XREGS: [Gpr; 6] = [
    Gpr::x(25),
    Gpr::x(26),
    Gpr::x(27),
    Gpr::x(28),
    Gpr::x(15),
    Gpr::x(16),
];
const TMP2: Gpr = Gpr::x(9);

// Port of erts/emulator/beam/error.h:111-170, OTP-29.1.1: `(index << EXC_OFFSET) | EXC_ERROR`.
use crate::exc::{EXC_BADMATCH, EXC_BADRECORD, EXC_CASE_CLAUSE, EXC_IF_CLAUSE, EXC_TRY_CLAUSE};
/// `freason` flag of a native `raw_raise`: the low bits are the class (`EXTAG_*`) and `c_p->ftrace` holds the stacktrace being re-raised.
pub const RAW_RAISE: u64 = crate::exc::EXF_HAS_EXT_INFO;
const NIL: u64 = 0x3b;
const TAG_IMMED2_CATCH: u64 = 0x1b;

pub use crate::raw::BuildStacktraceHook;

/// Builds the OTP immediate stored in a Y slot for catch number `number`.
// Port of erts/emulator/beam/erl_term.h:1385-1386, OTP-29.1.1
pub const fn make_catch(number: u32) -> u64 {
    ((number as u64) << 6) | TAG_IMMED2_CATCH
}

impl BeamModuleAssembler {
    /// Registers a catch handler and stores its `make_catch` tag in the supplied Y slot.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2855-2862 (emit_catch) and
    // beam_jit_common.cpp:507-530, OTP-29.1.1.
    pub fn emit_catch(&mut self, y: ArgYRegister, handler: ArgCatch) {
        self.code.emit(|e| {
            e.ldr_uoff(TMP1, C_P, process::CATCHES as u32)?;
            e.add_imm(TMP1, TMP1, 1, false)?;
            e.str_uoff(TMP1, C_P, process::CATCHES as u32)
        });
        if let Some(relocation) =
            self.code
                .ldr_patched_constant(SUPER_TMP, Type::Catch as u8, handler.get())
        {
            self.add_catch_patch(relocation, handler);
        }
        self.store_operand(y.into(), SUPER_TMP);
    }

    /// Ends a catch expression after removing its catch record.
    ///
    /// `X0` is the value of the catch body, or `THE_NON_VALUE` when an exception was
    /// caught, with the reason in `X1`, the raw stacktrace in `X2` and the class in `X3`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2937-2949 (emit_catch_end),
    // OTP-29.1.1.
    pub fn emit_catch_end(&mut self, catch_tag: ArgYRegister) {
        let catch_end_shared = self.ga(GlobalLabels::CatchEndShared);
        let done = self.code.new_label();
        self.emit_try_end(catch_tag);
        self.code.cbnz(XREGS[0], done);
        self.fragment_call(catch_end_shared);
        self.code.bind(done);
    }

    /// Removes the active catch record and clears its Y slot.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2937-2955, OTP-29.1.1
    pub fn emit_try_end(&mut self, y: ArgYRegister) {
        self.code.emit(|e| {
            e.ldr_uoff(TMP1, C_P, process::CATCHES as u32)?;
            e.sub_imm(TMP1, TMP1, 1, false)?;
            e.str_uoff(TMP1, C_P, process::CATCHES as u32)?;
            e.mov_const(TMP1, NIL)?;
            e.str_uoff(TMP1, E, y.get() * 8)
        });
    }

    /// Removes a catch record and releases the requested Y frame words.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2958-2978, OTP-29.1.1
    pub fn emit_try_end_deallocate(&mut self, deallocate: ArgWord) {
        self.code.emit(|e| {
            e.ldr_uoff(TMP1, C_P, process::CATCHES as u32)?;
            e.sub_imm(TMP1, TMP1, 1, false)?;
            e.str_uoff(TMP1, C_P, process::CATCHES as u32)
        });
        self.emit_deallocate(deallocate);
    }

    /// Removes a catch record, moves `src` to `dst` and releases the Y frame.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2968-2978, OTP-29.1.1
    pub fn emit_try_end_move_deallocate(
        &mut self,
        src: ArgSource,
        dst: ArgRegister,
        deallocate: ArgWord,
    ) {
        self.code.emit(|e| {
            e.ldr_uoff(TMP1, C_P, process::CATCHES as u32)?;
            e.sub_imm(TMP1, TMP1, 1, false)?;
            e.str_uoff(TMP1, C_P, process::CATCHES as u32)
        });
        self.emit_i_move(src, dst);
        self.emit_deallocate(deallocate);
    }

    /// Completes exception dispatch by discarding the active catch record.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2981-3009, OTP-29.1.1
    pub fn emit_try_case(&mut self, _y: ArgYRegister) {
        // X1 (reason) and X2 (raw stacktrace) already have their `try_case` positions; the
        // class moves from X3 to X0. The catch tag in the Y slot was cleared when the
        // handler was selected.
        self.code.emit(|e| {
            e.ldr_uoff(TMP1, C_P, process::CATCHES as u32)?;
            e.mov_reg(XREGS[0], XREGS[3])?;
            e.sub_imm(TMP1, TMP1, 1, false)?;
            e.str_uoff(TMP1, C_P, process::CATCHES as u32)
        });
    }

    /// Raises the `try_clause` error for a failed `try ... of` clause.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3012-3014, OTP-29.1.1
    pub fn emit_try_case_end(&mut self, reason: ArgSource) {
        self.emit_error(EXC_TRY_CLAUSE, reason)
    }

    /// Calls the runtime stacktrace builder and places its result in X0.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3046-3055 (emit_build_stacktrace),
    // OTP-29.1.1.
    pub fn emit_build_stacktrace(&mut self) {
        let helper_address = crate::rt::addr(crate::raw::build_stacktrace as *const ());
        // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3049-3054, OTP-29.1.1.
        let update = crate::Update::HEAP_ALLOC;
        self.code.emit(|e| e.mov_reg(Gpr::x(1), XREGS[0]));
        crate::emit_enter_runtime(&mut self.code, 0, update);
        self.code.emit(|e| e.mov_reg(Gpr::x(0), C_P));
        self.fragment_call(helper_address);
        crate::emit_leave_runtime(&mut self.code, 0, update);
        self.code.emit(|e| e.mov_reg(XREGS[0], Gpr::x(0)));
    }

    /// `raise Trace Value`: the value and the stacktrace go to ARG1 and ARG2 and the shared
    /// fragment raises; it never returns here.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3032-3044 (emit_raise), OTP-29.1.1.
    pub fn emit_raise(&mut self, trace: ArgSource, value: ArgSource) {
        let arg1 = Gpr::x(0);
        let arg2 = Gpr::x(1);
        let (value, trace) = self.load_two_sources(value.into(), arg1, trace.into(), arg2);
        if value != arg1 {
            self.code.emit(|e| e.mov_reg(arg1, value));
        }
        if trace != arg2 {
            self.code.emit(|e| e.mov_reg(arg2, trace));
        }
        self.fragment_call(self.ga(GlobalLabels::Raise));
        self.code.mark_unreachable();
        // `line` instructions need the latest offset that may throw an exception.
        self.last_error_offset = self.code.offset();
    }

    /// Re-raises the raw class, value, and trace in X0-X2.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3057-3076 (emit_raw_raise)
    // and erts/emulator/beam/beam_common.c:1148-1178 (raw_raise), OTP-29.1.1: an invalid
    // class leaves `badarg` in X0 and execution continues.
    pub fn emit_raw_raise(&mut self) {
        let raw_raise_helper = crate::rt::addr(crate::raw::raw_raise as *const ());
        let next = self.code.new_label();
        self.code.emit(|e| {
            // `raw_raise(stacktrace, exc_class, value, c_p)`
            e.mov_reg(Gpr::x(0), XREGS[2])?;
            e.mov_reg(Gpr::x(1), XREGS[0])?;
            e.mov_reg(Gpr::x(2), XREGS[1])?;
            e.mov_reg(Gpr::x(3), C_P)
        });
        crate::emit_enter_runtime(&mut self.code, 0, crate::Update::NONE);
        self.fragment_call(raw_raise_helper);
        crate::emit_leave_runtime(&mut self.code, 0, crate::Update::NONE);
        self.code.cbnz(Gpr::x(0), next);
        self.branch_error();
        self.code.bind(next);
        self.code
            .emit(|e| e.mov_const(XREGS[0], arinsal_term::Term::atom(atoms::BADARG).word()));
    }

    /// Raises `badmatch` with the supplied value.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2830-2833, OTP-29.1.1
    pub fn emit_badmatch(&mut self, value: ArgSource) {
        self.emit_error(EXC_BADMATCH, value);
        self.code.mark_unreachable();
    }

    /// Raises `case_clause` with the supplied value.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2835-2838, OTP-29.1.1
    pub fn emit_case_end(&mut self, value: ArgSource) {
        self.emit_error(EXC_CASE_CLAUSE, value);
        self.code.mark_unreachable();
    }

    /// Raises `if_clause`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2845-2847, OTP-29.1.1
    pub fn emit_if_end(&mut self) {
        self.code.emit(|e| {
            e.mov_const(TMP1, EXC_IF_CLAUSE)?;
            e.str_uoff(TMP1, C_P, process::FREASON as u32)
        });
        self.branch_error();
        self.code.mark_unreachable();
    }

    /// Raises `badrecord` with the supplied value.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2850-2853, OTP-29.1.1
    pub fn emit_badrecord(&mut self, value: ArgSource) {
        self.emit_error(EXC_BADRECORD, value);
        self.code.mark_unreachable();
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:81-87 (`emit_error`) and
    // beam_asm_global.cpp:239-249 (`emit_raise_exception` → the shared fragment), OTP-29.1.1.
    // `freason` and `fvalue` are stored, then the global `raise_exception_null_exp` fragment
    // is called; it is not entered inline at the site.
    fn emit_error(&mut self, freason: u64, reason: ArgSource) {
        let value = self.source_reg_into(reason.into(), TMP2);
        self.code.emit(|e| {
            e.mov_const(TMP1, freason)?;
            e.stp(TMP1, value, C_P, process::FREASON as i16)
        });
        self.branch_error()
    }
}
