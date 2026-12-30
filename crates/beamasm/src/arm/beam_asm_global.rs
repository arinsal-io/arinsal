//! Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp and beam_asm_global.hpp.pl
//! (`class BeamGlobalAssembler`, its `GlobalLabels` and the `emit_*` fragment list), plus the
//! yield fragments of jit/arm/instr_common.cpp (`emit_i_test_yield_shared`), instr_call.cpp
//! (`emit_dispatch_return`) and process_main.cpp (`do_schedule`), OTP-29.1.1.
//!
//! erts has one `BeamGlobalAssembler` per target: one assembler and a `labels[]` table,
//! every `emit_*()` binds its `labels[x]` and may branch to the label of any other fragment.
//! `get_*()` give the executable addresses after the code is placed. A label that is declared
//! but never bound and never referenced is harmless; a referenced one makes the build fail.

use arinsal_a64::{
    buf::{CodeBuffer, Label, Logger},
    enc::{Cond, Emitter, EncodeError, Gpr, Shift, Shifted},
    exec::{CodeMemory, ExecError},
};

use crate::{
    Update, emit_enter_runtime, emit_leave_runtime,
    rt::{self, addr},
};

pub use crate::common::process_offsets::ProcessOffsets;

const C_P: Gpr = Gpr::x(21);
const HTOP: Gpr = Gpr::x(23);
const FCALLS: Gpr = Gpr::w(22);
const ARG1: Gpr = Gpr::x(0);
const ARG5: Gpr = Gpr::w(4);
const TMP1: Gpr = Gpr::w(8);
const SCHEDULER_REGS: Gpr = Gpr::x(19);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const TMP2: Gpr = Gpr::x(9);
const PROCESS_I: u32 = crate::common::process::I as u32;
const PROCESS_ARITY: u16 = crate::common::process::ARITY as u16;
const PROCESS_CURRENT: u32 = crate::common::process::CURRENT as u32;
const CODE_MFA_BYTES: u16 = 24;
const CODE_MFA_ARITY: u32 = 16;

/// `BeamGlobalAssembler::runtime_call<..., Func>()`: `mov TMP1, Func; blr TMP1`, the
/// link-time address of the erts symbol `func` in a move sequence.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:352-356 (BeamGlobalAssembler::
// runtime_call), OTP-29.1.1.
pub(super) fn runtime_call(e: &mut Emitter, func: usize) -> Result<(), EncodeError> {
    e.mov_const(Gpr::x(8), func as u64)?;
    e.blr(Gpr::x(8))
}

/// Bytes between a function's entry and the instruction after its `i_test_yield`: the
/// breakpoint trampoline (`str`, `b`, `bl`) and the `adr`, optional `str x2, [c_p, i]`,
/// `subs`, `b.le` of the test itself.
// Port of erts/emulator/beam/jit/arm/instr_common.cpp:3081-3083 (TEST_YIELD_RETURN_OFFSET),
// OTP-29.1.1.
pub(crate) fn test_yield_return_offset() -> usize {
    24 + if arinsal_alloc::erts_alcu_enable_code_atags() {
        4
    } else {
        0
    }
}

/// Entry-relative offset of the `i_test_yield` of a function: right after its trampoline.
pub(crate) const FUNC_PROLOGUE_SIZE: usize = 12;

macro_rules! global_labels {
    ($($name:ident = $erts:literal,)*) => {
        /// erts `BeamGlobalAssembler::GlobalLabels`: one label per global fragment, in the
        /// order the fragments are emitted in.
        // Port of erts/emulator/beam/jit/arm/beam_asm_global.hpp.pl (beam_global_funcs,
        // decl_enums), OTP-29.1.1.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[repr(u32)]
        pub enum GlobalLabels {
            $(#[doc = concat!("`", $erts, "`.")] $name,)*
        }

        impl GlobalLabels {
            /// The name of the fragment in erts' `beam_asm_global.hpp.pl`.
            pub fn erts_name(self) -> &'static str {
                match self {
                    $(GlobalLabels::$name => $erts,)*
                }
            }
        }

        /// Every [`GlobalLabels`] in declaration order.
        pub(crate) const GLOBAL_LABELS: &[GlobalLabels] = &[$(GlobalLabels::$name,)*];
    };
}

global_labels! {
    GarbageCollect = "garbage_collect",
    BsInitBitsShared = "bs_init_bits_shared",
    BsPrivateAppendShared = "bs_private_append_shared",
    BsCreateBinErrorShared = "bs_create_bin_error_shared",
    ConstructUtf8Shared = "construct_utf8_shared",
    GetSint64Shared = "get_sint64_shared",
    StoreUnaligned = "store_unaligned",
    BsGetTailShared = "bs_get_tail_shared",
    BsGetUtf8Shared = "bs_get_utf8_shared",
    BsGetUtf8ShortShared = "bs_get_utf8_short_shared",
    DoSchedule = "do_schedule",
    DispatchReturn = "dispatch_return",
    ITestYieldShared = "i_test_yield_shared",
    ITestYieldNifableShared = "i_test_yield_nifable_shared",
    ContextSwitchSimplified = "context_switch_simplified",
    Raise = "raise_shared",
    RaiseException = "raise_exception",
    RaiseExceptionNullExp = "raise_exception_null_exp",
    RaiseExceptionShared = "raise_exception_shared",
    CatchEndShared = "catch_end_shared",
    FuncInfoShared = "i_func_info_shared",
    HandleMapGetBadmap = "handle_map_get_badmap",
    HandleMapGetBadkey = "handle_map_get_badkey",
    HandleMapSizeError = "handle_map_size_error",
    ILengthBodyShared = "i_length_body_shared",
    ILengthGuardShared = "i_length_guard_shared",
    IBifGuardShared = "i_bif_guard_shared",
    IBifBodyShared = "i_bif_body_shared",
    PlusBodyShared = "plus_body_shared",
    MinusBodyShared = "minus_body_shared",
    UnaryMinusBodyShared = "unary_minus_body_shared",
    MulBodyShared = "mul_body_shared",
    MulGuardShared = "mul_guard_shared",
    MulAddBodyShared = "mul_add_body_shared",
    MulAddGuardShared = "mul_add_guard_shared",
    Int128ToBigShared = "int128_to_big_shared",
    IntDivRemBodyShared = "int_div_rem_body_shared",
    IntDivRemGuardShared = "int_div_rem_guard_shared",
    BandBodyShared = "i_band_body_shared",
    BorBodyShared = "i_bor_body_shared",
    BxorBodyShared = "i_bxor_body_shared",
    BslBodyShared = "i_bsl_body_shared",
    BsrBodyShared = "i_bsr_body_shared",
    BnotBodyShared = "i_bnot_body_shared",
    BnotGuardShared = "i_bnot_guard_shared",
    ILoopRecShared = "i_loop_rec_shared",
    ExportTrampoline = "export_trampoline",
    CallLightBifShared = "call_light_bif_shared",
    IBreakpointTrampolineShared = "i_breakpoint_trampoline_shared",
    ILineBreakpointTrampolineShared = "i_line_breakpoint_trampoline_shared",
    GenericBpGlobal = "generic_bp_global",
    GenericBpLocal = "generic_bp_local",
    DebugBp = "debug_bp",
    ILineBreakpointCleanup = "i_line_breakpoint_cleanup",
    SaveCallsExport = "dispatch_save_calls_export",
    ApplyFunShared = "apply_fun_shared",
    UnloadedFun = "unloaded_fun",
    HandleCallFunError = "handle_call_fun_error",
    SaveCallsFun = "dispatch_save_calls_fun",
    CallNifShared = "call_nif_shared",
    DispatchNif = "dispatch_nif",
    CallNifYieldHelper = "call_nif_yield_helper",
    CallBifShared = "call_bif_shared",
    DispatchBif = "dispatch_bif",
    BifIsEqExactShared = "bif_is_eq_exact_shared",
    BifIsNeExactShared = "bif_is_ne_exact_shared",
    IsEqExactListShared = "is_eq_exact_list_shared",
    IsEqExactShallowBoxedShared = "is_eq_exact_shallow_boxed_shared",
    ArithCompareShared = "arith_compare_shared",
    IsInRangeShared = "is_in_range_shared",
    IsGeLtShared = "is_ge_lt_shared",
    BifBitSizeBody = "bif_bit_size_body",
    BifByteSizeBody = "bif_byte_size_body",
    BifTupleSizeBody = "bif_tuple_size_body",
    BifTupleSizeGuard = "bif_tuple_size_guard",
    HandleHdError = "handle_hd_error",
    HandleTlError = "handle_tl_error",
    HandleNodeError = "handle_node_error",
    BifElementBodyShared = "bif_element_body_shared",
    CheckFloatError = "check_float_error",
    FconvShared = "fconv_shared",
    BifElementGuardShared = "bif_element_guard_shared",
    HandleElementErrorShared = "handle_element_error_shared",
    BifExportTrap = "bif_export_trap",
    NewMapShared = "new_map_shared",
    IGetMapElementShared = "i_get_map_element_shared",
    IGetMapElementHashShared = "i_get_map_element_hash_shared",
    UpdateMapSingleExactBodyShared = "update_map_single_exact_body_shared",
    UpdateMapSingleAssocShared = "update_map_single_assoc_shared",
    UpdateMapAssocShared = "update_map_assoc_shared",
    UpdateMapExactGuardShared = "update_map_exact_guard_shared",
    UpdateMapExactBodyShared = "update_map_exact_body_shared",
    UpdateMapSingleExactBodyOwnedShared = "update_map_single_exact_body_owned_shared",
    UpdateMapSingleAssocOwnedShared = "update_map_single_assoc_owned_shared",
    UpdateMapAssocOwnedShared = "update_map_assoc_owned_shared",
    UpdateMapExactGuardOwnedShared = "update_map_exact_guard_owned_shared",
    UpdateMapExactBodyOwnedShared = "update_map_exact_body_owned_shared",
    LinearUpdateMapSingleExactBody = "linear_update_map_single_exact_body",
    LinearUpdateMapSingleAssoc = "linear_update_map_single_assoc",
    LinearUpdateMapAssoc = "linear_update_map_assoc",
    LinearUpdateMapExactGuard = "linear_update_map_exact_guard",
    LinearUpdateMapExactBody = "linear_update_map_exact_body",
    UpdateMapSingleExactBodyLinearShared = "update_map_single_exact_body_linear_shared",
    UpdateMapSingleAssocLinearShared = "update_map_single_assoc_linear_shared",
    UpdateMapAssocLinearShared = "update_map_assoc_linear_shared",
    UpdateMapExactGuardLinearShared = "update_map_exact_guard_linear_shared",
    UpdateMapExactBodyLinearShared = "update_map_exact_body_linear_shared",
    CallMapsPutLinearShared = "call_maps_put_linear_shared",
    CallMapsUpdateLinearShared = "call_maps_update_linear_shared",
    HandleAndError = "handle_and_error",
    HandleNotError = "handle_not_error",
    HandleOrError = "handle_or_error",
    // Declared for the `process_main` slices, which bind them.
    ProcessExit = "process_exit",
    ProcessMain = "process_main",
    ContextSwitch = "context_switch",
    // Code of the `erts_beamasm` stub module (beam_jit_main.cpp:327-381), emitted with the
    // global code here as `beam_run_process` is.
}

