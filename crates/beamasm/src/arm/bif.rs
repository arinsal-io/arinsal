//! BIF, export, and apply call emission for BeamAsm modules.

use arinsal_a64::enc::{Cond, Gpr};
use std::sync::OnceLock;

use crate::beam_asm_global::GlobalLabels;
use crate::module::{ArgVal, BeamModuleAssembler, ModuleError};
use crate::rt::addr;
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

pub use arinsal_term::ErtsCodeMfa;

/// `erlang:load_nif/2`, passed to `raise_exception_shared` when the loader returns an error.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:1033-1060, OTP-29.1.1.
pub(crate) static LOAD_NIF_MFA: ErtsCodeMfa = ErtsCodeMfa {
    module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG).word(),
    function: arinsal_term::Term::atom(arinsal_term::atoms::LOAD_NIF).word(),
    arity: 2,
};

/// `erlang:call_on_load_function/1`, raised when the module has no on_load code.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:1013 (emit_i_call_on_load_function), OTP-29.1.1.
pub(crate) static CALL_ON_LOAD_MFA: ErtsCodeMfa = ErtsCodeMfa {
    module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG).word(),
    function: arinsal_term::Term::atom(arinsal_term::atoms::CALL_ON_LOAD_FUNCTION).word(),
    arity: 1,
};

/// Static BIF descriptor stored by `emit_int_div_rem_body_shared` before calling its helper.
// Port of erts/emulator/beam/jit/arm/instr_arith.cpp:740-875, OTP-29.1.1.
pub static ERLANG_DIV_MFA: ErtsCodeMfa = ErtsCodeMfa {
    module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG).word(),
    function: arinsal_term::Term::atom(arinsal_term::atoms::DIV).word(),
    arity: 2,
};

/// Static BIF descriptor for the remainder instructions.
// Port of erts/emulator/beam/jit/arm/instr_arith.cpp:740-875, OTP-29.1.1.
pub static ERLANG_REM_MFA: ErtsCodeMfa = ErtsCodeMfa {
    module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG).word(),
    function: arinsal_term::Term::atom(arinsal_term::atoms::REM).word(),
    arity: 2,
};

macro_rules! arith_mfa {
    ($name:ident, $function:ident, $arity:literal) => {
        pub static $name: ErtsCodeMfa = ErtsCodeMfa {
            module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG).word(),
            function: arinsal_term::Term::atom(arinsal_term::atoms::$function).word(),
            arity: $arity,
        };
    };
}

arith_mfa!(ERLANG_PLUS_MFA, PLUS, 2);
arith_mfa!(ERLANG_MINUS_MFA, MINUS, 2);
arith_mfa!(ERLANG_TIMES_MFA, TIMES, 2);
arith_mfa!(ERLANG_BAND_MFA, BAND, 2);
arith_mfa!(ERLANG_BOR_MFA, BOR, 2);
arith_mfa!(ERLANG_BXOR_MFA, BXOR, 2);
arith_mfa!(ERLANG_BNOT_MFA, BNOT, 1);
arith_mfa!(ERLANG_NEGATE_MFA, MINUS, 1);
arith_mfa!(ERLANG_BSL_MFA, BSL, 2);
arith_mfa!(ERLANG_BSR_MFA, BSR, 2);
arith_mfa!(ERLANG_DIV_2_MFA, DIV_2, 2);

