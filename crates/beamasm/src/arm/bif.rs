//! BIF, export, and apply call emission for BeamAsm modules.

use arinsal_a64::enc::{Cond, Gpr};

use super::beam_asm::{TMP1, x_ref};
use crate::beam_asm_global::{GlobalLabels, runtime_call};
use crate::common::args::{
    ArgExport, ArgLabel, ArgLambda, ArgRegister, ArgSource, ArgVal, ArgWord,
};
use crate::module::BeamModuleAssembler;
use crate::rt::addr;
use crate::{Update, emit_enter_runtime, emit_leave_runtime};

pub use arinsal_term::ErtsCodeMfa;

/// `erlang:load_nif/2`, passed to `raise_exception_shared` when the loader returns an error.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:1033-1060, OTP-29.1.1.
pub(crate) static LOAD_NIF_MFA: ErtsCodeMfa = ErtsCodeMfa {
    module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG),
    function: arinsal_term::Term::atom(arinsal_term::atoms::LOAD_NIF),
    arity: 2,
};

/// `erlang:call_on_load_function/1`, raised when the module has no on_load code.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:1013 (emit_i_call_on_load_function), OTP-29.1.1.
pub(crate) static CALL_ON_LOAD_MFA: ErtsCodeMfa = ErtsCodeMfa {
    module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG),
    function: arinsal_term::Term::atom(arinsal_term::atoms::CALL_ON_LOAD_FUNCTION),
    arity: 1,
};

/// Static BIF descriptor stored by `emit_int_div_rem_body_shared` before calling its helper.
// Port of erts/emulator/beam/jit/arm/instr_arith.cpp:740-875, OTP-29.1.1.
pub static ERLANG_DIV_MFA: ErtsCodeMfa = ErtsCodeMfa {
    module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG),
    function: arinsal_term::Term::atom(arinsal_term::atoms::DIV),
    arity: 2,
};

/// Static BIF descriptor for the remainder instructions.
// Port of erts/emulator/beam/jit/arm/instr_arith.cpp:740-875, OTP-29.1.1.
pub static ERLANG_REM_MFA: ErtsCodeMfa = ErtsCodeMfa {
    module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG),
    function: arinsal_term::Term::atom(arinsal_term::atoms::REM),
    arity: 2,
};

macro_rules! erlang_mfa {
    ($vis:vis $name:ident, $function:ident, $arity:literal) => {
        $vis static $name: ErtsCodeMfa = ErtsCodeMfa {
            module: arinsal_term::Term::atom(arinsal_term::atoms::ERLANG),
            function: arinsal_term::Term::atom(arinsal_term::atoms::$function),
            arity: $arity,
        };
    };
}

erlang_mfa!(pub ERLANG_PLUS_MFA, PLUS, 2);
erlang_mfa!(pub ERLANG_MINUS_MFA, MINUS, 2);
erlang_mfa!(pub ERLANG_TIMES_MFA, TIMES, 2);
erlang_mfa!(pub ERLANG_BAND_MFA, BAND, 2);
erlang_mfa!(pub ERLANG_BOR_MFA, BOR, 2);
erlang_mfa!(pub ERLANG_BXOR_MFA, BXOR, 2);
erlang_mfa!(pub ERLANG_BNOT_MFA, BNOT, 1);
erlang_mfa!(pub ERLANG_NEGATE_MFA, MINUS, 1);
erlang_mfa!(pub ERLANG_BSL_MFA, BSL, 2);
erlang_mfa!(pub ERLANG_BSR_MFA, BSR, 2);
erlang_mfa!(pub ERLANG_DIV_2_MFA, DIV_2, 2);

// Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:376,452,553,573,769,833,844,
// 939,1085,1173,289,1211,1262,1317 (guard BIF error MFAs), OTP-29.1.1.
erlang_mfa!(pub(super) BIT_SIZE_MFA, BIT_SIZE, 1);
erlang_mfa!(pub(super) BYTE_SIZE_MFA, BYTE_SIZE, 1);
erlang_mfa!(pub(super) ELEMENT_MFA, ELEMENT, 2);
erlang_mfa!(pub(super) HD_MFA, HD, 1);
erlang_mfa!(pub(super) MAP_GET_MFA, MAP_GET, 2);
erlang_mfa!(pub(super) MAP_SIZE_MFA, MAP_SIZE, 1);
erlang_mfa!(pub(super) NODE_MFA, NODE, 1);
erlang_mfa!(pub(super) NOT_MFA, NOT, 1);
erlang_mfa!(pub(super) AND_MFA, AND, 2);
erlang_mfa!(pub(super) OR_MFA, OR, 2);
erlang_mfa!(pub(super) TL_MFA, TL, 1);
erlang_mfa!(pub(super) TUPLE_SIZE_MFA, TUPLE_SIZE, 1);
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:285 (emit_i_length_body_shared), OTP-29.1.1.
erlang_mfa!(pub(super) LENGTH_MFA, LENGTH, 1);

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
    Some((
        mfa.module.as_atom()?,
        mfa.function.as_atom()?,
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
    pub fn emit_i_load_nif(&mut self) {
        let entry = self.code.new_label();
        let current = self.current_label.expect("load_nif outside a function");
        self.code.bind(entry);

        let update = Update::HEAP_ALLOC.union(Update::X_REGS);
        emit_enter_runtime(&mut self.code, 2, update);
        self.code.emit(|e| e.mov_reg(Gpr::x(0), Gpr::x(21)));
        self.code.adr(Gpr::x(1), current);
        self.code.emit(|e| {
            crate::arm::beam_asm::load_x_reg_array(e, Gpr::x(2))?;
            runtime_call(e, addr(crate::arm::rt::beam_jit_load_nif as *const ()))
        });
        emit_leave_runtime(&mut self.code, 2, update);

        let schedule = self.code.new_label();
        let next = self.code.new_label();
        self.code.emit(|e| e.cmp_imm(Gpr::x(0), 2, false));
        self.code.b_cond(Cond::Eq, schedule);
        self.code.emit(|e| e.cmp_imm(Gpr::x(0), 0, false));
        self.code.b_cond(Cond::Eq, next);
        self.emit_raise_exception(current, &LOAD_NIF_MFA);

        self.code.bind(schedule);
        self.code.adr(Gpr::x(2), entry);
        self.fragment_branch(self.ga(GlobalLabels::ContextSwitchSimplified));
        self.code.bind(next);
    }

    /// Beyond erts (docs/runtime/inet-send.md): `i_inet_send`, in front of the body of
    /// `prim_inet:send/3`. A result is the function's, a trap continues at `c_p->i`; with neither
    /// the body does the send, and X0 to X2 are as they were.
    pub fn emit_i_inet_send(&mut self) {
        let (body, returned) = (self.code.new_label(), self.code.new_label());
        let update = Update::REDUCTIONS
            .union(Update::STACK)
            .union(Update::HEAP)
            .union(Update::X_REGS);
        emit_enter_runtime(&mut self.code, 3, update);
        self.code.emit(|e| {
            e.mov_reg(Gpr::x(0), Gpr::x(21))?;
            crate::arm::beam_asm::load_x_reg_array(e, Gpr::x(1))?;
            runtime_call(e, addr(crate::arm::rt::beam_jit_inet_send as *const ()))
        });
        emit_leave_runtime(&mut self.code, 3, update.union(Update::CODE_INDEX));
        self.code.cbnz(Gpr::x(0), returned);
        self.code.emit(|e| {
            e.ldr_uoff(
                Gpr::x(8),
                Gpr::x(21),
                crate::common::process::FREASON as u32,
            )?;
            e.cmp_imm(Gpr::x(8), arinsal_term::exc::TRAP as u16, false)
        });
        self.code.b_cond(Cond::Ne, body);
        self.code
            .emit(|e| e.ldr_uoff(Gpr::x(2), Gpr::x(21), crate::common::process::I as u32));
        self.fragment_branch(self.ga(GlobalLabels::ContextSwitchSimplified));
        self.code.bind(returned);
        self.code
            .emit(|e| e.mov_reg(super::beam_asm::XREGS[0], Gpr::x(0)));
        self.emit_return();
        self.code.bind(body);
    }

    /// `erlang:call_on_load_function/1` as an instruction: calls the on_load code of the module
    /// in XREG0, or raises `badarg` with the BIF's MFA when it has none.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:1010-1031 (emit_i_call_on_load_function),
    // OTP-29.1.1.
    pub fn emit_i_call_on_load_function(&mut self) {
        let next = self.code.new_label();
        self.code.emit(|e| e.mov_reg(Gpr::x(1), Gpr::x(25)));
        // The first X register must be preserved for the error path.
        emit_enter_runtime(&mut self.code, 1, Update::NONE);
        self.code.emit(|e| e.mov_reg(Gpr::x(0), Gpr::x(21)));
        self.fragment_call(addr(crate::arm::rt::get_on_load_address as *const ()));
        emit_leave_runtime(&mut self.code, 1, Update::NONE);
        self.code.cbnz(Gpr::x(0), next);
        self.branch_error_with_mfa(&CALL_ON_LOAD_MFA);
        self.code.bind(next);
        // erlang_call(ARG1).
        self.code.emit(|e| e.blr(Gpr::x(0)));
    }

    /// Passes a BEAM instruction PC and MFA to the shared exception fragment.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:256-268
    // (emit_raise_exception(Label, const ErtsCodeMFA *)), OTP-29.1.1.
    pub(super) fn emit_raise_exception(
        &mut self,
        instruction: arinsal_a64::buf::Label,
        mfa: &'static ErtsCodeMfa,
    ) {
        self.code.adr(Gpr::x(1), instruction);
        self.code
            .ldr_literal(Gpr::x(3), std::ptr::from_ref(mfa) as u64);
        self.fragment_branch(self.ga(GlobalLabels::RaiseExceptionShared))
    }

    /// `i_call_ext Exp`: calls the export of import `Exp` through its current address.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:150-155 (emit_i_call_ext), OTP-29.1.1.
    pub fn emit_i_call_ext(&mut self, exp: ArgExport) {
        self.dispatch_import(exp.get() as u32, false)
    }

    /// `i_call_ext_only Exp`: tail-calls the export of import `Exp`.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:157-164 (emit_i_call_ext_only),
    // OTP-29.1.1.
    pub fn emit_i_call_ext_only(&mut self, exp: ArgExport) {
        self.dispatch_import(exp.get() as u32, true)
    }

    /// `i_call_ext_last Exp Deallocate`: deallocates the Y frame and tail-calls the export.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp:166-170 (emit_i_call_ext_last),
    // OTP-29.1.1.
    pub fn emit_i_call_ext_last(&mut self, exp: ArgExport, deallocate: ArgWord) {
        self.emit_deallocate(deallocate);
        self.emit_i_call_ext_only(exp)
    }

    /// `call_light_bif Bif Exp`: the BIF `bif_imports[i]->f` called through
    /// `call_light_bif_shared` with the export of import `Exp`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:595-610 (emit_call_light_bif), OTP-29.1.1.
    pub fn emit_call_light_bif(&mut self, bif: ArgWord, exp: ArgExport) {
        let shared = self.ga(GlobalLabels::CallLightBifShared);
        self.dispatch_light_bif(shared, exp.get() as u32, bif.get() as usize)
    }

    /// Beyond erts: `call_maps_put_owned`, a `call_light_bif` of `maps:put/3` whose map
    /// argument the loader proved owned (`map_update_owned()`): the direct call goes to
    /// `maps_put_3_owned`, which may write a young flatmap argument in place; a traced export
    /// or save_calls still calls the export.
    pub fn emit_call_maps_put_owned(&mut self, exp: ArgExport) {
        let owned = addr(crate::rt::maps_put_3_owned as *const ()) as u64;
        self.emit_call_light_bif(ArgWord::new(owned), exp)
    }

    /// Beyond erts: `call_maps_update_owned`, [`Self::emit_call_maps_put_owned`] for
    /// `maps:update/3` (`maps_update_3_owned`).
    pub fn emit_call_maps_update_owned(&mut self, exp: ArgExport) {
        let owned = addr(crate::rt::maps_update_3_owned as *const ()) as u64;
        self.emit_call_light_bif(ArgWord::new(owned), exp)
    }

    /// Beyond erts: `call_maps_put_linear`, [`Self::emit_call_maps_put_owned`] in a linear fun
    /// that returns the map, with the number of Y slots of its frame and its lambda: the
    /// `call_light_bif` through the token dispatch in `call_maps_put_linear_shared`.
    pub fn emit_call_maps_put_linear(&mut self, frame: ArgWord, lambda: ArgLambda, exp: ArgExport) {
        self.call_maps_linear(frame, lambda, exp, GlobalLabels::CallMapsPutLinearShared)
    }

    /// Beyond erts: `call_maps_update_linear`, [`Self::emit_call_maps_put_linear`] for
    /// `maps:update/3`.
    pub fn emit_call_maps_update_linear(
        &mut self,
        frame: ArgWord,
        lambda: ArgLambda,
        exp: ArgExport,
    ) {
        self.call_maps_linear(frame, lambda, exp, GlobalLabels::CallMapsUpdateLinearShared)
    }

    fn call_maps_linear(
        &mut self,
        frame: ArgWord,
        lambda: ArgLambda,
        exp: ArgExport,
        test: GlobalLabels,
    ) {
        // The stock BIF of the export, as the `b` operand of `call_light_bif` is resolved.
        let import = self.beam_file.import_entry(exp);
        let atom = |term: arinsal_term::Term| term.as_atom().expect("an import names atoms");
        let mfa = (
            atom(import.module),
            atom(import.function),
            import.arity as u32,
        );
        let stock = arinsal_beamops::erts_active_export_entry(mfa)
            .and_then(|e| usize::try_from(e.bif_number()).ok())
            .map(|number| arinsal_beamops::bif_table[number].f as usize)
            .expect("maps:put/3 and maps:update/3 are BIFs");
        let frame = crate::arm::map::linear_frame(frame);
        let import = exp.get() as u32;
        // The operands are loaded after the entry, where a yield resumes: the token test's in
        // ARG1, and the caller operands in ARG5, which the shared fragment leaves untouched up to
        // the BIF call, so the linear BIF receives it as its fifth argument.
        self.light_bif_call(self.ga(test), stock, |this| {
            this.embed_vararg_rodata_linear(&[], frame, lambda, Gpr::x(4));
            this.linear_update_entry(frame);
            this.load_import(Gpr::x(3), import)
        })
    }

    /// `call_bif Func`: only for opcode compatibility with the interpreter; never emitted.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:813-817 (emit_call_bif), OTP-29.1.1.
    pub fn emit_call_bif(&mut self, _func: ArgWord) {
        self.emit_nyi(c"emit_call_bif")
    }

    /// `i_bif1 Src1 Fail Bif Dst`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:110-120 (emit_i_bif1), OTP-29.1.1.
    pub fn emit_i_bif1(&mut self, src1: ArgSource, fail: ArgLabel, bif: ArgWord, dst: ArgRegister) {
        let src1 = self.load_source_any(src1.into(), TMP1, &[]);
        self.code.emit(|e| e.str_uoff(src1, Gpr::x(19), x_ref(0)));
        self.emit_i_bif(fail, bif, dst)
    }

    /// `i_bif2 Src1 Src2 Fail Bif Dst`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:122-133 (emit_i_bif2), OTP-29.1.1.
    pub fn emit_i_bif2(
        &mut self,
        src1: ArgSource,
        src2: ArgSource,
        fail: ArgLabel,
        bif: ArgWord,
        dst: ArgRegister,
    ) {
        self.store_bif2_args(src1.into(), src2.into());
        self.emit_i_bif(fail, bif, dst)
    }

    fn store_bif2_args(&mut self, src1: ArgVal, src2: ArgVal) {
        let (src1, src2) = self.load_two_sources(src1, TMP1, src2, Gpr::x(9));
        self.code
            .emit(|e| e.stp(src1, src2, Gpr::x(19), x_ref(0) as i16))
    }

    /// Calls a guard BIF of two arguments that raises if it fails; the result is in ARG1.
    pub(crate) fn emit_i_bif2_call(&mut self, src1: ArgVal, src2: ArgVal, bif: ArgWord) {
        self.store_bif2_args(src1, src2);
        self.mov_arg_to_reg(Gpr::x(3), bif.into());
        self.fragment_call(self.ga(GlobalLabels::IBifBodyShared))
    }

    /// `i_bif3 Src1 Src2 Src3 Fail Bif Dst`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:135-148 (emit_i_bif3), OTP-29.1.1.
    pub fn emit_i_bif3(
        &mut self,
        src1: ArgSource,
        src2: ArgSource,
        src3: ArgSource,
        fail: ArgLabel,
        bif: ArgWord,
        dst: ArgRegister,
    ) {
        let (src1, src2) = self.load_two_sources(src1.into(), TMP1, src2.into(), Gpr::x(9));
        let src3 = self.source_reg_into(src3.into(), Gpr::x(10));
        self.code.emit(|e| {
            e.stp(src1, src2, Gpr::x(19), x_ref(0) as i16)?;
            e.str_uoff(src3, Gpr::x(19), x_ref(2))
        });
        self.emit_i_bif(fail, bif, dst)
    }

    /// `nofail_bif1 Src1 Bif Dst`: a guard BIF that cannot fail.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:171-182 (emit_nofail_bif1), OTP-29.1.1.
    pub fn emit_nofail_bif1(&mut self, src1: ArgSource, bif: ArgWord, dst: ArgRegister) {
        let src1 = self.load_source_any(src1.into(), TMP1, &[]);
        self.code.emit(|e| e.str_uoff(src1, Gpr::x(19), x_ref(0)));
        self.emit_nofail_bif(bif, dst)
    }

    /// `nofail_bif2 Src1 Src2 Bif Dst`: a guard BIF that cannot fail.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:184-196 (emit_nofail_bif2), OTP-29.1.1.
    pub fn emit_nofail_bif2(
        &mut self,
        src1: ArgSource,
        src2: ArgSource,
        bif: ArgWord,
        dst: ArgRegister,
    ) {
        let (src1, src2) = self.load_two_sources(src1.into(), TMP1, src2.into(), Gpr::x(9));
        self.code
            .emit(|e| e.stp(src1, src2, Gpr::x(19), x_ref(0) as i16));
        self.emit_nofail_bif(bif, dst)
    }

    /// `bif` (`bif_table[].f`) of a guard BIF on the stored operands: with a nonzero `fail`
    /// label a failure branches there (`i_bif_guard_shared`), otherwise `i_bif_body_shared`
    /// raises with the MFA `ubif2mfa` finds for `bif`.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:150-163 (emit_i_bif), OTP-29.1.1.
    fn emit_i_bif(&mut self, fail: ArgLabel, bif: ArgWord, dst: ArgRegister) {
        // ARG4 = the BIF function pointer.
        self.mov_arg_to_reg(Gpr::x(3), bif.into());
        if fail.get() != 0 {
            self.fragment_call(self.ga(GlobalLabels::IBifGuardShared));
            let label = self.resolve_beam_label(fail);
            self.code.cbz(Gpr::x(0), label);
        } else {
            self.fragment_call(self.ga(GlobalLabels::IBifBodyShared));
        }
        self.store_operand(dst.into(), Gpr::x(0))
    }

    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:171-196 (emit_nofail_bif1/2: `mov_arg(ARG4,
    // Bif)`, `i_bif_guard_shared`, `mov_arg(Dst, ARG1)`), OTP-29.1.1.
    fn emit_nofail_bif(&mut self, bif: ArgWord, dst: ArgRegister) {
        let guard = self.ga(GlobalLabels::IBifGuardShared);
        self.mov_arg_to_reg(Gpr::x(3), bif.into());
        self.fragment_call(guard);
        self.store_operand(dst.into(), Gpr::x(0))
    }
}