/// The arithmetic fragments of instr_arith.cpp, in emission order.
pub(crate) const ARITH_LABELS: [GlobalLabels; 17] = [
    GlobalLabels::PlusBodyShared,
    GlobalLabels::MinusBodyShared,
    GlobalLabels::UnaryMinusBodyShared,
    GlobalLabels::MulBodyShared,
    GlobalLabels::MulGuardShared,
    GlobalLabels::MulAddBodyShared,
    GlobalLabels::MulAddGuardShared,
    GlobalLabels::Int128ToBigShared,
    GlobalLabels::IntDivRemBodyShared,
    GlobalLabels::IntDivRemGuardShared,
    GlobalLabels::BandBodyShared,
    GlobalLabels::BorBodyShared,
    GlobalLabels::BxorBodyShared,
    GlobalLabels::BslBodyShared,
    GlobalLabels::BsrBodyShared,
    GlobalLabels::BnotBodyShared,
    GlobalLabels::BnotGuardShared,
];

/// erts `class BeamGlobalAssembler`: the one assembler of every global fragment.
// Port of erts/emulator/beam/jit/arm/beam_asm_global.hpp.pl (class BeamGlobalAssembler),
// OTP-29.1.1.
pub struct BeamGlobalAssembler {
    pub(super) code: CodeBuffer,
    /// `labels`: one predeclared label per [`GlobalLabels`].
    labels: Vec<Label>,
    /// The `offsetof` values of the VM's `Process` the fragments compile in.
    pub(super) offsets: ProcessOffsets,
    memory: Option<CodeMemory>,
    /// Exact byte size of the emitted global code image (`code.code_size()`).
    code_size: usize,
    /// The offset of every bound label in `memory`, indexed by [`GlobalLabels`].
    ptrs: Vec<Option<usize>>,
}

impl BeamGlobalAssembler {
    /// Emits every fragment in [`GlobalLabels`] order into one buffer and places it in
    /// executable memory. The runtime addresses are the erts runtime symbols the fragments
    /// `runtime_call`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp (BeamGlobalAssembler::
    // BeamGlobalAssembler, the emit_* list and the codegen that follows), OTP-29.1.1.
    pub fn new(offsets: ProcessOffsets) -> Result<Self, ExecError> {
        let mut code = CodeBuffer::new();
        if arinsal_beamops::ERTS_JIT_ASM_DUMP.load(std::sync::atomic::Ordering::Relaxed) {
            // `BeamAssembler("beam_asm_global")` attaches the logger before declaring labels.
            code.set_logger(Logger::file("beam_asm_global.asm"));
        }
        let labels = GLOBAL_LABELS
            .iter()
            .map(|label| code.new_named_label(format!("global::{}", label.erts_name())))
            .collect();
        let mut ga = Self {
            code,
            labels,
            offsets,
            memory: None,
            code_size: 0,
            ptrs: Vec::new(),
        };
        ga.emit_garbage_collect();
        ga.emit_bs_init_bits_shared();
        ga.emit_bs_private_append_shared();
        ga.emit_bs_create_bin_error_shared();
        ga.emit_construct_utf8_shared();
        ga.emit_get_sint64_shared();
        ga.emit_store_unaligned();
        ga.emit_bs_get_tail_shared();
        ga.emit_bs_get_utf8_shared();
        ga.emit_bs_get_utf8_short_shared();
        ga.emit_dispatch_return();
        ga.emit_i_test_yield_shared();
        ga.emit_i_test_yield_nifable_shared();
        ga.emit_raise_fragments();
        ga.emit_check_float_error();
        ga.emit_fconv_shared();
        ga.emit_is_in_range_shared();
        ga.emit_is_ge_lt_shared();
        ga.emit_is_eq_exact_shallow_boxed_shared();
        ga.emit_guard_size_fragments();
        ga.emit_guard_error_fragments();
        ga.emit_catch_end_shared();
        ga.emit_i_loop_rec_shared();
        ga.emit_dispatch_fragments();
        ga.emit_map_fragments();
        ga.emit_process_main();
        ga.emit_process_exit();
        ga.codegen()?;
        Ok(ga)
    }

    /// `labels[label]`.
    pub(super) fn label(&self, label: GlobalLabels) -> Label {
        self.labels[label as usize]
    }

    /// Binds `labels[label]` at the current offset.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:43-48, OTP-29.1.1.
    pub(super) fn bind(&mut self, label: GlobalLabels) {
        let label = self.label(label);
        self.code.bind(label);
    }