fn guard_mfas() -> &'static [ErtsCodeMfa; 14] {
    static MFAS: OnceLock<[ErtsCodeMfa; 14]> = OnceLock::new();
    MFAS.get_or_init(|| {
        let module = arinsal_term::Term::atom(arinsal_term::atoms::ERLANG).word();
        let function = |name| {
            arinsal_term::Term::atom(
                arinsal_term::global_atoms()
                    .get(name)
                    .unwrap_or_else(|| panic!("predefined BIF atom {name} is missing")),
            )
            .word()
        };
        [
            ErtsCodeMfa {
                module,
                function: function("element"),
                arity: 2,
            },
            ErtsCodeMfa {
                module,
                function: function("hd"),
                arity: 1,
            },
            ErtsCodeMfa {
                module,
                function: function("tl"),
                arity: 1,
            },
            ErtsCodeMfa {
                module,
                function: function("bit_size"),
                arity: 1,
            },
            ErtsCodeMfa {
                module,
                function: function("byte_size"),
                arity: 1,
            },
            ErtsCodeMfa {
                module,
                function: function("map_size"),
                arity: 1,
            },
            ErtsCodeMfa {
                module,
                function: function("tuple_size"),
                arity: 1,
            },
            ErtsCodeMfa {
                module,
                function: function("map_get"),
                arity: 2,
            },
            // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:278-299, OTP-29.1.1:
            // `i_length` raises with this explicit `bif_mfa` when the list is improper.
            ErtsCodeMfa {
                module,
                function: function("length"),
                arity: 1,
            },
            ErtsCodeMfa {
                module,
                function: function("is_map_key"),
                arity: 2,
            },
            // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp (emit_handle_not_error,
            // emit_handle_and_error, emit_handle_or_error: `static ErtsCodeMFA mfa`), OTP-29.1.1.
            ErtsCodeMfa {
                module,
                function: function("not"),
                arity: 1,
            },
            ErtsCodeMfa {
                module,
                function: function("and"),
                arity: 2,
            },
            ErtsCodeMfa {
                module,
                function: function("or"),
                arity: 2,
            },
            // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:1084-1087
            // (emit_handle_node_error), OTP-29.1.1.
            ErtsCodeMfa {
                module,
                function: function("node"),
                arity: 1,
            },
        ]
    })
}

/// Stable MFA addresses for the inline guard BIFs that raise `badarg`.
// Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:52-56, OTP-29.1.1.
pub fn guard_bif_mfa(index: usize) -> Option<usize> {
    // Indexes: 0 element, 1 hd, 2 tl, 3 bit_size, 4 byte_size, 5 map_size, 6 tuple_size,
    // 7 map_get, 8 length, 9 is_map_key, 10 not, 11 and, 12 or, 13 node.
    let mfa = guard_mfas().get(index)?;
    Some(std::ptr::from_ref(mfa) as usize)
}

/// Returns the static MFA used for an arithmetic slow-path operation.
pub fn arithmetic_bif_mfa(op: u32) -> Option<usize> {
    let mfa = match op {
        0 => &ERLANG_PLUS_MFA,
        1 => &ERLANG_MINUS_MFA,
        2 => &ERLANG_TIMES_MFA,
        3 | 14 => &ERLANG_DIV_MFA,
        4 => &ERLANG_REM_MFA,
        5 => &ERLANG_BAND_MFA,
        6 => &ERLANG_BOR_MFA,
        7 => &ERLANG_BXOR_MFA,
        8 => &ERLANG_BNOT_MFA,
        9 => &ERLANG_NEGATE_MFA,
        10 => &ERLANG_BSL_MFA,
        11 => &ERLANG_BSR_MFA,
        12 => &ERLANG_DIV_2_MFA,
        _ => return None,
    };
    Some(std::ptr::from_ref(mfa) as usize)
}

/// Decodes the MFA pointer passed to the exception resolver.
// Port of erts/emulator/beam/beam_common.c (`save_stacktrace` reads `bif_mfa`), OTP-29.1.1.
#[allow(unsafe_code)]
pub fn static_bif_mfa(info: u64) -> Option<(arinsal_term::Atom, arinsal_term::Atom, u8)> {
    let info = usize::try_from(info).ok()?;
    if info == 0 || !info.is_multiple_of(core::mem::align_of::<ErtsCodeMfa>()) {
        return None;
    }
    // SAFETY: the JIT passes only live ErtsCodeMfa addresses from export, arithmetic, and
    // guard callsites, matching handle_error's bif_mfa pointer contract.
    let mfa = unsafe { (info as *const ErtsCodeMfa).read() };
    let atom = |word: u64| (word & 0x3f == 0x0b).then_some(arinsal_term::Atom((word >> 6) as u32));
    Some((
        atom(mfa.module)?,
        atom(mfa.function)?,
        u8::try_from(mfa.arity).ok()?,
    ))
}

