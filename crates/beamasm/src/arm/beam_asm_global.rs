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
    buf::{BufferError, CodeBuffer, Label},
    enc::{Cond, Gpr, Shift},
    exec::{CodeMemory, ExecError},
};

use crate::{
    Update,
    dispatch::DispatchRuntimeHelpers,
    emit_enter_runtime, emit_leave_runtime,
    receive::{DecodeDistHook, ReceiveHelperHook, WaitHook},
};

pub use crate::common::process_offsets::ProcessOffsets;

/// Runtime symbols embedded by the generated scheduler loop.
///
/// These are emission inputs, matching the direct `runtime_call` relocations in erts' global
/// assembler. The VM supplies the addresses of its C ABI functions; standalone assembler tests
/// use fixed addresses so their instruction fixture is deterministic.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessMainRuntime {
    /// `erts_schedule`.
    pub schedule: usize,
    /// `copy_in_registers`.
    pub copy_in_registers: usize,
    /// `copy_out_registers`.
    pub copy_out_registers: usize,
    /// `erts_psd_get`.
    pub psd_get: usize,
    /// `check_monitor_long_schedule`.
    pub check_monitor_long_schedule: usize,
    /// `erts_timestamp_millis`.
    pub timestamp_millis: usize,
    /// `erts_system_monitor_long_schedule`.
    pub system_monitor_long_schedule: usize,
    /// `the_active_code_index`.
    pub active_code_index: usize,
}

#[derive(Clone, Copy)]
struct ProcessMainLocalLabels {
    context_switch_simplified: Label,
    do_schedule: Label,
}

#[derive(Clone, Copy)]
struct ProcessMainLocalOffsets {
    context_switch_simplified: usize,
    do_schedule: usize,
}

const C_P: Gpr = Gpr::x(21);
const HTOP: Gpr = Gpr::x(23);
const FCALLS: Gpr = Gpr::w(22);
const ARG1: Gpr = Gpr::x(0);
const ARG5: Gpr = Gpr::w(4);
const TMP1: Gpr = Gpr::w(8);
const SUPER_TMP: Gpr = Gpr::x(17);
const SCHEDULER_REGS: Gpr = Gpr::x(19);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const TMP2: Gpr = Gpr::x(9);
const PROCESS_I: u32 = crate::common::process::I as u32;
const PROCESS_ARITY: u16 = crate::common::process::ARITY as u16;
const PROCESS_CURRENT: u32 = crate::common::process::CURRENT as u32;
const CODE_MFA_BYTES: u16 = 24;
const CODE_MFA_ARITY: u32 = 16;

/// Bytes between a function's entry and the instruction after its `i_test_yield`: the
/// breakpoint trampoline (`str`, `b`, `bl`) and the `adr`, `subs`, `b.le` of the test itself.
// Port of erts/emulator/beam/jit/arm/instr_common.cpp (TEST_YIELD_RETURN_OFFSET),
// OTP-29.1.1.
pub(crate) const TEST_YIELD_RETURN_OFFSET: usize = 24;

/// Entry-relative offset of the `i_test_yield` of a function: right after its trampoline.
pub(crate) const FUNC_PROLOGUE_SIZE: usize = 12;

/// The error of a fragment that cannot be emitted.
pub(crate) fn fail(_: BufferError) -> ExecError {
    ExecError::InvalidSize("global fragment")
}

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
        const GLOBAL_LABELS: &[GlobalLabels] = &[$(GlobalLabels::$name,)*];
    };
}