    /// Places the emitted code in executable memory and publishes `ptrs`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp (BeamGlobalAssembler::
    // BeamGlobalAssembler, from `codegen`), OTP-29.1.1.
    fn codegen(&mut self) -> Result<(), ExecError> {
        let (mut words, table) = self
            .code
            .finish_with_labels()
            // ERTS_ASSERT (beam_jit_common.cpp:92-93, BeamAssemblerCommon::codegen).
            .unwrap_or_else(|error| panic!("Could not flatten code: {error}"));
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp:130-133 (codegen), OTP-29.1.1.
        let size = words.len() * 4;
        let mut memory = CodeMemory::new(size + 16)?;
        table.relocate(&mut words, memory.as_ptr() as usize);
        memory.write(0, size, |dst| {
            for (chunk, word) in dst.as_chunks_mut::<4>().0.iter_mut().zip(&words) {
                *chunk = word.to_le_bytes();
            }
        })?;
        // BeamAssemblerCommon::codegen prints the size to its FileLogger in DEBUG builds.
        if cfg!(debug_assertions)
            && let Some(logger @ Logger::File(_)) = self.code.logger_mut()
        {
            logger.log(&format!("; CODE_SIZE: {size}\n"));
        }
        self.ptrs = self
            .labels
            .iter()
            .map(|label| table.get(label).copied())
            .collect();
        self.code_size = size;
        self.memory = Some(memory);
        Ok(())
    }