/// Code-index constants and the export entry (`Export`), shared with the term crate whose
/// export funs point at the same entries.
// Port of erts/emulator/beam/code_ix.h:72-95 and erts/emulator/beam/export.h:39-75, OTP-29.1.1.
pub use arinsal_term::{
    ERTS_ADDRESSV_SIZE, ERTS_NUM_CODE_IX, ERTS_SAVE_CALLS_CODE_IX, EXPORT_INFO_OFFSET,
    EXPORT_MFA_OFFSET, ExportEntry,
};
/// Byte offset of `Export.info.mfa.arity` (a word; its low byte on little-endian targets).
// Port of erts/emulator/beam/export.h:69-86 (Export.info.mfa.arity), OTP-29.1.1.
pub const EXPORT_ARITY_OFFSET: u32 =
    EXPORT_MFA_OFFSET + core::mem::offset_of!(arinsal_term::ErtsCodeMfa, arity) as u32;
/// Byte offset of [`ExportEntry::is_bif_traced`].
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:391, OTP-29.1.1.
pub const EXPORT_IS_BIF_TRACED_OFFSET: u32 =
    core::mem::offset_of!(ExportEntry, is_bif_traced) as u32;
/// Byte offset of [`ExportEntry::bif_number`] (a 32-bit signed index, -1 for a non-BIF).
// Port of erts/emulator/beam/export.h:55 (Export.bif_number), OTP-29.1.1.
pub const EXPORT_BIF_NUMBER_OFFSET: u32 = core::mem::offset_of!(ExportEntry, bif_number) as u32;
const _: () = assert!(EXPORT_BIF_NUMBER_OFFSET.is_multiple_of(4));

impl BeamModuleAssembler {
    /// Loads the current module's NIF library and resumes this instruction after a permission
    /// yield.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:1033-1060 (emit_i_load_nif), OTP-29.1.1.
    pub fn emit_i_load_nif(&mut self) -> Result<(), ModuleError> {
        let entry = self.code.new_label();
        let current = self.code.new_label();
        self.code.bind(entry)?;
        self.code.bind(current)?;

        let update = Update::HEAP_ALLOC.union(Update::X_REGS);
        emit_enter_runtime(&mut self.code, 2, update)?;
        self.code.emit(|e| e.mov_reg(Gpr::x(0), Gpr::x(21)))?;
        self.code.adr(Gpr::x(1), current)?;
        self.code
            .emit(|e| crate::arm::beam_asm::load_x_reg_array(e, Gpr::x(2)))?;
        self.fragment_call(addr(crate::arm::rt::beam_jit_load_nif as *const ()))?;
        emit_leave_runtime(&mut self.code, 2, update)?;

        let schedule = self.code.new_label();
        let next = self.code.new_label();
        self.code.emit(|e| e.cmp_imm(Gpr::x(0), 2, false))?;
        self.code.b_cond(Cond::Eq, schedule)?;
        self.code.emit(|e| e.cmp_imm(Gpr::x(0), 0, false))?;
        self.code.b_cond(Cond::Eq, next)?;
        self.emit_raise_exception(current, &LOAD_NIF_MFA)?;

        self.code.bind(schedule)?;
        self.code.adr(Gpr::x(2), entry)?;
        self.fragment_branch(self.ga(GlobalLabels::ContextSwitchSimplified))?;
        self.code.bind(next)?;
        Ok(())
    }