global_labels! {
    GarbageCollect = "garbage_collect",
    BsInitBitsShared = "bs_init_bits_shared",
    DoSchedule = "do_schedule",
    DispatchReturn = "dispatch_return",
    ITestYieldShared = "i_test_yield_shared",
    ContextSwitchSimplified = "context_switch_simplified",
    Raise = "raise",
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
    WaitUnlockedShared = "wait_unlocked_shared",
    WaitLockedShared = "wait_locked_shared",
    ExportTrampoline = "export_trampoline",
    CallLightBifShared = "call_light_bif_shared",
    IBreakpointTrampolineShared = "i_breakpoint_trampoline_shared",
    ILineBreakpointTrampolineShared = "i_line_breakpoint_trampoline_shared",
    ILineBreakpointCleanup = "i_line_breakpoint_cleanup",
    RunProcess = "beam_run_process",
    SaveCallsExport = "save_calls_export",
    ApplyFunShared = "apply_fun_shared",
    UnloadedFun = "unloaded_fun",
    SaveCallsFun = "save_calls_fun",
    CallNifEarly = "call_nif_early",
    CallNifShared = "call_nif_shared",
    DispatchNif = "dispatch_nif",
    CallNifYieldHelper = "call_nif_yield_helper",
    CallBifShared = "call_bif_shared",
    DispatchBif = "dispatch_bif",
    // The export trampoline's raise path: pops its host frame, then `handle_error`.
    RaiseExceptionFrame = "raise_exception_frame",
    BifIsEqExactShared = "bif_is_eq_exact_shared",
    BifIsNeExactShared = "bif_is_ne_exact_shared",
    IsEqExactListShared = "is_eq_exact_list_shared",
    ArithCompareShared = "arith_compare_shared",
    BifElementGuardShared = "bif_element_guard_shared",
    BifExportTrap = "bif_export_trap",
    NewMapShared = "new_map_shared",
    IGetMapElementShared = "i_get_map_element_shared",
    IGetMapElementHashShared = "i_get_map_element_hash_shared",
    UpdateMapSingleExactBodyShared = "update_map_single_exact_body_shared",
    UpdateMapSingleAssocShared = "update_map_single_assoc_shared",
    UpdateMapAssocShared = "update_map_assoc_shared",
    UpdateMapExactGuardShared = "update_map_exact_guard_shared",
    UpdateMapExactBodyShared = "update_map_exact_body_shared",
    // Declared for the `process_main` slices, which bind them.
    ProcessExit = "process_exit",
    ProcessMain = "process_main",
    ContextSwitch = "context_switch",
}

/// The arithmetic fragments, in the order [`crate::raise_frag::ArithFragments`] lists them.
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

/// `ga->get_*()` entries every module calls: `dispatch_return`, `i_test_yield_shared`,
/// `context_switch_simplified`, `do_schedule`, `garbage_collect` and `bs_init_bits_shared`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct YieldEntries {
    /// `dispatch_return`.
    pub dispatch_return: usize,
    /// `i_test_yield_shared`.
    pub i_test_yield_shared: usize,
    /// `context_switch_simplified`.
    pub context_switch: usize,
    /// `garbage_collect`.
    pub garbage_collect: usize,
    /// `do_schedule`, used when a runtime helper exits the current process.
    pub do_schedule: usize,
    /// `bs_init_bits_shared`, including the exiting-state handoff.
    pub bs_init_bits_shared: usize,
}

/// erts `class BeamGlobalAssembler`: the one assembler of every global fragment.
// Port of erts/emulator/beam/jit/arm/beam_asm_global.hpp.pl (class BeamGlobalAssembler),
// OTP-29.1.1.
pub struct BeamGlobalAssembler {
    pub(super) code: CodeBuffer,
    /// `labels`: one predeclared label per [`GlobalLabels`].
    labels: Vec<Label>,
    /// The `offsetof` values of the VM's `Process` the fragments compile in.
    pub(super) offsets: ProcessOffsets,
    /// `erts_garbage_collect_nobump` (erl_gc.c): `int (Process *p, Uint need, Eterm *objv,
    /// int nobj, int fcalls)`, the reductions spent.
    garbage_collect_nobump: usize,
    /// `handle_error` (beam_common.c).
    pub(super) handle_error: usize,
    /// `erts_sanitize_freason` (beam_common.c).
    pub(super) sanitize_freason: usize,
    /// `erts_proc_sig_receive_helper` (erl_proc_sig_queue.c).
    pub(super) receive_helper: ReceiveHelperHook,
    /// `beam_jit_decode_dist` (beam_jit_common.cpp).
    pub(super) decode_dist: DecodeDistHook,
    /// `beam_jit_wait_unlocked` (beam_jit_common.cpp).
    pub(super) wait_unlocked: WaitHook,
    /// `beam_jit_wait_locked` (beam_jit_common.cpp).
    pub(super) wait_locked: WaitHook,
    /// The runtime functions the dispatch fragments call by address.
    pub(super) dispatch: DispatchRuntimeHelpers,
    /// Runtime addresses embedded by `emit_process_main`.
    process_main_runtime: ProcessMainRuntime,
    /// The scheduler loop's `context_switch_simplified` and `do_schedule` entries.
    process_main_local_labels: Option<ProcessMainLocalLabels>,
    process_main_local_offsets: Option<ProcessMainLocalOffsets>,
    memory: Option<CodeMemory>,
    /// The offset of every bound label in `memory`, indexed by [`GlobalLabels`].
    ptrs: Vec<Option<usize>>,
}

