//! Catch records, exception transfer, and error instructions.
// Port of erts/emulator/beam/jit/arm/instr_common.cpp:2855-3078, OTP-29.1.1.

use crate::common::args::Type;
use arinsal_a64::enc::Gpr;

use crate::{
    common::process,
    module::{ArgVal, BeamModuleAssembler, ModuleError},
};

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
const TMP: Gpr = Gpr::x(9);
const TMP3: Gpr = Gpr::x(11);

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
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2855-2862 and beam_jit_common.cpp:507-530, OTP-29.1.1
    pub fn emit_catch(&mut self, y: ArgVal, handler: u32) -> Result<(), ModuleError> {
        let ArgVal {
            ty: Type::YReg,
            val: slot,
        } = y
        else {
            return Err(ModuleError::InvalidOperand(
                "catch tag destination must be a Y register",
            ));
        };
        let offset = slot
            .checked_mul(8)
            .ok_or(ModuleError::InvalidOperand("catch Y offset overflow"))?;
        let code_label = self.label(handler);

        // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2855-2862, OTP-29.1.1.
        self.code.emit(|e| {
            e.ldr_uoff(TMP, C_P, process::CATCHES as u32)?;
            e.add_imm(TMP, TMP, 1, false)?;
            e.str_uoff(TMP, C_P, process::CATCHES as u32)
        })?;
        let patch_offset = self.code.offset();
        self.add_catch_patch(patch_offset, code_label);
        self.code.emit(|e| {
            e.movz(Gpr::w(9), u16::MAX, 0)?;
            e.movk(Gpr::w(9), u16::MAX, 16)?;
            e.str_uoff(TMP, E, offset as u32)
        })?;
        Ok(())
    }

    /// Begins a `try` region using the same catch record format as `catch`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2855-2862, OTP-29.1.1
    pub fn emit_try(&mut self, y: ArgVal, handler: u32) -> Result<(), ModuleError> {
        self.emit_catch(y, handler)
    }

    /// Ends a catch expression after removing its catch record.
    ///
    /// `X0` is the value of the catch body, or `THE_NON_VALUE` when an exception was
    /// caught, with the reason in `X1`, the raw stacktrace in `X2` and the class in `X3`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2937-2949, OTP-29.1.1.
    pub fn emit_catch_end(
        &mut self,
        y: ArgVal,
        catch_end_shared: usize,
    ) -> Result<(), ModuleError> {
        let done = self.code.new_label();
        self.emit_try_end(y)?;
        self.code.cbnz(XREGS[0], done)?;
        self.fragment_call(catch_end_shared)?;
        self.code.bind(done)?;
        Ok(())
    }

    /// Removes the active catch record and clears its Y slot.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2937-2955, OTP-29.1.1
    pub fn emit_try_end(&mut self, y: ArgVal) -> Result<(), ModuleError> {
        let ArgVal {
            ty: Type::YReg,
            val: slot,
        } = y
        else {
            return Err(ModuleError::InvalidOperand(
                "catch tag must be a Y register",
            ));
        };
        let offset = slot
            .checked_mul(8)
            .ok_or(ModuleError::InvalidOperand("catch Y offset overflow"))?;
        self.code.emit(|e| {
            e.ldr_uoff(TMP, C_P, process::CATCHES as u32)?;
            e.sub_imm(TMP, TMP, 1, false)?;
            e.str_uoff(TMP, C_P, process::CATCHES as u32)?;
            e.mov_const(TMP, NIL)?;
            e.str_uoff(TMP, E, offset as u32)
        })?;
        Ok(())
    }

    /// Removes a catch record and releases the requested Y frame words.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2958-2978, OTP-29.1.1
    pub fn emit_try_end_deallocate(&mut self, words: u32) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            e.ldr_uoff(TMP, C_P, process::CATCHES as u32)?;
            e.sub_imm(TMP, TMP, 1, false)?;
            e.str_uoff(TMP, C_P, process::CATCHES as u32)
        })?;
        self.deallocate(words)
    }

    /// Removes a catch record, moves `src` to `dst` and releases the Y frame.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2968-2978, OTP-29.1.1
    pub fn emit_try_end_move_deallocate(
        &mut self,
        src: ArgVal,
        dst: ArgVal,
        words: u32,
    ) -> Result<(), ModuleError> {
        self.code.emit(|e| {
            e.ldr_uoff(TMP, C_P, process::CATCHES as u32)?;
            e.sub_imm(TMP, TMP, 1, false)?;
            e.str_uoff(TMP, C_P, process::CATCHES as u32)
        })?;
        self.move_(src, dst)?;
        self.deallocate(words)
    }

    /// Completes exception dispatch by discarding the active catch record.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2981-3009, OTP-29.1.1
    pub fn emit_try_case(&mut self, y: ArgVal) -> Result<(), ModuleError> {
        // X1 (reason) and X2 (raw stacktrace) already have their `try_case` positions; the
        // class moves from X3 to X0. The catch tag in the Y slot was cleared when the
        // handler was selected.
        let _ = y;
        self.code.emit(|e| {
            e.ldr_uoff(TMP, C_P, process::CATCHES as u32)?;
            e.mov_reg(XREGS[0], XREGS[3])?;
            e.sub_imm(TMP, TMP, 1, false)?;
            e.str_uoff(TMP, C_P, process::CATCHES as u32)
        })?;
        Ok(())
    }

    /// Raises the `try_clause` error for a failed `try ... of` clause.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3012-3014, OTP-29.1.1
    pub fn emit_try_case_end(&mut self, reason: ArgVal) -> Result<(), ModuleError> {
        self.emit_error(reason, EXC_TRY_CLAUSE)
    }

    /// Calls the runtime stacktrace builder and places its result in X0.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3046-3055, OTP-29.1.1
    pub fn emit_build_stacktrace(
        &mut self,
        helper: BuildStacktraceHook,
    ) -> Result<(), ModuleError> {
        let helper_address = helper as usize;
        // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3049-3054, OTP-29.1.1.
        let update = crate::Update::HEAP_ALLOC;
        crate::emit_enter_runtime(&mut self.code, 0, update)?;
        self.code.emit(|e| {
            e.mov_reg(Gpr::x(0), C_P)?;
            e.mov_reg(Gpr::x(1), XREGS[0])
        })?;
        self.fragment_call(helper_address)?;
        crate::emit_leave_runtime(&mut self.code, 0, update)?;
        self.code.emit(|e| e.mov_reg(XREGS[0], Gpr::x(0)))?;
        Ok(())
    }

    /// `raise Trace Value`: the value and the stacktrace go to ARG1 and ARG2 and the shared
    /// fragment raises; it never returns here.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3032-3044 (emit_raise), OTP-29.1.1.
    pub fn emit_i_raise(&mut self, trace: ArgVal, value: ArgVal) -> Result<(), ModuleError> {
        let value = self.source_reg_into(value, Gpr::x(0))?;
        self.code.emit(|e| e.mov_reg(Gpr::x(0), value))?;
        let trace = self.source_reg_into(trace, Gpr::x(1))?;
        self.code.emit(|e| e.mov_reg(Gpr::x(1), trace))?;
        self.fragment_call(self.yield_fragments.raise_shared)?;
        // `line` instructions need the latest offset that may throw an exception.
        self.last_error_offset = self.code.offset();
        Ok(())
    }

    /// Re-raises the raw class, value, and trace in X0-X2.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3057-3076 (emit_raw_raise)
    // and erts/emulator/beam/beam_common.c:1148-1178 (raw_raise), OTP-29.1.1: an invalid
    // class leaves `badarg` in X0 and execution continues.
    pub fn emit_raw_raise(&mut self, raw_raise_helper: usize) -> Result<(), ModuleError> {
        if raw_raise_helper == 0 {
            return Err(ModuleError::InvalidOperand("raw raise helper is missing"));
        }
        let next = self.code.new_label();
        self.code.emit(|e| {
            // `raw_raise(stacktrace, exc_class, value, c_p)`
            e.mov_reg(Gpr::x(0), XREGS[2])?;
            e.mov_reg(Gpr::x(1), XREGS[0])?;
            e.mov_reg(Gpr::x(2), XREGS[1])?;
            e.mov_reg(Gpr::x(3), C_P)
        })?;
        crate::emit_enter_runtime(&mut self.code, 0, crate::Update::NONE)?;
        self.fragment_call(raw_raise_helper)?;
        crate::emit_leave_runtime(&mut self.code, 0, crate::Update::NONE)?;
        self.code.cbnz(Gpr::x(0), next)?;
        self.branch_error()?;
        self.code.bind(next)?;
        self.code
            .emit(|e| e.mov_const(XREGS[0], atom_word("badarg")))?;
        Ok(())
    }

    /// Raises `badmatch` with the supplied value.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2830-2833, OTP-29.1.1
    pub fn emit_badmatch(&mut self, value: ArgVal) -> Result<(), ModuleError> {
        self.emit_error(value, EXC_BADMATCH)
    }

    /// Raises `case_clause` with the supplied value.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2835-2838, OTP-29.1.1
    pub fn emit_case_end(&mut self, value: ArgVal) -> Result<(), ModuleError> {
        self.emit_error(value, EXC_CASE_CLAUSE)
    }

    /// Raises `if_clause`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2845-2847, OTP-29.1.1
    pub fn emit_if_end(&mut self) -> Result<(), ModuleError> {
        self.emit_error(ArgVal::immed(NIL), EXC_IF_CLAUSE)
    }

    /// Raises `badrecord` with the supplied value.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2850-2853, OTP-29.1.1
    pub fn emit_badrecord(&mut self, value: ArgVal) -> Result<(), ModuleError> {
        self.emit_error(value, EXC_BADRECORD)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:81-87 (`emit_error`) and
    // beam_asm_global.cpp:239-249 (`emit_raise_exception` → the shared fragment), OTP-29.1.1.
    // `freason` and `fvalue` are stored, then the global `raise_exception_null_exp` fragment
    // is called; it is not entered inline at the site.
    fn emit_error(&mut self, reason: ArgVal, freason: u64) -> Result<(), ModuleError> {
        let value = self.source_reg(reason)?;
        self.code.emit(|e| {
            e.mov_const(TMP3, freason)?;
            e.stp(TMP3, value, C_P, process::FREASON as i16)
        })?;
        self.branch_error()
    }
}

fn atom_word(name: &str) -> u64 {
    arinsal_term::Term::atom(
        arinsal_term::global_atoms()
            .get(name)
            .unwrap_or_else(|| panic!("{name} atom is preloaded")),
    )
    .tagged_word()
}