    /// `erlang:call_on_load_function/1` as an instruction: calls the on_load code of the module
    /// in XREG0, or raises `badarg` with the BIF's MFA when it has none.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:1010-1031 (emit_i_call_on_load_function),
    // OTP-29.1.1.
    pub fn emit_i_call_on_load_function(&mut self) -> Result<(), ModuleError> {
        let current = self.code.new_label();
        let next = self.code.new_label();
        self.code.bind(current)?;
        self.code.emit(|e| e.mov_reg(Gpr::x(1), Gpr::x(25)))?;
        // The first X register must be preserved for the error path.
        emit_enter_runtime(&mut self.code, 1, Update::NONE)?;
        self.code.emit(|e| e.mov_reg(Gpr::x(0), Gpr::x(21)))?;
        self.fragment_call(addr(crate::arm::rt::get_on_load_address as *const ()))?;
        emit_leave_runtime(&mut self.code, 1, Update::NONE)?;
        self.code.cbnz(Gpr::x(0), next)?;
        self.emit_raise_exception(current, &CALL_ON_LOAD_MFA)?;
        self.code.bind(next)?;
        // erlang_call(ARG1).
        self.code.emit(|e| e.blr(Gpr::x(0)))?;
        Ok(())
    }

    /// Passes a BEAM instruction PC and MFA to the shared exception fragment.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:256-268
    // (emit_raise_exception(Label, const ErtsCodeMFA *)), OTP-29.1.1.
    pub(super) fn emit_raise_exception(
        &mut self,
        instruction: arinsal_a64::buf::Label,
        mfa: &'static ErtsCodeMfa,
    ) -> Result<(), ModuleError> {
        self.code.adr(Gpr::x(1), instruction)?;
        self.code
            .emit(|e| e.mov_const(Gpr::x(3), mfa as *const ErtsCodeMfa as u64))?;
        self.fragment_branch(self.ga(GlobalLabels::RaiseExceptionShared))
    }

    /// `i_call_ext Exp`: calls the export of import `Exp` through its current address.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:150-155 (emit_i_call_ext), OTP-29.1.1.
    pub fn emit_i_call_ext(&mut self, exp: ArgVal) -> Result<(), ModuleError> {
        self.dispatch_import(exp.val as u32, false)
    }

    /// `i_call_ext_only Exp`: tail-calls the export of import `Exp`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:157-164 (emit_i_call_ext_only),
    // OTP-29.1.1.
    pub fn emit_i_call_ext_only(&mut self, exp: ArgVal) -> Result<(), ModuleError> {
        self.dispatch_import(exp.val as u32, true)
    }

    /// `i_call_ext_last Exp Deallocate`: deallocates the Y frame and tail-calls the export.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:166-170 (emit_i_call_ext_last),
    // OTP-29.1.1.
    pub fn emit_i_call_ext_last(
        &mut self,
        exp: ArgVal,
        deallocate: ArgVal,
    ) -> Result<(), ModuleError> {
        self.deallocate(deallocate.val as u32)?;
        self.emit_i_call_ext_only(exp)
    }

    /// `call_light_bif Bif Exp`: the BIF `bif_imports[i]->f` called through
    /// `call_light_bif_shared` with the export of import `Exp`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:595-610 (emit_call_light_bif), OTP-29.1.1.
    pub fn emit_call_light_bif(&mut self, bif: ArgVal, exp: ArgVal) -> Result<(), ModuleError> {
        let shared = self.ga(GlobalLabels::CallLightBifShared);
        self.dispatch_light_bif(shared, exp.val as u32, bif.val as usize)
    }

    /// `call_bif Func`: only for opcode compatibility with the interpreter; never emitted.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:813-817 (emit_call_bif), OTP-29.1.1.
    pub fn emit_call_bif(&mut self, _func: ArgVal) -> Result<(), ModuleError> {
        self.emit_nyi(c"emit_call_bif")
    }

    /// `i_bif1 Src1 Fail Bif Dst`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:110-120 (emit_i_bif1), OTP-29.1.1.
    pub fn emit_i_bif1(
        &mut self,
        src1: ArgVal,
        fail: ArgVal,
        bif: ArgVal,
        dst: ArgVal,
    ) -> Result<(), ModuleError> {
        self.store_bif_args(&[src1])?;
        self.emit_i_bif(fail, bif, dst)
    }