    /// The `AsmRange`s of the emitted global fragments after codegen: `(start, stop,
    /// fragment_name)` with executable addresses in code order up to `base + code_size`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:65-88 (the `ranges` loop and
    // `beamasm_metadata_insert("global", ...)`), OTP-29.1.1.
    pub fn metadata_ranges(&self) -> Vec<(usize, usize, &'static str)> {
        let Some(memory) = self.memory.as_ref() else {
            return Vec::new();
        };
        let base = memory.as_ptr() as usize;
        let end = base + self.code_size;
        let mut starts: Vec<(usize, &'static str)> = GLOBAL_LABELS
            .iter()
            .filter(|label| {
                !matches!(
                    label,
                    GlobalLabels::ContextSwitch
                        | GlobalLabels::ContextSwitchSimplified
                        | GlobalLabels::DoSchedule
                        | GlobalLabels::ILineBreakpointCleanup
                )
            })
            .filter_map(|&label| Some((self.get_ptr(label)?, label.erts_name())))
            .collect();
        starts.sort_unstable_by_key(|&(start, _)| start);
        starts
            .iter()
            .enumerate()
            .map(|(i, &(start, name))| {
                let stop = starts.get(i + 1).map_or(end, |next| next.0);
                (start, stop, name)
            })
            .collect()
    }

    /// `get_<fragment>()`: the address of a fragment's label, if the fragment is emitted.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.hpp.pl (decl_get_funcs), OTP-29.1.1.
    pub fn get_ptr(&self, label: GlobalLabels) -> Option<usize> {
        let memory = self.memory.as_ref()?;
        let offset = self.ptrs[label as usize]?;
        Some(memory.ptr_at(offset) as usize)
    }

    /// `get_<fragment>()` of an emitted fragment.
    pub(super) fn get(&self, label: GlobalLabels) -> usize {
        self.get_ptr(label)
            .unwrap_or_else(|| panic!("global fragment {label:?} is not emitted"))
    }

    /// `get_process_main()`: the generated scheduler loop called with `&esdp->registers`.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp:413-418 (process_main), OTP-29.1.1.
    pub fn get_process_main(&self) -> usize {
        self.get(GlobalLabels::ProcessMain)
    }

    /// `get_process_exit()`: the process-exit continuation used by `erts_set_self_exiting`.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp:395 (beam_exit), OTP-29.1.1.
    pub fn get_process_exit(&self) -> usize {
        self.get(GlobalLabels::ProcessExit)
    }

    /// `get_do_schedule()`: `c_p->i` is where the process continues; no X register is live.
    pub fn do_schedule(&self) -> usize {
        self.get(GlobalLabels::DoSchedule)
    }

    /// `get_garbage_collect()`: ARG3 (x2) is `HTOP` plus `S_RESERVED` plus the bytes needed,
    /// ARG4 (x3) the live X register count. Returns to x30 unless the collection made the
    /// process exit.
    pub fn garbage_collect(&self) -> usize {
        self.get(GlobalLabels::GarbageCollect)
    }

    /// `get_catch_end_shared()`: completes a catch that received an exception.
    pub fn catch_end_shared(&self) -> usize {
        self.get(GlobalLabels::CatchEndShared)
    }

    /// `get_context_switch_simplified()`: ARG3 is stored in `c_p->i`; the live X count is in
    /// `c_p->arity`.
    pub fn context_switch(&self) -> usize {
        self.get(GlobalLabels::ContextSwitchSimplified)
    }

    /// `get_raise_exception()`: `x30` is the return address of the raising call, the BIF MFA
    /// (or zero) is in ARG4 and the exception is in `c_p->freason`/`fvalue`. Never returns.
    pub fn raise_exception(&self) -> usize {
        self.get(GlobalLabels::RaiseException)
    }

    /// `get_raise_exception_shared()`: the PC is in ARG2, the BIF MFA is in ARG4, and
    /// exception terms are stored in the process header.
    pub fn raise_exception_shared(&self) -> usize {
        self.get(GlobalLabels::RaiseExceptionShared)
    }

    /// `get_raise_shared()`: value in X0, saved stacktrace in X1; the caller's `x30` is the
    /// return address of the raising instruction.
    pub fn raise_shared(&self) -> usize {
        self.get(GlobalLabels::Raise)
    }

    /// `get_i_func_info_shared()`: x30 points four bytes into `ErtsCodeInfo`.
    pub fn func_info_shared(&self) -> usize {
        self.get(GlobalLabels::FuncInfoShared)
    }

    /// `get_i_loop_rec_shared()`: x0 holds the restart address (the call site); the caller's
    /// `x30` is the return address. A message is returned in X0, and x0 is 0 without one.
    pub fn loop_rec_shared(&self) -> usize {
        self.get(GlobalLabels::ILoopRecShared)
    }

    /// Emits the generated scheduler loop and its exported context-switch entries.
    // Port of erts/emulator/beam/jit/arm/process_main.cpp:44-328
    // (BeamGlobalAssembler::emit_process_main), OTP-29.1.1.
    fn emit_process_main(&mut self) {
        const CACHE_LINE_SIZE: usize = 64;
        const ERTS_PSD_SAVED_CALLS_BUF: u16 = 1;

        let context_switch_local = self.code.new_label();
        let context_switch_simplified_local = self.code.new_label();
        let do_schedule_local = self.code.new_label();
        let schedule_next = self.code.new_label();
        let not_exiting = self.code.new_label();
        let skip_long_schedule = self.code.new_label();
        let no_long_schedule = self.code.new_label();
        let dispatch_nif = self.label(GlobalLabels::DispatchNif);
        let dispatch_bif = self.label(GlobalLabels::DispatchBif);
        let process_exit = self.label(GlobalLabels::ProcessExit);
        let process_main = self.label(GlobalLabels::ProcessMain);
        let context_switch = self.label(GlobalLabels::ContextSwitch);
        let context_switch_simplified = self.label(GlobalLabels::ContextSwitchSimplified);
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        let start_time_i = std::mem::offset_of!(crate::SchedulerRegisters, start_time_i) as u32;
        let start_time = std::mem::offset_of!(crate::SchedulerRegisters, start_time) as u32;
        let registers_size = std::mem::size_of::<crate::SchedulerRegisters>();
        let mask = !(CACHE_LINE_SIZE - 1) as u64;
        let tmp1_x = Gpr::x(8);
        let offsets = self.offsets;
        let code = &mut self.code;

        code.bind(process_main);
        code.emit(|e| {
            e.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -16)?;
            e.add_imm(tmp1_x, Gpr::sp(), 0, false)?;
            e.mov_const(TMP2, (registers_size + CACHE_LINE_SIZE) as u64)?;
            e.sub_reg(tmp1_x, tmp1_x, TMP2, Shift::Lsl, 0)?;
            e.and_imm(tmp1_x, tmp1_x, mask)?;
            e.add_imm(Gpr::sp(), tmp1_x, 0, false)?;
            e.add_imm(Gpr::x(29), Gpr::sp(), 0, false)?;
            e.str_uoff(tmp1_x, ARG1, 0)?;
            e.add_imm(SCHEDULER_REGS, Gpr::sp(), 0, false)?;
            e.str_uoff(Gpr::xzr(), SCHEDULER_REGS, start_time_i)?;
            e.str_uoff(Gpr::xzr(), SCHEDULER_REGS, start_time)?;
            // Beyond erts (docs/runtime/nif-call.md): the environment at rest.
            for word in 0..crate::nif_env::WORDS {
                let word = crate::nif_env_offset(word * 8) as u32;
                e.str_uoff(Gpr::xzr(), SCHEDULER_REGS, word)?;
            }
            e.mov_const(C_P, 0)?;
            e.mov_const(FCALLS, 0)?;
            e.mov_const(ARG3, 0)
        });
        code.b(schedule_next);

        code.bind(do_schedule_local);
        code.emit(|e| {
            e.ldr_uoff(tmp1_x, C_P, offsets.def_arg_reg5)?;
            e.sub_reg(Gpr::w(2), TMP1, FCALLS, Shift::Lsl, 0)
        });
        code.b(schedule_next);

        code.bind(context_switch_local);
        code.emit(|e| {
            e.ldur(TMP1, ARG3, -8)?;
            e.strb_uoff(TMP1, C_P, PROCESS_ARITY)?;
            e.sub_imm(ARG1, ARG3, CODE_MFA_BYTES, false)?;
            e.str_uoff(ARG1, C_P, PROCESS_CURRENT)
        });

        code.bind(context_switch_simplified_local);
        code.emit(|e| {
            e.str_uoff(ARG3, C_P, PROCESS_I)?;
            e.ldr_uoff(TMP1, C_P, offsets.state)?;
            e.tst_imm(TMP1, u64::from(arinsal_term::psflg::EXITING.bits()))
        });
        code.b_cond(Cond::Eq, not_exiting);
        code.adr(tmp1_x, process_exit);
        code.emit(|e| {
            e.str_uoff(tmp1_x, C_P, PROCESS_I)?;
            e.strb_uoff(Gpr::wzr(), C_P, PROCESS_ARITY)?;
            e.str_uoff(Gpr::xzr(), C_P, PROCESS_CURRENT)
        });
        code.b(do_schedule_local);

        code.bind(not_exiting);
        code.emit(|e| {
            e.ldr_uoff(TMP1, C_P, offsets.def_arg_reg5)?;
            e.sub_reg(FCALLS, TMP1, FCALLS, Shift::Lsl, 0)?;
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            runtime_call(e, addr(rt::copy_out_registers as *const ()))?;
            e.mov_reg(Gpr::w(2), FCALLS)
        });

        code.bind(schedule_next);
        code.emit(|e| e.ldr_uoff(tmp1_x, SCHEDULER_REGS, start_time));
        code.cbz(tmp1_x, skip_long_schedule);
        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            e.ldr_uoff(ARG2, SCHEDULER_REGS, start_time)?;
            e.str_uoff(ARG3, SCHEDULER_REGS, start_time)?;
            e.ldr_uoff(ARG3, SCHEDULER_REGS, start_time_i)?;
            runtime_call(e, addr(rt::check_monitor_long_schedule as *const ()))?;
            e.ldr_uoff(ARG3, SCHEDULER_REGS, start_time)
        });
        code.bind(skip_long_schedule);
        code.emit(|e| {
            e.mov_const(ARG1, 0)?;
            e.mov_reg(ARG2, C_P)?;
            runtime_call(e, addr(rt::erts_schedule as *const ()))?;
            e.mov_reg(C_P, ARG1)?;
            e.mov_const(
                ARG1,
                std::ptr::from_ref(&rt::erts_system_monitor_long_schedule) as u64,
            )?;
            e.ldr_uoff(tmp1_x, ARG1, 0)?;
            e.str_uoff(Gpr::xzr(), SCHEDULER_REGS, start_time)
        });
        code.cbz(tmp1_x, no_long_schedule);
        code.emit(|e| {
            runtime_call(e, addr(rt::erts_timestamp_millis as *const ()))?;
            e.str_uoff(ARG1, SCHEDULER_REGS, start_time)?;
            e.ldr_uoff(tmp1_x, C_P, PROCESS_I)?;
            e.str_uoff(tmp1_x, SCHEDULER_REGS, start_time_i)
        });
        code.bind(no_long_schedule);

        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            runtime_call(e, addr(rt::copy_in_registers as *const ()))?;
            e.ldr_uoff(FCALLS, C_P, crate::common::process::FCALLS as u32)?;
            e.str_uoff(Gpr::x(22), C_P, offsets.def_arg_reg5)?;
            e.mov_reg(ARG1, C_P)?;
            e.mov_const(ARG2, u64::from(ERTS_PSD_SAVED_CALLS_BUF))?;
            runtime_call(e, addr(rt::erts_psd_get as *const ()))?;
            e.mov_const(
                tmp1_x,
                std::ptr::from_ref(&rt::the_active_code_index) as u64,
            )?;
            e.ldr_uoff(TMP1, tmp1_x, 0)?;
            e.mov_const(TMP2, arinsal_term::ERTS_SAVE_CALLS_CODE_IX as u64)?;
            e.cmp_reg(ARG1, Gpr::xzr(), Shift::Lsl, 0)?;
            e.csel(Gpr::x(24), tmp1_x, TMP2, Cond::Eq)?;
            Ok(())
        });
        emit_leave_runtime(
            code,
            6,
            Update::STACK.union(Update::HEAP).union(Update::X_REGS),
        );
        code.emit(|e| {
            e.ldr_uoff(ARG1, C_P, PROCESS_I)?;
            e.ldr_uoff(TMP1, ARG1, 0)?;
            e.cmp_imm(TMP1, arinsal_term::OP_CALL_NIF_WWW as u16, false)
        });
        code.b_cond(Cond::Eq, dispatch_nif);
        code.emit(|e| e.cmp_imm(TMP1, arinsal_term::OP_CALL_BIF_W as u16, false));
        code.b_cond(Cond::Eq, dispatch_bif);
        code.emit(|e| e.br(ARG1));

        // Processes jump to the exported entries below on the Erlang stack; they are separate
        // from the `_local` labels so the loop never has to know which stack it is on.
        for (entry, local) in [
            (context_switch, context_switch_local),
            (context_switch_simplified, context_switch_simplified_local),
            (do_schedule, do_schedule_local),
        ] {
            code.bind(entry);
            emit_enter_runtime(
                code,
                6,
                Update::STACK.union(Update::HEAP).union(Update::X_REGS),
            );
            code.b(local);
        }
    }

    /// Emits the generated process-exit entry.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:268-286
    // (BeamGlobalAssembler::emit_process_exit), OTP-29.1.1.
    fn emit_process_exit(&mut self) {
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        self.bind(GlobalLabels::ProcessExit);
        let update = Update::HEAP_ALLOC.union(Update::REDUCTIONS);
        emit_enter_runtime(&mut self.code, 6, update);
        self.code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            e.mov_const(ARG2, 0)?;
            e.mov_const(Gpr::x(3), 0)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG3)?;
            runtime_call(e, addr(rt::handle_error as *const ()))
        });
        emit_leave_runtime(&mut self.code, 6, update);
        self.code.cbz(ARG1, do_schedule);
        self.code.emit(|e| {
            e.udf(0xdead);
            Ok(())
        });
    }

    /// Emits `garbage_collect`: ARG3 = HTOP + S_RESERVED + bytes needed, ARG4 = live X
    /// registers.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:99-134 (emit_garbage_collect),
    // OTP-29.1.1.
    fn emit_garbage_collect(&mut self) {
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        let state = self.offsets.state;
        self.bind(GlobalLabels::GarbageCollect);
        let code = &mut self.code;
        code.emit(|e| {
            // emit_enter_runtime_frame.
            e.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -16)?;
            // The words needed, without the S_RESERVED the check added: the collector adds it
            // itself.
            e.sub_reg(ARG2, ARG3, HTOP, Shift::Lsl, 0)?;
            e.lsr_imm(ARG2, ARG2, 3)?;
            e.sub_imm(ARG2, ARG2, arinsal_term::s_reserved() as u16, false)?;
            // Where the process was if it crashes in the collection.
            e.str_uoff(Gpr::x(30), C_P, PROCESS_I)
        });
        let update = Update::HEAP_ALLOC.union(Update::X_REGS);
        emit_enter_runtime(code, 6, update);
        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG3)?;
            // ARG4 (live) is already loaded.
            e.mov_reg(ARG5, FCALLS)?;
            runtime_call(e, addr(rt::erts_garbage_collect_nobump as *const ()))?;
            e.sub_reg(FCALLS, FCALLS, Gpr::w(0), Shift::Lsl, 0)
        });
        emit_leave_runtime(code, 6, update);
        code.emit(|e| {
            // emit_leave_runtime_frame.
            e.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 16)?;
            e.ldr_uoff(TMP1, C_P, state)?;
            e.tst_imm(TMP1, u64::from(arinsal_term::psflg::EXITING.bits()))
        });
        code.b_cond(Cond::Ne, do_schedule);
        code.emit(|e| e.ret(Gpr::x(30)));
    }

    /// Emits `bs_init_bits_shared`: size, extra words and live X count in x3-x5.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1412-1440 (`emit_bs_init_bits_shared`),
    // OTP-29.1.1.
    fn emit_bs_init_bits_shared(&mut self) {
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        let state = self.offsets.state;
        self.bind(GlobalLabels::BsInitBitsShared);
        let code = &mut self.code;
        crate::raise_frag::enter_runtime_frame(code);
        code.emit(|e| {
            e.add_imm(
                ARG3,
                SCHEDULER_REGS,
                crate::arm::beam_asm::ERL_BITS_STATE_REF as u16,
                false,
            )?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            e.mov_reg(ARG1, C_P)
        });
        let update = Update::HEAP_ALLOC
            .union(Update::X_REGS)
            .union(Update::REDUCTIONS);
        emit_enter_runtime(code, 6, update);
        code.emit(|e| runtime_call(e, addr(crate::raw::beam_jit_bs_init_bits as *const ())));
        emit_leave_runtime(code, 6, update);
        crate::raise_frag::leave_runtime_frame(code);
        code.emit(|e| {
            e.ldr_uoff(TMP1, C_P, state)?;
            e.tst_imm(TMP1, u64::from(arinsal_term::psflg::EXITING.bits()))
        });
        code.b_cond(Cond::Ne, do_schedule);
        code.emit(|e| e.ret(Gpr::x(30)));
    }

    /// Beyond erts: appends ARG4 bits to the accumulator in ARG3 and returns it in ARG1, with
    /// `erl_bits_state` at the end of its old contents. An accumulator that has room is
    /// extended here; `erts_bs_private_append_checked` takes the first append after a
    /// collection, the ones that must reallocate and binaries a tracer holds on to.
    /// docs/runtime/binary-append.md.
    // Port of erts/emulator/beam/erl_bits.c (erts_bs_private_append_checked,
    // update_wb_overhead), OTP-29.1.1, for a binary that is writable and large enough.
    fn emit_bs_private_append_shared(&mut self) {
        use crate::common::{bs, process};
        const BOXED: i32 = 2;
        const {
            assert!(process::OLD_HEAP == process::OLD_HTOP + 8);
            assert!(bs::BINARY_FLAGS_OFFSET == 0);
        };
        // ARG3-ARG6 and TMP1-TMP5.
        let (sub_bits, extra_bits, scratch, scratch2) = (ARG3, Gpr::x(3), Gpr::x(4), Gpr::x(5));
        let (bin_ref, old_end, binary) = (Gpr::x(8), Gpr::x(9), Gpr::x(10));
        let (new_end, used_size) = (Gpr::x(11), Gpr::x(12));
        let field = |offset: i32| offset as u32;
        let state = crate::arm::beam_asm::ERL_BITS_STATE_REF as i16;
        self.bind(GlobalLabels::BsPrivateAppendShared);
        let code = &mut self.code;
        let runtime = code.new_label();
        code.emit(|e| {
            e.ldur(bin_ref, sub_bits, (bs::SUB_BITS_ORIG_OFFSET - BOXED) as i16)?;
            e.ldur(old_end, sub_bits, (bs::SUB_BITS_END_OFFSET - BOXED) as i16)?;
            e.ldur(binary, bin_ref, (bs::BIN_REF_VAL_OFFSET - BOXED) as i16)?;
            e.add_reg(new_end, old_end, extra_bits, Shift::Lsl, 0)?;
            e.add_imm(used_size, new_end, 7, false)?;
            e.lsr_imm(used_size, used_size, 3)?;
            e.ldr_uoff(scratch, binary, field(bs::BINARY_FLAGS_OFFSET))?;
            e.ldr_uoff(scratch2, binary, field(bs::BINARY_ORIG_SIZE_OFFSET))?;
            e.and_imm(scratch, scratch, bs::BIN_FLAGS_APPENDING)?;
            e.cmp_imm(scratch, bs::BIN_FLAGS_APPENDING as u16, false)
        });
        code.b_cond(Cond::Ne, runtime);
        code.emit(|e| e.cmp_reg(scratch2, used_size, Shift::Lsl, 0));
        code.b_cond(Cond::Cc, runtime);
        code.emit(|e| {
            e.stur(new_end, sub_bits, (bs::SUB_BITS_END_OFFSET - BOXED) as i16)?;
            e.str_uoff(used_size, binary, field(bs::BINARY_APPARENT_SIZE_OFFSET))?;
            e.add_imm(binary, binary, bs::BINARY_ORIG_BYTES_OFFSET as u16, false)?;
            e.stp(binary, old_end, SCHEDULER_REGS, state)?;

            // update_wb_overhead: whole words, charged to the generation that holds the BinRef.
            e.add_imm(old_end, old_end, 7, false)?;
            e.lsr_imm(used_size, used_size, 3)?;
            e.sub_reg(used_size, used_size, old_end, Shift::Lsr, 6)?;
            e.add_imm(new_end, C_P, process::OLD_HTOP as u16, false)?;
            e.ldp(scratch, scratch2, new_end, 0)?;
            e.cmp_reg(bin_ref, scratch2, Shift::Lsl, 0)?;
            // Below `old_heap`: carry set, as for an address at or above `old_htop`.
            e.ccmp_reg(bin_ref, scratch, 0b0010, Cond::Cs)?;
            e.add_imm(scratch, C_P, process::BIN_OLD_VHEAP as u16, false)?;
            e.add_imm(scratch2, C_P, process::OFF_HEAP_OVERHEAD as u16, false)?;
            e.csel(scratch, scratch, scratch2, Cond::Cc)?;
            e.ldr_uoff(scratch2, scratch, 0)?;
            e.add_reg(scratch2, scratch2, used_size, Shift::Lsl, 0)?;
            e.str_uoff(scratch2, scratch, 0)?;
            e.mov_reg(ARG1, sub_bits)?;
            e.ret(Gpr::x(30))
        });

        code.bind(runtime);
        crate::raise_frag::enter_runtime_frame(code);
        code.emit(|e| {
            e.add_imm(ARG1, SCHEDULER_REGS, state as u16, false)?;
            e.mov_reg(ARG2, C_P)
        });
        emit_enter_runtime(code, 6, Update::NONE);
        let append = crate::raw::erts_bs_private_append_checked as *const ();
        code.emit(|e| runtime_call(e, addr(append)));
        emit_leave_runtime(code, 6, Update::NONE);
        crate::raise_frag::leave_runtime_frame(code);
        code.emit(|e| e.ret(Gpr::x(30)));
    }

    /// Emits `dispatch_return`: the caller's `x30` is the return address to resume at.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_dispatch_return), OTP-29.1.1.
    fn emit_dispatch_return(&mut self) {
        let context_switch = self.label(GlobalLabels::ContextSwitchSimplified);
        self.bind(GlobalLabels::DispatchReturn);
        self.code.emit(|e| {
            // `context_switch_simplified` receives the resume PC in ARG3.
            e.mov_reg(ARG3, Gpr::x(30))?;
            e.str_uoff(Gpr::xzr(), C_P, PROCESS_CURRENT)?;
            e.mov_const(TMP2, 1)?;
            e.strb_uoff(TMP2, C_P, PROCESS_ARITY)
        });
        self.code.b(context_switch);
    }

    /// Emits `i_test_yield_shared`: x2 holds the function's entry address.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3086-3095 (emit_i_test_yield_shared),
    // OTP-29.1.1.
    fn emit_i_test_yield_shared(&mut self) {
        self.emit_yield_at_entry(GlobalLabels::ITestYieldShared, test_yield_return_offset());
    }

    /// Beyond erts: `i_test_yield_shared` of a function whose body starts at
    /// `NIFABLE_BODY_OFFSET`.
    fn emit_i_test_yield_nifable_shared(&mut self) {
        self.emit_yield_at_entry(
            GlobalLabels::ITestYieldNifableShared,
            crate::common::beam_asm_h::NIFABLE_BODY_OFFSET,
        );
    }

    /// Switches out a process that resumes `return_offset` bytes after the function entry x2.
    fn emit_yield_at_entry(&mut self, fragment: GlobalLabels, return_offset: usize) {
        let context_switch = self.label(GlobalLabels::ContextSwitchSimplified);
        self.bind(fragment);
        self.code.emit(|e| {
            e.sub_imm(ARG2, ARG3, CODE_MFA_BYTES, false)?;
            e.add_imm(ARG3, ARG3, return_offset as u16, false)?;
            e.str_uoff(ARG2, C_P, PROCESS_CURRENT)?;
            e.ldr_uoff(Gpr::w(9), ARG2, CODE_MFA_ARITY)?;
            e.strb_uoff(TMP2, C_P, PROCESS_ARITY)
        });
        self.code.b(context_switch);
    }
}