impl BeamGlobalAssembler {
    /// Emits every fragment in [`GlobalLabels`] order into one buffer and places it in
    /// executable memory. The runtime addresses are the erts runtime symbols the fragments
    /// `runtime_call`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp (BeamGlobalAssembler::
    // BeamGlobalAssembler, the emit_* list and the codegen that follows), OTP-29.1.1.
    #[expect(
        clippy::too_many_arguments,
        reason = "the runtime symbols erts reaches through its C headers"
    )]
    pub fn new(
        offsets: ProcessOffsets,
        garbage_collect_nobump: usize,
        handle_error: usize,
        sanitize_freason: usize,
        receive_helper: ReceiveHelperHook,
        decode_dist: DecodeDistHook,
        wait_unlocked: WaitHook,
        wait_locked: WaitHook,
        dispatch: DispatchRuntimeHelpers,
        process_main_runtime: ProcessMainRuntime,
    ) -> Result<Self, ExecError> {
        let mut code = CodeBuffer::new();
        let labels = GLOBAL_LABELS.iter().map(|_| code.new_label()).collect();
        let mut ga = Self {
            code,
            labels,
            offsets,
            garbage_collect_nobump,
            handle_error,
            sanitize_freason,
            receive_helper,
            decode_dist,
            wait_unlocked,
            wait_locked,
            dispatch,
            process_main_runtime,
            process_main_local_labels: None,
            process_main_local_offsets: None,
            memory: None,
            ptrs: Vec::new(),
        };
        ga.emit_garbage_collect()?;
        ga.emit_bs_init_bits_shared()?;
        ga.emit_dispatch_return()?;
        ga.emit_i_test_yield_shared()?;
        ga.emit_context_switch_simplified()?;
        ga.emit_raise_fragments()?;
        ga.emit_catch_end_shared(dispatch.add_stacktrace)?;
        ga.emit_receive_fragments()?;
        ga.emit_dispatch_fragments()?;
        ga.emit_map_fragments()?;
        ga.emit_process_main()?;
        ga.emit_process_exit()?;
        ga.codegen()?;
        Ok(ga)
    }

    /// `labels[label]`.
    pub(super) fn label(&self, label: GlobalLabels) -> Label {
        self.labels[label as usize]
    }

    /// Binds `labels[label]` at the current offset.
    pub(super) fn bind(&mut self, label: GlobalLabels) -> Result<(), ExecError> {
        let label = self.label(label);
        self.code.bind(label).map_err(fail)
    }

    /// Places the emitted code in executable memory and publishes `ptrs`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp (BeamGlobalAssembler::
    // BeamGlobalAssembler, from `codegen`), OTP-29.1.1.
    fn codegen(&mut self) -> Result<(), ExecError> {
        let (words, table) = std::mem::take(&mut self.code)
            .finish_with_labels()
            .map_err(fail)?;
        let mut bytes = words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<_>>();
        let mut memory = CodeMemory::new(bytes.len().max(4))?;
        let offset = memory.alloc(bytes.len().max(4))?;
        table.relocate(&mut bytes, memory.ptr_at(offset) as usize);
        memory.write_bytes(offset, &bytes)?;
        self.ptrs = self
            .labels
            .iter()
            .map(|label| table.get(label).copied())
            .collect();
        self.process_main_local_offsets =
            self.process_main_local_labels
                .map(|labels| ProcessMainLocalOffsets {
                    context_switch_simplified: table[&labels.context_switch_simplified],
                    do_schedule: table[&labels.do_schedule],
                });
        // `ARINSAL_BEAMASM_DUMP`: the global fragments' code image and entry offsets, so the
        // fragments a profile samples can be listed like a module's code.
        if let Some(directory) = crate::dump::dump_directory() {
            let directory = std::path::Path::new(directory);
            let map = GLOBAL_LABELS
                .iter()
                .zip(&self.ptrs)
                .filter_map(|(label, offset)| {
                    Some(format!(
                        "{} {offset}\n",
                        label.erts_name(),
                        offset = (*offset)?
                    ))
                })
                .collect::<String>();
            let _ = std::fs::create_dir_all(directory);
            let _ = std::fs::write(directory.join("fragments.bin"), &bytes);
            let _ = std::fs::write(
                directory.join("fragments.base"),
                format!("{:x}", memory.ptr_at(0) as usize),
            );
            let _ = std::fs::write(directory.join("fragments.map"), map);
        }
        self.memory = Some(memory);
        Ok(())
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

    /// The scheduler loop's `context_switch_simplified` entry.
    // Port of erts/emulator/beam/jit/arm/process_main.cpp:269-290
    // (BeamGlobalAssembler::emit_process_main), OTP-29.1.1.
    pub fn get_process_main_context_switch_simplified(&self) -> usize {
        let offset = self
            .process_main_local_offsets
            .expect("process_main entries are emitted")
            .context_switch_simplified;
        self.memory
            .as_ref()
            .expect("global code is placed")
            .ptr_at(offset) as usize
    }

    /// The scheduler loop's `do_schedule` entry.
    // Port of erts/emulator/beam/jit/arm/process_main.cpp:257-267
    // (BeamGlobalAssembler::emit_process_main), OTP-29.1.1.
    pub fn get_process_main_do_schedule(&self) -> usize {
        let offset = self
            .process_main_local_offsets
            .expect("process_main entries are emitted")
            .do_schedule;
        self.memory
            .as_ref()
            .expect("global code is placed")
            .ptr_at(offset) as usize
    }

    /// The entries a module assembler calls (`BeamModuleAssembler::set_yield_fragments`).
    pub fn yield_entries(&self) -> YieldEntries {
        YieldEntries {
            dispatch_return: self.get(GlobalLabels::DispatchReturn),
            i_test_yield_shared: self.get(GlobalLabels::ITestYieldShared),
            context_switch: self.get(GlobalLabels::ContextSwitchSimplified),
            garbage_collect: self.get(GlobalLabels::GarbageCollect),
            do_schedule: self.get(GlobalLabels::DoSchedule),
            bs_init_bits_shared: self.get(GlobalLabels::BsInitBitsShared),
        }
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

    /// `get_i_loop_rec_shared()`: x0 holds the restart address (the call site), x1 the wait
    /// label; the caller's `x30` is the return address. A message is returned in X0.
    pub fn loop_rec_shared(&self) -> usize {
        self.get(GlobalLabels::ILoopRecShared)
    }

    /// `get_wait_unlocked_shared()`: x0 holds the resume address.
    pub fn wait_unlocked_shared(&self) -> usize {
        self.get(GlobalLabels::WaitUnlockedShared)
    }

    /// `get_wait_locked_shared()`: x0 holds the resume address.
    pub fn wait_locked_shared(&self) -> usize {
        self.get(GlobalLabels::WaitLockedShared)
    }

    /// Emits the generated scheduler loop and its exported context-switch entries.
    // Port of erts/emulator/beam/jit/arm/process_main.cpp:44-328
    // (BeamGlobalAssembler::emit_process_main), OTP-29.1.1.
    fn emit_process_main(&mut self) -> Result<(), ExecError> {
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
        let context_switch_simplified_entry = self.code.new_label();
        let do_schedule_entry = self.code.new_label();
        let start_time_i = std::mem::offset_of!(crate::SchedulerRegisters, start_time_i) as u32;
        let start_time = std::mem::offset_of!(crate::SchedulerRegisters, start_time) as u32;
        let registers_size = std::mem::size_of::<crate::SchedulerRegisters>();
        let mask = !(CACHE_LINE_SIZE - 1) as u64;
        let tmp1_x = Gpr::x(8);
        let runtime = self.process_main_runtime;
        let offsets = self.offsets;
        let code = &mut self.code;

        code.bind(process_main).map_err(fail)?;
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
            e.mov_const(C_P, 0)?;
            e.mov_const(FCALLS, 0)?;
            e.mov_const(ARG3, 0)
        })
        .map_err(fail)?;
        code.b(schedule_next).map_err(fail)?;

        code.bind(do_schedule_local).map_err(fail)?;
        code.emit(|e| {
            e.ldr_uoff(tmp1_x, C_P, offsets.def_arg_reg5)?;
            e.sub_reg(Gpr::w(2), TMP1, FCALLS, Shift::Lsl, 0)
        })
        .map_err(fail)?;
        code.b(schedule_next).map_err(fail)?;

        code.bind(context_switch_local).map_err(fail)?;
        code.emit(|e| {
            e.ldur(TMP1, ARG3, -8)?;
            e.strb_uoff(TMP1, C_P, PROCESS_ARITY)?;
            e.sub_imm(ARG1, ARG3, CODE_MFA_BYTES, false)?;
            e.str_uoff(ARG1, C_P, PROCESS_CURRENT)
        })
        .map_err(fail)?;

        code.bind(context_switch_simplified_local).map_err(fail)?;
        code.emit(|e| {
            e.str_uoff(ARG3, C_P, PROCESS_I)?;
            e.ldr_uoff(TMP1, C_P, offsets.state)?;
            e.tst_imm(
                TMP1,
                u64::from(crate::common::process_offsets::ERTS_PSFLG_EXITING),
            )
        })
        .map_err(fail)?;
        code.b_cond(Cond::Eq, not_exiting).map_err(fail)?;
        code.adr(tmp1_x, process_exit).map_err(fail)?;
        code.emit(|e| {
            e.str_uoff(tmp1_x, C_P, PROCESS_I)?;
            e.strb_uoff(Gpr::wzr(), C_P, PROCESS_ARITY)?;
            e.str_uoff(Gpr::xzr(), C_P, PROCESS_CURRENT)
        })
        .map_err(fail)?;
        code.b(do_schedule_local).map_err(fail)?;

        code.bind(not_exiting).map_err(fail)?;
        code.emit(|e| {
            e.ldr_uoff(TMP1, C_P, offsets.def_arg_reg5)?;
            e.sub_reg(FCALLS, TMP1, FCALLS, Shift::Lsl, 0)?;
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            e.mov_const(SUPER_TMP, runtime.copy_out_registers as u64)?;
            e.blr(SUPER_TMP)?;
            e.mov_reg(Gpr::w(2), FCALLS)
        })
        .map_err(fail)?;

        code.bind(schedule_next).map_err(fail)?;
        code.emit(|e| e.ldr_uoff(tmp1_x, SCHEDULER_REGS, start_time))
            .map_err(fail)?;
        code.cbz(tmp1_x, skip_long_schedule).map_err(fail)?;
        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            e.ldr_uoff(ARG2, SCHEDULER_REGS, start_time)?;
            e.str_uoff(ARG3, SCHEDULER_REGS, start_time)?;
            e.ldr_uoff(ARG3, SCHEDULER_REGS, start_time_i)?;
            e.mov_const(SUPER_TMP, runtime.check_monitor_long_schedule as u64)?;
            e.blr(SUPER_TMP)?;
            e.ldr_uoff(ARG3, SCHEDULER_REGS, start_time)
        })
        .map_err(fail)?;
        code.bind(skip_long_schedule).map_err(fail)?;
        code.emit(|e| {
            e.mov_const(ARG1, 0)?;
            e.mov_reg(ARG2, C_P)?;
            e.mov_const(SUPER_TMP, runtime.schedule as u64)?;
            e.blr(SUPER_TMP)?;
            e.mov_reg(C_P, ARG1)?;
            e.mov_const(ARG1, runtime.system_monitor_long_schedule as u64)?;
            e.ldr_uoff(tmp1_x, ARG1, 0)?;
            e.str_uoff(Gpr::xzr(), SCHEDULER_REGS, start_time)
        })
        .map_err(fail)?;
        code.cbz(tmp1_x, no_long_schedule).map_err(fail)?;
        code.emit(|e| {
            e.mov_const(SUPER_TMP, runtime.timestamp_millis as u64)?;
            e.blr(SUPER_TMP)?;
            e.str_uoff(ARG1, SCHEDULER_REGS, start_time)?;
            e.ldr_uoff(tmp1_x, C_P, PROCESS_I)?;
            e.str_uoff(tmp1_x, SCHEDULER_REGS, start_time_i)
        })
        .map_err(fail)?;
        code.bind(no_long_schedule).map_err(fail)?;

        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            e.mov_const(SUPER_TMP, runtime.copy_in_registers as u64)?;
            e.blr(SUPER_TMP)?;
            e.ldr_uoff(FCALLS, C_P, crate::common::process::FCALLS as u32)?;
            e.str_uoff(Gpr::x(22), C_P, offsets.def_arg_reg5)?;
            e.mov_reg(ARG1, C_P)?;
            e.mov_const(ARG2, u64::from(ERTS_PSD_SAVED_CALLS_BUF))?;
            e.mov_const(SUPER_TMP, runtime.psd_get as u64)?;
            e.blr(SUPER_TMP)?;
            e.mov_const(tmp1_x, runtime.active_code_index as u64)?;
            e.ldr_uoff(TMP1, tmp1_x, 0)?;
            e.mov_const(TMP2, arinsal_term::ERTS_SAVE_CALLS_CODE_IX as u64)?;
            e.cmp_reg(ARG1, Gpr::xzr(), Shift::Lsl, 0)?;
            e.csel(Gpr::x(24), tmp1_x, TMP2, Cond::Eq)?;
            Ok(())
        })
        .map_err(fail)?;
        emit_leave_runtime(
            code,
            6,
            Update::STACK.union(Update::HEAP).union(Update::X_REGS),
        )
        .map_err(fail)?;
        code.emit(|e| {
            e.ldr_uoff(ARG1, C_P, PROCESS_I)?;
            e.ldr_uoff(TMP1, ARG1, 0)?;
            e.cmp_imm(TMP1, arinsal_term::OP_CALL_NIF_WWW as u16, false)
        })
        .map_err(fail)?;
        code.b_cond(Cond::Eq, dispatch_nif).map_err(fail)?;
        code.emit(|e| e.cmp_imm(TMP1, arinsal_term::OP_CALL_BIF_W as u16, false))
            .map_err(fail)?;
        code.b_cond(Cond::Eq, dispatch_bif).map_err(fail)?;
        code.emit(|e| e.br(ARG1)).map_err(fail)?;

        for (entry, local) in [
            (context_switch, context_switch_local),
            (
                context_switch_simplified_entry,
                context_switch_simplified_local,
            ),
            (do_schedule_entry, do_schedule_local),
        ] {
            code.bind(entry).map_err(fail)?;
            emit_enter_runtime(
                code,
                6,
                Update::STACK.union(Update::HEAP).union(Update::X_REGS),
            )
            .map_err(fail)?;
            code.b(local).map_err(fail)?;
        }

        self.process_main_local_labels = Some(ProcessMainLocalLabels {
            context_switch_simplified: context_switch_simplified_entry,
            do_schedule: do_schedule_entry,
        });
        Ok(())
    }

    /// Emits the generated process-exit entry.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:268-286
    // (BeamGlobalAssembler::emit_process_exit), OTP-29.1.1.
    fn emit_process_exit(&mut self) -> Result<(), ExecError> {
        let do_schedule = self
            .process_main_local_labels
            .expect("process_main entries are emitted")
            .do_schedule;
        self.bind(GlobalLabels::ProcessExit)?;
        let update = Update::HEAP_ALLOC.union(Update::REDUCTIONS);
        emit_enter_runtime(&mut self.code, 6, update).map_err(fail)?;
        self.code
            .emit(|e| {
                e.mov_reg(ARG1, C_P)?;
                e.mov_const(ARG2, 0)?;
                e.mov_const(Gpr::x(3), 0)?;
                crate::arm::beam_asm::load_x_reg_array(e, ARG3)?;
                e.mov_const(SUPER_TMP, self.handle_error as u64)?;
                e.blr(SUPER_TMP)
            })
            .map_err(fail)?;
        emit_leave_runtime(&mut self.code, 6, update).map_err(fail)?;
        self.code.cbz(ARG1, do_schedule).map_err(fail)?;
        self.code
            .emit(|e| {
                e.udf(0xdead);
                Ok(())
            })
            .map_err(fail)
    }

    /// Emits `garbage_collect`: ARG3 = HTOP + S_RESERVED + bytes needed, ARG4 = live X
    /// registers.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:99-134 (emit_garbage_collect),
    // OTP-29.1.1.
    fn emit_garbage_collect(&mut self) -> Result<(), ExecError> {
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        let (state, gc) = (self.offsets.state, self.garbage_collect_nobump);
        self.bind(GlobalLabels::GarbageCollect)?;
        let code = &mut self.code;
        code.emit(|e| {
            // emit_enter_runtime_frame.
            e.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -16)?;
            // The words needed, without the S_RESERVED the check added: the collector adds it
            // itself.
            e.sub_reg(ARG2, ARG3, HTOP, Shift::Lsl, 0)?;
            e.lsr_imm(ARG2, ARG2, 3)?;
            e.sub_imm(ARG2, ARG2, arinsal_term::S_RESERVED as u16, false)?;
            // Where the process was if it crashes in the collection.
            e.str_uoff(Gpr::x(30), C_P, PROCESS_I)
        })
        .map_err(fail)?;
        let update = Update::HEAP_ALLOC.union(Update::X_REGS);
        emit_enter_runtime(code, 6, update).map_err(fail)?;
        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG3)?;
            // ARG4 (live) is already loaded.
            e.mov_reg(ARG5, FCALLS)?;
            e.mov_const(SUPER_TMP, gc as u64)?;
            e.blr(SUPER_TMP)?;
            e.sub_reg(FCALLS, FCALLS, Gpr::w(0), Shift::Lsl, 0)
        })
        .map_err(fail)?;
        emit_leave_runtime(code, 6, update).map_err(fail)?;
        code.emit(|e| {
            // emit_leave_runtime_frame.
            e.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 16)?;
            e.ldr_uoff(TMP1, C_P, state)?;
            e.tst_imm(
                TMP1,
                u64::from(crate::common::process_offsets::ERTS_PSFLG_EXITING),
            )
        })
        .map_err(fail)?;
        code.b_cond(Cond::Ne, do_schedule).map_err(fail)?;
        code.emit(|e| e.ret(Gpr::x(30))).map_err(fail)
    }

    /// Emits `bs_init_bits_shared`: size, extra words and live X count in x3-x5.
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1389-1434 (`emit_bs_init_bits_shared`),
    // OTP-29.1.1.
    fn emit_bs_init_bits_shared(&mut self) -> Result<(), ExecError> {
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        let state = self.offsets.state;
        self.bind(GlobalLabels::BsInitBitsShared)?;
        let code = &mut self.code;
        code.emit(|e| {
            e.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -16)?;
            e.mov_reg(Gpr::x(29), Gpr::sp())?;
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            e.add_imm(
                Gpr::x(2),
                SCHEDULER_REGS,
                crate::arm::beam_asm::ERL_BITS_STATE_REF as u16,
                false,
            )?;
            e.str_uoff(Gpr::x(30), C_P, PROCESS_I)
        })
        .map_err(fail)?;
        let update = Update::HEAP_ALLOC
            .union(Update::X_REGS)
            .union(Update::REDUCTIONS);
        emit_enter_runtime(code, 6, update).map_err(fail)?;
        code.emit(|e| {
            e.mov_const(
                SUPER_TMP,
                crate::raw::beam_jit_bs_init_bits as *const () as usize as u64,
            )?;
            e.blr(SUPER_TMP)
        })
        .map_err(fail)?;
        emit_leave_runtime(code, 6, update).map_err(fail)?;
        code.emit(|e| {
            e.mov_reg(Gpr::sp(), Gpr::x(29))?;
            e.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 16)?;
            e.ldr_uoff(TMP1, C_P, state)?;
            e.tst_imm(
                TMP1,
                u64::from(crate::common::process_offsets::ERTS_PSFLG_EXITING),
            )
        })
        .map_err(fail)?;
        code.b_cond(Cond::Ne, do_schedule).map_err(fail)?;
        code.emit(|e| e.ret(Gpr::x(30))).map_err(fail)
    }

    /// Emits `dispatch_return`: the caller's `x30` is the return address to resume at.
    // Port of erts/emulator/beam/jit/arm/instr_call.cpp (emit_dispatch_return), OTP-29.1.1.
    fn emit_dispatch_return(&mut self) -> Result<(), ExecError> {
        let context_switch = self.label(GlobalLabels::ContextSwitchSimplified);
        self.bind(GlobalLabels::DispatchReturn)?;
        self.code
            .emit(|e| {
                // `context_switch_simplified` receives the resume PC in ARG3.
                e.mov_reg(ARG3, Gpr::x(30))?;
                e.str_uoff(Gpr::xzr(), C_P, PROCESS_CURRENT)?;
                e.mov_const(TMP2, 1)?;
                e.strb_uoff(TMP2, C_P, PROCESS_ARITY)
            })
            .map_err(fail)?;
        self.code.b(context_switch).map_err(fail)
    }

    /// Emits `i_test_yield_shared`: x2 holds the function's entry address. It falls through
    /// into `context_switch_simplified`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_i_test_yield_shared),
    // OTP-29.1.1.
    fn emit_i_test_yield_shared(&mut self) -> Result<(), ExecError> {
        self.bind(GlobalLabels::ITestYieldShared)?;
        self.code
            .emit(|e| {
                e.sub_imm(ARG2, ARG3, CODE_MFA_BYTES, false)?;
                e.add_imm(ARG3, ARG3, TEST_YIELD_RETURN_OFFSET as u16, false)?;
                e.str_uoff(ARG3, C_P, PROCESS_I)?;
                e.str_uoff(ARG2, C_P, PROCESS_CURRENT)?;
                e.ldr_uoff(Gpr::w(9), ARG2, CODE_MFA_ARITY)?;
                e.strb_uoff(TMP2, C_P, PROCESS_ARITY)
            })
            .map_err(fail)
    }

    /// Emits `context_switch_simplified` (ARG3 is the resume PC) and `do_schedule`, the two
    /// ways native code leaves to the scheduler loop. `context_switch_simplified` stores
    /// `c_p->i`; an exiting process continues at `process_exit` with no live register,
    /// any other saves its `c_p->arity` live X registers (copy_out_registers). `do_schedule`
    /// saves nothing: `c_p->i`, `c_p->arity` and `c_p->arg_reg` are whatever the code that
    /// jumped there left (erts_set_self_exiting points `c_p->i` at `beam_exit`; erts_hibernate
    /// saved its three registers and collected with them as roots). Both then return to the
    /// Rust scheduler loop, the stand-in for process_main's `schedule_next`, which takes
    /// reds_used from `c_p->fcalls`.
    // Port of erts/emulator/beam/jit/arm/process_main.cpp:93-99 (do_schedule_local), 119-162
    // (context_switch_simplified_local) and 291-317 (`context_switch_simplified`,
    // `do_schedule`), OTP-29.1.1.
    fn emit_context_switch_simplified(&mut self) -> Result<(), ExecError> {
        const TMP1_X: Gpr = Gpr::x(8);
        let state = self.offsets.state;
        let copy_out_registers = self.process_main_runtime.copy_out_registers;
        let process_exit = self.label(GlobalLabels::ProcessExit);
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        let not_exiting = self.code.new_label();
        let do_schedule_local = self.code.new_label();
        let update = Update::HEAP_ALLOC
            .union(Update::REDUCTIONS)
            .union(Update::X_REGS);
        self.bind(GlobalLabels::ContextSwitchSimplified)?;
        let code = &mut self.code;
        emit_enter_runtime(code, 6, update).map_err(fail)?;
        code.emit(|e| {
            e.str_uoff(ARG3, C_P, PROCESS_I)?;
            e.ldr_uoff(TMP1, C_P, state)?;
            e.tst_imm(
                TMP1,
                u64::from(crate::common::process_offsets::ERTS_PSFLG_EXITING),
            )
        })
        .map_err(fail)?;
        code.b_cond(Cond::Eq, not_exiting).map_err(fail)?;
        // Process exiting.
        code.adr(TMP1_X, process_exit).map_err(fail)?;
        code.emit(|e| {
            e.str_uoff(TMP1_X, C_P, PROCESS_I)?;
            e.strb_uoff(Gpr::wzr(), C_P, PROCESS_ARITY)?;
            e.str_uoff(Gpr::xzr(), C_P, PROCESS_CURRENT)
        })
        .map_err(fail)?;
        code.b(do_schedule_local).map_err(fail)?;
        code.bind(not_exiting).map_err(fail)?;
        // Copy out X registers.
        code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)?;
            e.mov_const(SUPER_TMP, copy_out_registers as u64)?;
            e.blr(SUPER_TMP)
        })
        .map_err(fail)?;
        // The exit bridge spills the register-backed X registers again (XREG4/XREG5 are
        // caller-saved): reload them so it stores what copy_out_registers saved.
        emit_leave_runtime(code, 6, Update::X_REGS).map_err(fail)?;
        code.b(do_schedule_local).map_err(fail)?;

        code.bind(do_schedule).map_err(fail)?;
        emit_enter_runtime(code, 6, update).map_err(fail)?;
        code.bind(do_schedule_local).map_err(fail)?;
        code.emit(|e| {
            e.mov_const(Gpr::x(0), 1)?;
            e.str_uoff(
                Gpr::x(0),
                SCHEDULER_REGS,
                crate::arm::beam_asm::tmp_mem_ref(3),
            )?;
            e.mov_const(
                Gpr::x(30),
                crate::rt::arinsal_enter_native_return as *const () as u64,
            )?;
            e.ret(Gpr::x(30))
        })
        .map_err(fail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn receive_helper(
        _: *mut crate::ProcessHeader,
        _: i32,
        _: i32,
        _: *mut u64,
        _: *mut i32,
    ) -> i32 {
        0
    }

    extern "C" fn decode_dist(
        _: *mut crate::ProcessHeader,
        _: *mut crate::ErtsMessage,
    ) -> *mut crate::ErtsMessage {
        core::ptr::null_mut()
    }

    extern "C" fn wait(_: *mut crate::ProcessHeader, _: usize) {}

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
                state: 624,
                sig_qs_save: 0,
                message_term: 0,
                def_arg_reg5: 184,
            },
            garbage_collect_nobump: 0,
            handle_error: 0x9000,
            sanitize_freason: 0,
            receive_helper,
            decode_dist,
            wait_unlocked: wait,
            wait_locked: wait,
            dispatch: DispatchRuntimeHelpers::default(),
            process_main_runtime: ProcessMainRuntime {
                schedule: 0x1000,
                copy_in_registers: 0x2000,
                copy_out_registers: 0x3000,
                psd_get: 0x4000,
                check_monitor_long_schedule: 0x5000,
                timestamp_millis: 0x6000,
                system_monitor_long_schedule: 0x7000,
                active_code_index: 0x8000,
            },
            process_main_local_labels: None,
            process_main_local_offsets: None,
            memory: None,
            ptrs: Vec::new(),
        };

        assembler.emit_process_main().unwrap();
        assembler.emit_process_exit().unwrap();
        for label in [GlobalLabels::DispatchNif, GlobalLabels::DispatchBif] {
            assembler.bind(label).unwrap();
            assembler.code.emit(|e| e.ret(Gpr::x(30))).unwrap();
        }

        let main = assembler.label(GlobalLabels::ProcessMain);
        let exit = assembler.label(GlobalLabels::ProcessExit);
        let context_switch = assembler.label(GlobalLabels::ContextSwitch);
        let local = assembler.process_main_local_labels.unwrap();
        let (words, table) = assembler.code.finish_with_labels().unwrap();
        let mut actual = format!(
            "# entries process_main={} process_exit={} context_switch={} context_switch_simplified={} do_schedule={}\n",
            table[&main],
            table[&exit],
            table[&context_switch],
            table[&local.context_switch_simplified],
            table[&local.do_schedule],
        );
        let bytes = words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<_>>();
        for (offset, (word, mnemonic)) in crate::arm::dump::disassemble(&bytes).unwrap() {
            actual.push_str(&format!("{offset:04x}: {word} {mnemonic}\n"));
        }
        similar_asserts::assert_eq!(
            actual,
            include_str!("../../tests/fixtures/process_main_arm64.asm")
        );
    }
}