    /// `i_bif2 Src1 Src2 Fail Bif Dst`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:122-133 (emit_i_bif2), OTP-29.1.1.
    pub fn emit_i_bif2(
        &mut self,
        src1: ArgVal,
        src2: ArgVal,
        fail: ArgVal,
        bif: ArgVal,
        dst: ArgVal,
    ) -> Result<(), ModuleError> {
        self.store_bif_args(&[src1, src2])?;
        self.emit_i_bif(fail, bif, dst)
    }

    /// `i_bif3 Src1 Src2 Src3 Fail Bif Dst`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:135-148 (emit_i_bif3), OTP-29.1.1.
    pub fn emit_i_bif3(
        &mut self,
        src1: ArgVal,
        src2: ArgVal,
        src3: ArgVal,
        fail: ArgVal,
        bif: ArgVal,
        dst: ArgVal,
    ) -> Result<(), ModuleError> {
        self.store_bif_args(&[src1, src2, src3])?;
        self.emit_i_bif(fail, bif, dst)
    }

    /// `nofail_bif1 Src1 Bif Dst`: a guard BIF that cannot fail.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:171-182 (emit_nofail_bif1), OTP-29.1.1.
    pub fn emit_nofail_bif1(
        &mut self,
        src1: ArgVal,
        bif: ArgVal,
        dst: ArgVal,
    ) -> Result<(), ModuleError> {
        self.store_bif_args(&[src1])?;
        self.emit_nofail_bif(bif, dst)
    }

    /// `nofail_bif2 Src1 Src2 Bif Dst`: a guard BIF that cannot fail.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:184-196 (emit_nofail_bif2), OTP-29.1.1.
    pub fn emit_nofail_bif2(
        &mut self,
        src1: ArgVal,
        src2: ArgVal,
        bif: ArgVal,
        dst: ArgVal,
    ) -> Result<(), ModuleError> {
        self.store_bif_args(&[src1, src2])?;
        self.emit_nofail_bif(bif, dst)
    }

    /// Stores the BIF operands in X0..X2 of the register array, which holds no live value
    /// (X0..X3 live in callee-saved machine registers).
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:110-148 (`a.str(src1.reg,
    // getXRef(0))` of emit_i_bif1/2/3), OTP-29.1.1.
    fn store_bif_args(&mut self, args: &[ArgVal]) -> Result<(), ModuleError> {
        for (i, arg) in args.iter().copied().enumerate() {
            let source = self.source_reg(arg)?;
            self.code
                .emit(|e| e.str_uoff(source, Gpr::x(19), crate::arm::beam_asm::x_ref(i as u32)))?;
        }
        Ok(())
    }

    /// `bif` (`bif_table[].f`) of a guard BIF on the stored operands: with a nonzero `fail`
    /// label a failure branches there (`i_bif_guard_shared`), otherwise `i_bif_body_shared`
    /// raises with the MFA `ubif2mfa` finds for `bif`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:150-163 (emit_i_bif), OTP-29.1.1.
    fn emit_i_bif(&mut self, fail: ArgVal, bif: ArgVal, dst: ArgVal) -> Result<(), ModuleError> {
        // ARG4 = the BIF function pointer.
        self.code.emit(|e| e.mov_const(Gpr::x(3), bif.val))?;
        if fail.val != 0 {
            self.fragment_call(self.ga(GlobalLabels::IBifGuardShared))?;
            let label = self.label(fail.val as u32);
            self.code.cbz(Gpr::x(0), label)?;
        } else {
            self.fragment_call(self.ga(GlobalLabels::IBifBodyShared))?;
        }
        self.store_operand(dst, Gpr::x(0))
    }

    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:171-196 (emit_nofail_bif1/2: `mov_arg(ARG4,
    // Bif)`, `i_bif_guard_shared`, `mov_arg(Dst, ARG1)`), OTP-29.1.1.
    fn emit_nofail_bif(&mut self, bif: ArgVal, dst: ArgVal) -> Result<(), ModuleError> {
        let guard = self.ga(GlobalLabels::IBifGuardShared);
        self.code.emit(|e| e.mov_const(Gpr::x(3), bif.val))?;
        self.fragment_call(guard)?;
        self.store_operand(dst, Gpr::x(0))
    }
}