impl BeamGlobalAssembler {
    /// `bs_get_tail_shared`: ARG1 is the match context; returns the rest of its bits as a
    /// sub-bitstring in ARG1, built on the heap the caller's GC test reserved.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:407-437 (emit_bs_get_tail_shared),
    // OTP-29.1.1.
    fn emit_bs_get_tail_shared(&mut self) {
        const ERL_SUB_BITS_BASE_FLAGS: u32 = 8;
        const ERL_SUB_BITS_START: i16 = 16;
        const ERL_SUB_BITS_ORIG: u32 = 32;
        const ERL_SUB_BITS_FLAG_MASK: u64 = 3;
        const TAG_PTR_MASK: u64 = 7;
        let tmp1 = Gpr::x(8);
        let (arg4, arg5, arg6) = (Gpr::x(3), Gpr::x(4), Gpr::x(5));
        self.bind(GlobalLabels::BsGetTailShared);
        self.code.emit(|e| {
            e.and_imm(tmp1, ARG1, !TAG_PTR_MASK)?;
            e.ldr_uoff(arg4, tmp1, ERL_SUB_BITS_BASE_FLAGS)?;
            e.ldr_uoff(ARG2, tmp1, ERL_SUB_BITS_ORIG)?;
            e.and_imm(arg4, arg4, !ERL_SUB_BITS_FLAG_MASK)?;
            e.and_imm(ARG3, ARG2, !TAG_PTR_MASK)?;
            e.and_imm(ARG2, ARG2, TAG_PTR_MASK)?;
            // Extracted size = sb->end - sb->start.
            e.ldp(arg5, tmp1, tmp1, ERL_SUB_BITS_START)?;
            e.sub_reg(arg6, tmp1, arg5, Shift::Lsl, 0)?;
            e.add_imm(ARG1, C_P, crate::common::process::HTOP as u16, false)
        });
        crate::raise_frag::enter_runtime_frame(&mut self.code);
        // `emit_enter_runtime<eHeapOnlyAlloc>()`: erts' default `live` is
        // `num_register_backed_xregs`, so X4/X5 (caller-saved x15/x16) survive the C call.
        let live = super::beam_asm::NUM_REGISTER_BACKED_XREGS as usize;
        emit_enter_runtime(&mut self.code, live, Update::HEAP);
        self.code
            .emit(|e| runtime_call(e, addr(crate::raw::erts_build_sub_bitstring as *const ())));
        emit_leave_runtime(&mut self.code, live, Update::HEAP);
        crate::raise_frag::leave_runtime_frame(&mut self.code);
        self.code.emit(|e| e.ret(Gpr::x(30)));
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1362-1401, OTP-29.1.1.
    // TMP1 addresses the current byte, ARG3 holds its occupied bit count, ARG4
    // holds the field width, and ARG8 holds the bytes in little-endian order.
    fn emit_store_unaligned(&mut self) {
        self.bind(GlobalLabels::StoreUnaligned);
        let write_next = self.code.new_label();
        let done = self.code.new_label();
        let left_bit_offset = Gpr::x(2);
        let right_bit_offset = Gpr::x(13);
        let num_bits = Gpr::x(3);
        let bitdata = Gpr::x(7);
        let pointer = crate::arm::beam_asm::TMP1;
        let tmp4 = Gpr::x(11);
        let tmp5 = Gpr::x(12);
        self.code.emit(|e| {
            e.ldrb_uoff(Gpr::w(12), pointer, 0)?;
            e.and_imm(tmp4, bitdata, 0xff)?;
            e.lsr_reg(tmp4, tmp4, left_bit_offset)?;
            e.lsl_reg(tmp5, tmp5, left_bit_offset)?;
            e.and_imm(tmp5, tmp5, !0xffu64)?;
            e.lsr_reg(tmp5, tmp5, left_bit_offset)?;
            e.orr_reg(
                tmp5,
                tmp4,
                Shifted {
                    reg: tmp5,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.strb_post(Gpr::w(12), pointer, 1)?;
            e.mov_const(right_bit_offset, 8)?;
            e.sub_reg(
                right_bit_offset,
                right_bit_offset,
                left_bit_offset,
                Shift::Lsl,
                0,
            )?;
            e.rev64(bitdata, bitdata)?;
            e.lsl_reg(bitdata, bitdata, right_bit_offset)?;
            e.subs_reg(num_bits, num_bits, right_bit_offset, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Le, done);
        self.code.bind(write_next);
        self.code.emit(|e| {
            e.ror_imm(bitdata, bitdata, 56)?;
            e.strb_post(Gpr::w(7), pointer, 1)?;
            e.subs_imm(num_bits, num_bits, 8, false)
        });
        self.code.b_cond(Cond::Gt, write_next);
        self.code.bind(done);
        self.code.emit(|e| e.ret(Gpr::x(30)));
    }
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1002-1019, OTP-29.1.1.
    fn emit_bs_create_bin_error_shared(&mut self) {
        self.bind(GlobalLabels::BsCreateBinErrorShared);
        let raise = self.label(GlobalLabels::RaiseExceptionShared);
        self.code.emit(|e| e.mov_reg(Gpr::x(25), Gpr::x(30)));
        emit_enter_runtime(&mut self.code, 0, Update::HEAP_ALLOC);
        self.code.emit(|e| {
            e.mov_reg(ARG2, Gpr::x(3))?;
            e.mov_reg(Gpr::x(3), ARG1)?;
            e.mov_reg(ARG1, C_P)?;
            runtime_call(
                e,
                addr(crate::raw::beam_jit_bs_construct_fail_info as *const ()),
            )
        });
        emit_leave_runtime(&mut self.code, 0, Update::HEAP_ALLOC);
        self.code.emit(|e| {
            e.mov_reg(Gpr::x(3), Gpr::xzr())?;
            e.mov_reg(ARG2, Gpr::x(25))
        });
        self.code.b(raise);
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:621, OTP-29.1.1.
    fn emit_bs_get_utf8_short_shared(&mut self) {
        self.code
            .bind(self.label(GlobalLabels::BsGetUtf8ShortShared));
        let decoder = self.label(GlobalLabels::BsGetUtf8Shared);
        let bitdata = ARG2;
        let bin_position = ARG3;
        let bin_base = Gpr::x(3);
        let tmp1 = Gpr::x(8);
        let tmp3 = Gpr::x(10);
        let tmp4 = Gpr::x(11);
        let tmp5 = Gpr::x(12);
        let two = self.code.new_label();
        let three_or_more = self.code.new_label();
        let four = self.code.new_label();
        let read_done = self.code.new_label();
        let ascii = self.code.new_label();
        let error = self.code.new_label();

        self.code.emit(|e| e.lsr_imm(bitdata, bitdata, 3));
        self.code.cbz(bitdata, error);
        self.code.emit(|e| {
            e.sub_reg(tmp5, Gpr::xzr(), bitdata, Shift::Lsl, 3)?;
            e.mov_const(tmp4, u64::MAX)?;
            e.lsl_reg(tmp4, tmp4, tmp5)?;
            e.ands_imm(tmp1, bin_position, 7)?;
            e.cinc(bitdata, bitdata, Cond::Ne)?;
            e.add_reg(TMP2, bin_base, bin_position, Shift::Lsr, 3)?;
            e.cmp_imm(bitdata, 2, false)
        });
        self.code.b_cond(Cond::Eq, two);
        self.code.b_cond(Cond::Hi, three_or_more);
        self.code.emit(|e| e.ldrb_uoff(Gpr::w(1), TMP2, 0));
        self.code.b(read_done);

        self.code.bind(two);
        self.code.emit(|e| e.ldrh_uoff(Gpr::w(1), TMP2, 0));
        self.code.b(read_done);

        self.code.bind(three_or_more);
        self.code.emit(|e| e.cmp_imm(bitdata, 3, false));
        self.code.b_cond(Cond::Ne, four);
        self.code.emit(|e| {
            e.ldrh_uoff(Gpr::w(1), TMP2, 0)?;
            e.ldrb_uoff(Gpr::w(10), TMP2, 2)?;
            e.orr_reg(
                bitdata,
                bitdata,
                Shifted {
                    reg: tmp3,
                    shift: Shift::Lsl,
                    amount: 16,
                },
            )
        });
        self.code.b(read_done);

        self.code.bind(four);
        self.code.emit(|e| e.ldr_uoff(Gpr::w(1), TMP2, 0));
        self.code.bind(read_done);
        self.code.emit(|e| {
            e.rev64(bitdata, bitdata)?;
            e.lsl_reg(bitdata, bitdata, tmp1)?;
            e.and_reg(
                bitdata,
                bitdata,
                Shifted {
                    reg: tmp4,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )
        });
        self.code.tbz(bitdata, 63, ascii);
        self.code.b(decoder);

        self.code.bind(ascii);
        self.code.emit(|e| {
            e.add_imm(bin_position, bin_position, 8, false)?;
            e.str_uoff(bin_position, ARG1, 16)?;
            e.mov_const(ARG1, 0xf)?;
            e.orr_reg(
                ARG1,
                ARG1,
                Shifted {
                    reg: bitdata,
                    shift: Shift::Lsr,
                    amount: 52,
                },
            )?;
            e.ret(Gpr::x(30))
        });
        self.code.bind(error);
        self.code.emit(|e| {
            e.mov_const(ARG1, 0)?;
            e.ret(Gpr::x(30))
        });
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:712, OTP-29.1.1.
    fn emit_bs_get_utf8_shared(&mut self) {
        self.code.bind(self.label(GlobalLabels::BsGetUtf8Shared));
        let bitdata = ARG2;
        let bin_position = ARG3;
        let byte_count = Gpr::x(3);
        let tmp1 = Gpr::x(8);
        let tmp3 = Gpr::x(10);
        let shift = Gpr::x(11);
        let control_mask = Gpr::x(12);
        let error_mask = Gpr::x(13);
        self.code.emit(|e| {
            e.cls(byte_count, bitdata)?;
            e.add_imm(byte_count, byte_count, 1, false)?;
            e.lsl_reg(bitdata, bitdata, byte_count)?;
            e.lsr_reg(bitdata, bitdata, byte_count)?;
            e.mov_const(shift, 64)?;
            e.sub_reg(shift, shift, byte_count, Shift::Lsl, 3)?;
            e.lsr_reg(bitdata, bitdata, shift)?;
            e.mov_const(error_mask, 0x0080_8080 << 32)?;
            e.lsr_reg(error_mask, error_mask, shift)?;
            e.orr_reg(
                control_mask,
                error_mask,
                Shifted {
                    reg: error_mask,
                    shift: Shift::Lsr,
                    amount: 1,
                },
            )?;
            e.and_reg(
                tmp3,
                bitdata,
                Shifted {
                    reg: control_mask,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.cmp_reg(tmp3, error_mask, Shift::Lsl, 0)?;

            e.ubfx(tmp1, bitdata, 8, 6)?;
            e.ubfx(TMP2, bitdata, 16, 6)?;
            e.ubfx(tmp3, bitdata, 24, 3)?;
            e.ubfx(bitdata, bitdata, 0, 6)?;
            e.orr_reg(
                bitdata,
                bitdata,
                Shifted {
                    reg: tmp1,
                    shift: Shift::Lsl,
                    amount: 6,
                },
            )?;
            e.orr_reg(
                bitdata,
                bitdata,
                Shifted {
                    reg: TMP2,
                    shift: Shift::Lsl,
                    amount: 12,
                },
            )?;
            e.orr_reg(
                bitdata,
                bitdata,
                Shifted {
                    reg: tmp3,
                    shift: Shift::Lsl,
                    amount: 18,
                },
            )?;
            e.mov_const(tmp1, 0x10ffff)?;
            e.ccmp_reg(bitdata, tmp1, 0b0010, Cond::Eq)?;
            e.lsr_imm(tmp1, bitdata, 11)?;
            const SURROGATE_PREFIX: u8 = (0xd800u16 >> 11) as u8;
            e.ccmp_imm(tmp1, SURROGATE_PREFIX, 0b0100, Cond::Ls)?;
            e.csel(byte_count, byte_count, Gpr::xzr(), Cond::Ne)?;

            // In the reconstructed scalar, an overlong sequence has no bits above
            // position 7, 11 or 16 for lengths of two, three or four, respectively.
            e.lsl_imm(tmp1, byte_count, 2)?;
            e.cmp_imm(byte_count, 4, false)?;
            e.csetm(TMP2, Cond::Ne)?;
            e.add_reg(tmp1, tmp1, TMP2, Shift::Lsl, 0)?;
            e.mov_const(TMP2, 0xf)?;
            e.lsr_reg(tmp1, bitdata, tmp1)?;
            e.cmp_imm(tmp1, 0, false)?;
            e.sub_imm(tmp1, byte_count, 2, false)?;
            e.ccmp_imm(tmp1, 2, 0b0010, Cond::Ne)?;

            // A failed decode leaves the cursor unchanged and clears the result tag.
            e.csel(byte_count, byte_count, Gpr::xzr(), Cond::Ls)?;
            e.csel(TMP2, TMP2, Gpr::xzr(), Cond::Ls)?;
            e.add_reg(bin_position, bin_position, byte_count, Shift::Lsl, 3)?;
            e.str_uoff(bin_position, ARG1, 16)?;
            e.orr_reg(
                ARG1,
                TMP2,
                Shifted {
                    reg: bitdata,
                    shift: Shift::Lsl,
                    amount: 4,
                },
            )?;
            e.ret(Gpr::x(30))
        });
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1024-1058, OTP-29.1.1.
    fn emit_get_sint64_shared(&mut self) {
        self.bind(GlobalLabels::GetSint64Shared);
        let success = self.code.new_label();
        let not_bignum = self.code.new_label();
        let tmp1 = crate::arm::beam_asm::TMP1;
        let tmp3 = Gpr::x(10);
        self.code.tbnz(ARG1, 0, not_bignum);
        self.code.emit(|e| {
            e.and_imm(tmp3, ARG1, !3u64)?;
            e.ldr_uoff(tmp1, tmp3, 0)?;
            e.ldr_uoff(TMP2, tmp3, 8)?;
            e.and_imm(tmp1, tmp1, 0x3c)?;
            e.cmp_imm(tmp1, 0x8, false)
        });
        self.code.b_cond(Cond::Eq, success);
        self.code.emit(|e| e.cmp_imm(tmp1, 0xc, false));
        self.code.b_cond(Cond::Ne, not_bignum);
        self.code
            .emit(|e| e.sub_reg(TMP2, Gpr::xzr(), TMP2, Shift::Lsl, 0));
        self.code.bind(success);
        self.code.emit(|e| {
            e.mov_reg(ARG1, TMP2)?;
            e.ands_reg(
                Gpr::xzr(),
                tmp1,
                Shifted {
                    reg: tmp1,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.ret(Gpr::x(30))
        });
        self.code.bind(not_bignum);
        self.code.emit(|e| {
            let zero = Gpr::xzr();
            e.ands_reg(
                zero,
                zero,
                Shifted {
                    reg: zero,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.ret(Gpr::x(30))
        });
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1220-1263, OTP-29.1.1.
    fn emit_construct_utf8_shared(&mut self) {
        self.bind(GlobalLabels::ConstructUtf8Shared);
        let more = self.code.new_label();
        let four = self.code.new_label();
        let tmp1 = crate::arm::beam_asm::TMP1;
        let num_bits = Gpr::x(3);
        self.code.emit(|e| e.cmp_imm(ARG1, 0x800, false));
        self.code.b_cond(Cond::Cs, more);
        self.code.emit(|e| {
            e.ubfiz(tmp1, ARG1, 8, 6)?;
            e.mov_const(TMP2, 0x80c0)?;
            e.orr_reg(
                tmp1,
                tmp1,
                Shifted {
                    reg: ARG1,
                    shift: Shift::Lsr,
                    amount: 6,
                },
            )?;
            e.mov_const(num_bits, 16)?;
            e.orr_reg(
                ARG1,
                tmp1,
                Shifted {
                    reg: TMP2,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.ret(Gpr::x(30))
        });
        self.code.bind(more);
        self.code.emit(|e| e.lsr_imm(tmp1, ARG1, 16));
        self.code.cbnz(tmp1, four);
        self.code.emit(|e| {
            e.lsl_imm(tmp1, ARG1, 2)?;
            e.ubfiz(TMP2, ARG1, 16, 6)?;
            e.and_imm(tmp1, tmp1, 0x3f00)?;
            e.mov_const(num_bits, 24)?;
            e.orr_reg(
                tmp1,
                tmp1,
                Shifted {
                    reg: ARG1,
                    shift: Shift::Lsr,
                    amount: 12,
                },
            )?;
            e.orr_reg(
                tmp1,
                tmp1,
                Shifted {
                    reg: TMP2,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.mov_const(TMP2, 0x8080e0)?;
            e.orr_reg(
                ARG1,
                tmp1,
                Shifted {
                    reg: TMP2,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.ret(Gpr::x(30))
        });
        self.code.bind(four);
        self.code.emit(|e| {
            e.lsl_imm(tmp1, ARG1, 10)?;
            e.lsr_imm(TMP2, ARG1, 4)?;
            e.and_imm(tmp1, tmp1, 0x3f0000)?;
            e.and_imm(TMP2, TMP2, 0x3f00)?;
            e.bfxil(tmp1, ARG1, 18, 14)?;
            e.mov_const(num_bits, 32)?;
            e.bfi(tmp1, ARG1, 24, 6)?;
            e.orr_reg(
                tmp1,
                tmp1,
                Shifted {
                    reg: TMP2,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.mov_const(TMP2, 0x808080f0)?;
            e.orr_reg(
                ARG1,
                tmp1,
                Shifted {
                    reg: TMP2,
                    shift: Shift::Lsl,
                    amount: 0,
                },
            )?;
            e.ret(Gpr::x(30))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_main_matches_reviewed_erts_shape() {
        let mut code = CodeBuffer::new();
        let labels = GLOBAL_LABELS
            .iter()
            .map(|_| code.new_label())
            .collect::<Vec<_>>();
        let mut assembler = BeamGlobalAssembler {
            code,
            labels,
            offsets: ProcessOffsets {
                state: crate::common::process::erts_host_offset(624) as u32,
                sig_qs_save: 0,
                message_term: 0,
                def_arg_reg5: crate::common::process::erts_host_offset(184) as u32,
            },
            memory: None,
            code_size: 0,
            ptrs: Vec::new(),
        };

        assembler.emit_process_main();
        assembler.emit_process_exit();
        for label in [GlobalLabels::DispatchNif, GlobalLabels::DispatchBif] {
            assembler.bind(label);
            assembler.code.emit(|e| e.ret(Gpr::x(30)));
        }

        let main = assembler.label(GlobalLabels::ProcessMain);
        let exit = assembler.label(GlobalLabels::ProcessExit);
        let context_switch = assembler.label(GlobalLabels::ContextSwitch);
        let context_switch_simplified = assembler.label(GlobalLabels::ContextSwitchSimplified);
        let do_schedule = assembler.label(GlobalLabels::DoSchedule);
        let (words, table) = assembler.code.finish_with_labels().unwrap();
        let mut actual = format!(
            "# entries process_main={} process_exit={} context_switch={} context_switch_simplified={} do_schedule={}\n",
            table[&main],
            table[&exit],
            table[&context_switch],
            table[&context_switch_simplified],
            table[&do_schedule],
        );
        let bytes = words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<_>>();
        let symbols = [
            ("erts_schedule", addr(rt::erts_schedule as *const ())),
            (
                "copy_in_registers",
                addr(rt::copy_in_registers as *const ()),
            ),
            (
                "copy_out_registers",
                addr(rt::copy_out_registers as *const ()),
            ),
            ("erts_psd_get", addr(rt::erts_psd_get as *const ())),
            (
                "check_monitor_long_schedule",
                addr(rt::check_monitor_long_schedule as *const ()),
            ),
            (
                "erts_timestamp_millis",
                addr(rt::erts_timestamp_millis as *const ()),
            ),
            (
                "erts_system_monitor_long_schedule",
                std::ptr::from_ref(&rt::erts_system_monitor_long_schedule) as usize,
            ),
            (
                "the_active_code_index",
                std::ptr::from_ref(&rt::the_active_code_index) as usize,
            ),
            ("handle_error", addr(rt::handle_error as *const ())),
        ];
        let lines = crate::arm::dump::disassemble(&bytes)
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>();
        for (offset, word, mnemonic) in symbolize(&lines, &symbols) {
            actual.push_str(&format!("{offset:04x}: {word} {mnemonic}\n"));
        }
        let expected = include_str!("../../tests/fixtures/process_main_arm64.asm");
        // The fixture was reviewed with GNU objdump; macOS has LLVM's, whose operand syntax
        // differs. The encodings are what the review fixed, so those are compared there.
        #[cfg(target_vendor = "apple")]
        let (actual, expected) = (encodings(&actual), encodings(expected));
        similar_asserts::assert_eq!(actual, expected);
    }

    /// The header line and the `offset: word` of each instruction line.
    #[cfg(target_vendor = "apple")]
    fn encodings(listing: &str) -> String {
        listing
            .lines()
            .map(|line| {
                if line.starts_with('#') {
                    line.to_owned()
                } else {
                    line.split_whitespace()
                        .take(2)
                        .collect::<Vec<_>>()
                        .join(" ")
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The listing with each `mov`/`movk` sequence that builds a symbol's link-time address
    /// shown as that symbol: the words and immediates change with every link, the sequence
    /// and its length (three moves for a 48-bit user address) do not.
    fn symbolize(
        lines: &[(usize, (String, String))],
        symbols: &[(&str, usize)],
    ) -> Vec<(usize, String, String)> {
        fn imm(text: &str) -> Option<u64> {
            let hex = text.trim().trim_start_matches('#').trim_start_matches("0x");
            u64::from_str_radix(hex, 16).ok()
        }
        let mut out = Vec::new();
        let mut index = 0;
        while index < lines.len() {
            let (offset, (word, mnemonic)) = &lines[index];
            let start = mnemonic
                .strip_prefix("mov ")
                .and_then(|rest| rest.split_once(", #"))
                .and_then(|(reg, rest)| Some((reg.to_string(), imm(rest.split(' ').next()?)?)));
            if let Some((reg, mut value)) = start {
                let mut end = index + 1;
                let prefix = format!("movk {reg}, #");
                while let Some(rest) = lines.get(end).and_then(|l| l.1.1.strip_prefix(&prefix)) {
                    let (chunk, shift) = rest.split_once(", lsl #").unwrap();
                    let shift: u32 = shift.trim().parse().unwrap();
                    value = (value & !(0xffff << shift)) | (imm(chunk).unwrap() << shift);
                    end += 1;
                }
                if let Some((name, _)) =
                    symbols.iter().find(|(_, address)| *address as u64 == value)
                {
                    for (i, (offset, _)) in lines[index..end].iter().enumerate() {
                        let op = if i == 0 { "mov" } else { "movk" };
                        out.push((*offset, "--------".into(), format!("{op} {reg}, ={name}")));
                    }
                    index = end;
                    continue;
                }
            }
            out.push((*offset, word.clone(), mnemonic.clone()));
            index += 1;
        }
        out
    }
}
