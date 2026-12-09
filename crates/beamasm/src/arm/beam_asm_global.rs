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
    BsCreateBinErrorShared = "bs_create_bin_error_shared",
    ConstructUtf8Shared = "construct_utf8_shared",
    GetSint64Shared = "get_sint64_shared",
    StoreUnaligned = "store_unaligned",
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
    SaveCallsExport = "save_calls_export",
    ApplyFunShared = "apply_fun_shared",
    UnloadedFun = "unloaded_fun",
    HandleCallFunError = "handle_call_fun_error",
    SaveCallsFun = "save_calls_fun",
    CallNifEarly = "call_nif_early",
    CallNifShared = "call_nif_shared",
    DispatchNif = "dispatch_nif",
    CallNifYieldHelper = "call_nif_yield_helper",
    CallBifShared = "call_bif_shared",
    DispatchBif = "dispatch_bif",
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
    // Code of the `erts_beamasm` stub module (beam_jit_main.cpp:327-381), emitted with the
    // global code here as `beam_run_process` is.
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
/// `context_switch_simplified`, `do_schedule`, `garbage_collect`, `bs_init_bits_shared`
/// and the exception fragments (`raise_shared`, `raise_exception`,
/// `raise_exception_null_exp`, `raise_exception_shared`, `i_func_info_shared`).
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
    /// `bs_create_bin_error_shared`.
    pub bs_create_bin_error_shared: usize,
    /// `construct_utf8_shared`.
    pub construct_utf8_shared: usize,
    /// `get_sint64_shared`.
    pub get_sint64_shared: usize,
    /// `store_unaligned`.
    pub store_unaligned: usize,
    /// `raise_shared`: value in ARG1, stacktrace in ARG2.
    pub raise_shared: usize,
    /// `raise_exception`: x30 is the error address, ARG4 the BIF MFA.
    pub raise_exception: usize,
    /// `raise_exception_null_exp`: x30 is the error address.
    pub raise_exception_null_exp: usize,
    /// `raise_exception_shared`: ARG2 is the error address, ARG4 the BIF MFA.
    pub raise_exception_shared: usize,
    /// `i_func_info_shared`: x30 points four bytes into `ErtsCodeInfo`.
    pub i_func_info_shared: usize,
    /// `i_loop_rec_shared`: x0 the restart address, x1 the wait label.
    pub i_loop_rec_shared: usize,
    /// `wait_unlocked_shared`: x0 the resume address.
    pub wait_unlocked_shared: usize,
    /// `wait_locked_shared`: x0 the resume address.
    pub wait_locked_shared: usize,
    /// `new_map_shared`.
    pub new_map_shared: usize,
    /// `update_map_single_exact_body_shared`.
    pub update_map_single_exact_body_shared: usize,
    /// `update_map_single_assoc_shared`.
    pub update_map_single_assoc_shared: usize,
    /// `update_map_assoc_shared`.
    pub update_map_assoc_shared: usize,
    /// `update_map_exact_guard_shared`.
    pub update_map_exact_guard_shared: usize,
    /// `update_map_exact_body_shared`.
    pub update_map_exact_body_shared: usize,
    /// `i_get_map_element_shared`.
    pub i_get_map_element_shared: usize,
    /// `i_get_map_element_hash_shared`.
    pub i_get_map_element_hash_shared: usize,
    /// `apply_fun_shared`: unpacks the `apply/2` argument list.
    pub apply_fun_shared: usize,
    /// `handle_call_fun_error`: raises `badfun` / `badarity` for a failed `call_fun` test.
    pub handle_call_fun_error: usize,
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
        let labels = GLOBAL_LABELS.iter().map(|_| code.new_label()).collect();
        let mut ga = Self {
            code,
            labels,
            offsets,
            memory: None,
            code_size: 0,
            ptrs: Vec::new(),
        };
        ga.emit_garbage_collect()?;
        ga.emit_bs_init_bits_shared()?;
        ga.emit_bs_create_bin_error_shared()?;
        ga.emit_construct_utf8_shared()?;
        ga.emit_get_sint64_shared()?;
        ga.emit_store_unaligned()?;
        ga.emit_dispatch_return()?;
        ga.emit_i_test_yield_shared()?;
        ga.emit_raise_fragments()?;
        ga.emit_catch_end_shared()?;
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
        let (mut words, table) = std::mem::take(&mut self.code)
            .finish_with_labels()
            .map_err(fail)?;
        // Port of erts/emulator/beam/jit/beam_jit_common.cpp:130-133 (codegen), OTP-29.1.1.
        let size = words.len() * 4;
        let mut memory = CodeMemory::new(size.max(4))?;
        let offset = memory.alloc(size.max(4))?;
        table.relocate(&mut words, memory.ptr_at(offset) as usize);
        let dump_directory = crate::dump::dump_directory().map(std::path::Path::new);
        memory.write(offset, size, |dst| {
            for (chunk, word) in dst.as_chunks_mut::<4>().0.iter_mut().zip(&words) {
                *chunk = word.to_le_bytes();
            }
            if let Some(directory) = dump_directory {
                let _ = std::fs::create_dir_all(directory);
                let _ = std::fs::write(directory.join("fragments.bin"), dst);
            }
        })?;
        self.ptrs = self
            .labels
            .iter()
            .map(|label| table.get(label).copied())
            .collect();
        // `ARINSAL_BEAMASM_DUMP`: the global fragments' code image and entry offsets, so the
        // fragments a profile samples can be listed like a module's code.
        if let Some(directory) = dump_directory {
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
            let _ = std::fs::write(
                directory.join("fragments.base"),
                format!("{:x}", memory.ptr_at(0) as usize),
            );
            let _ = std::fs::write(directory.join("fragments.map"), map);
        }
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

    /// The entries a module assembler calls (`BeamModuleAssembler::set_yield_fragments`).
    pub fn yield_entries(&self) -> YieldEntries {
        YieldEntries {
            dispatch_return: self.get(GlobalLabels::DispatchReturn),
            i_test_yield_shared: self.get(GlobalLabels::ITestYieldShared),
            context_switch: self.get(GlobalLabels::ContextSwitchSimplified),
            garbage_collect: self.get(GlobalLabels::GarbageCollect),
            do_schedule: self.get(GlobalLabels::DoSchedule),
            bs_init_bits_shared: self.get(GlobalLabels::BsInitBitsShared),
            bs_create_bin_error_shared: self.get(GlobalLabels::BsCreateBinErrorShared),
            construct_utf8_shared: self.get(GlobalLabels::ConstructUtf8Shared),
            get_sint64_shared: self.get(GlobalLabels::GetSint64Shared),
            store_unaligned: self.get(GlobalLabels::StoreUnaligned),
            raise_shared: self.get(GlobalLabels::Raise),
            raise_exception: self.get(GlobalLabels::RaiseException),
            raise_exception_null_exp: self.get(GlobalLabels::RaiseExceptionNullExp),
            raise_exception_shared: self.get(GlobalLabels::RaiseExceptionShared),
            i_func_info_shared: self.get(GlobalLabels::FuncInfoShared),
            i_loop_rec_shared: self.get(GlobalLabels::ILoopRecShared),
            wait_unlocked_shared: self.get(GlobalLabels::WaitUnlockedShared),
            wait_locked_shared: self.get(GlobalLabels::WaitLockedShared),
            new_map_shared: self.get(GlobalLabels::NewMapShared),
            update_map_single_exact_body_shared: self
                .get(GlobalLabels::UpdateMapSingleExactBodyShared),
            update_map_single_assoc_shared: self.get(GlobalLabels::UpdateMapSingleAssocShared),
            update_map_assoc_shared: self.get(GlobalLabels::UpdateMapAssocShared),
            update_map_exact_guard_shared: self.get(GlobalLabels::UpdateMapExactGuardShared),
            update_map_exact_body_shared: self.get(GlobalLabels::UpdateMapExactBodyShared),
            i_get_map_element_shared: self.get(GlobalLabels::IGetMapElementShared),
            i_get_map_element_hash_shared: self.get(GlobalLabels::IGetMapElementHashShared),
            apply_fun_shared: self.apply_fun_shared(),
            handle_call_fun_error: self.get(GlobalLabels::HandleCallFunError),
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
        let context_switch_simplified = self.label(GlobalLabels::ContextSwitchSimplified);
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        let start_time_i = std::mem::offset_of!(crate::SchedulerRegisters, start_time_i) as u32;
        let start_time = std::mem::offset_of!(crate::SchedulerRegisters, start_time) as u32;
        let registers_size = std::mem::size_of::<crate::SchedulerRegisters>();
        let mask = !(CACHE_LINE_SIZE - 1) as u64;
        let tmp1_x = Gpr::x(8);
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
            runtime_call(e, addr(rt::copy_out_registers as *const ()))?;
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
            runtime_call(e, addr(rt::check_monitor_long_schedule as *const ()))?;
            e.ldr_uoff(ARG3, SCHEDULER_REGS, start_time)
        })
        .map_err(fail)?;
        code.bind(skip_long_schedule).map_err(fail)?;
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
        })
        .map_err(fail)?;
        code.cbz(tmp1_x, no_long_schedule).map_err(fail)?;
        code.emit(|e| {
            runtime_call(e, addr(rt::erts_timestamp_millis as *const ()))?;
            e.str_uoff(ARG1, SCHEDULER_REGS, start_time)?;
            e.ldr_uoff(tmp1_x, C_P, PROCESS_I)?;
            e.str_uoff(tmp1_x, SCHEDULER_REGS, start_time_i)
        })
        .map_err(fail)?;
        code.bind(no_long_schedule).map_err(fail)?;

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

        // Processes jump to the exported entries below on the Erlang stack; they are separate
        // from the `_local` labels so the loop never has to know which stack it is on.
        for (entry, local) in [
            (context_switch, context_switch_local),
            (context_switch_simplified, context_switch_simplified_local),
            (do_schedule, do_schedule_local),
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
        Ok(())
    }

    /// Emits the generated process-exit entry.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:268-286
    // (BeamGlobalAssembler::emit_process_exit), OTP-29.1.1.
    fn emit_process_exit(&mut self) -> Result<(), ExecError> {
        let do_schedule = self.label(GlobalLabels::DoSchedule);
        self.bind(GlobalLabels::ProcessExit)?;
        let update = Update::HEAP_ALLOC.union(Update::REDUCTIONS);
        emit_enter_runtime(&mut self.code, 6, update).map_err(fail)?;
        self.code
            .emit(|e| {
                e.mov_reg(ARG1, C_P)?;
                e.mov_const(ARG2, 0)?;
                e.mov_const(Gpr::x(3), 0)?;
                crate::arm::beam_asm::load_x_reg_array(e, ARG3)?;
                runtime_call(e, addr(rt::handle_error as *const ()))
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
        let state = self.offsets.state;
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
            runtime_call(e, addr(rt::erts_garbage_collect_nobump as *const ()))?;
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
        code.emit(|e| runtime_call(e, addr(crate::raw::beam_jit_bs_init_bits as *const ())))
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

    /// Emits `i_test_yield_shared`: x2 holds the function's entry address.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3086-3095 (emit_i_test_yield_shared),
    // OTP-29.1.1.
    fn emit_i_test_yield_shared(&mut self) -> Result<(), ExecError> {
        let context_switch = self.label(GlobalLabels::ContextSwitchSimplified);
        self.bind(GlobalLabels::ITestYieldShared)?;
        self.code
            .emit(|e| {
                e.sub_imm(ARG2, ARG3, CODE_MFA_BYTES, false)?;
                e.add_imm(ARG3, ARG3, test_yield_return_offset() as u16, false)?;
                e.str_uoff(ARG2, C_P, PROCESS_CURRENT)?;
                e.ldr_uoff(Gpr::w(9), ARG2, CODE_MFA_ARITY)?;
                e.strb_uoff(TMP2, C_P, PROCESS_ARITY)
            })
            .map_err(fail)?;
        self.code.b(context_switch).map_err(fail)
    }
}

impl BeamGlobalAssembler {
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1362-1401, OTP-29.1.1.
    // TMP1 addresses the current byte, ARG3 holds its occupied bit count, ARG4
    // holds the field width, and ARG8 holds the bytes in little-endian order.
    fn emit_store_unaligned(&mut self) -> Result<(), ExecError> {
        self.bind(GlobalLabels::StoreUnaligned)?;
        let write_next = self.code.new_label();
        let done = self.code.new_label();
        let left_bit_offset = Gpr::x(2);
        let right_bit_offset = Gpr::x(13);
        let num_bits = Gpr::x(3);
        let bitdata = Gpr::x(7);
        let pointer = crate::arm::beam_asm::TMP1;
        let tmp4 = Gpr::x(11);
        let tmp5 = Gpr::x(12);
        self.code
            .emit(|e| {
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
            })
            .map_err(fail)?;
        self.code.b_cond(Cond::Le, done).map_err(fail)?;
        self.code.bind(write_next).map_err(fail)?;
        self.code
            .emit(|e| {
                e.ror_imm(bitdata, bitdata, 56)?;
                e.strb_post(Gpr::w(7), pointer, 1)?;
                e.subs_imm(num_bits, num_bits, 8, false)
            })
            .map_err(fail)?;
        self.code.b_cond(Cond::Gt, write_next).map_err(fail)?;
        self.code.bind(done).map_err(fail)?;
        self.code.emit(|e| e.ret(Gpr::x(30))).map_err(fail)
    }
    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1002-1019, OTP-29.1.1.
    fn emit_bs_create_bin_error_shared(&mut self) -> Result<(), ExecError> {
        self.bind(GlobalLabels::BsCreateBinErrorShared)?;
        let raise = self.label(GlobalLabels::RaiseExceptionShared);
        self.code
            .emit(|e| e.mov_reg(Gpr::x(25), Gpr::x(30)))
            .map_err(fail)?;
        emit_enter_runtime(&mut self.code, 0, Update::HEAP_ALLOC).map_err(fail)?;
        self.code
            .emit(|e| {
                e.mov_reg(ARG2, Gpr::x(3))?;
                e.mov_reg(Gpr::x(3), ARG1)?;
                e.mov_reg(ARG1, C_P)?;
                runtime_call(
                    e,
                    addr(crate::raw::beam_jit_bs_construct_fail_info as *const ()),
                )
            })
            .map_err(fail)?;
        emit_leave_runtime(&mut self.code, 0, Update::HEAP_ALLOC).map_err(fail)?;
        self.code
            .emit(|e| {
                e.mov_reg(Gpr::x(3), Gpr::xzr())?;
                e.mov_reg(ARG2, Gpr::x(25))
            })
            .map_err(fail)?;
        self.code.b(raise).map_err(fail)
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1024-1058, OTP-29.1.1.
    fn emit_get_sint64_shared(&mut self) -> Result<(), ExecError> {
        self.bind(GlobalLabels::GetSint64Shared)?;
        let success = self.code.new_label();
        let not_bignum = self.code.new_label();
        let tmp1 = crate::arm::beam_asm::TMP1;
        let tmp3 = Gpr::x(10);
        self.code.tbnz(ARG1, 0, not_bignum).map_err(fail)?;
        self.code
            .emit(|e| {
                e.and_imm(tmp3, ARG1, !3u64)?;
                e.ldr_uoff(tmp1, tmp3, 0)?;
                e.ldr_uoff(TMP2, tmp3, 8)?;
                e.and_imm(tmp1, tmp1, 0x3c)?;
                e.cmp_imm(tmp1, 0x8, false)
            })
            .map_err(fail)?;
        self.code.b_cond(Cond::Eq, success).map_err(fail)?;
        self.code
            .emit(|e| e.cmp_imm(tmp1, 0xc, false))
            .map_err(fail)?;
        self.code.b_cond(Cond::Ne, not_bignum).map_err(fail)?;
        self.code
            .emit(|e| e.sub_reg(TMP2, Gpr::xzr(), TMP2, Shift::Lsl, 0))
            .map_err(fail)?;
        self.code.bind(success).map_err(fail)?;
        self.code
            .emit(|e| {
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
            })
            .map_err(fail)?;
        self.code.bind(not_bignum).map_err(fail)?;
        self.code
            .emit(|e| {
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
            })
            .map_err(fail)
    }

    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:1220-1263, OTP-29.1.1.
    fn emit_construct_utf8_shared(&mut self) -> Result<(), ExecError> {
        self.bind(GlobalLabels::ConstructUtf8Shared)?;
        let more = self.code.new_label();
        let four = self.code.new_label();
        let tmp1 = crate::arm::beam_asm::TMP1;
        let num_bits = Gpr::x(3);
        self.code
            .emit(|e| e.cmp_imm(ARG1, 0x800, false))
            .map_err(fail)?;
        self.code.b_cond(Cond::Cs, more).map_err(fail)?;
        self.code
            .emit(|e| {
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
            })
            .map_err(fail)?;
        self.code.bind(more).map_err(fail)?;
        self.code
            .emit(|e| e.lsr_imm(tmp1, ARG1, 16))
            .map_err(fail)?;
        self.code.cbnz(tmp1, four).map_err(fail)?;
        self.code
            .emit(|e| {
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
            })
            .map_err(fail)?;
        self.code.bind(four).map_err(fail)?;
        self.code
            .emit(|e| {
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
            })
            .map_err(fail)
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

        assembler.emit_process_main().unwrap();
        assembler.emit_process_exit().unwrap();
        for label in [GlobalLabels::DispatchNif, GlobalLabels::DispatchBif] {
            assembler.bind(label).unwrap();
            assembler.code.emit(|e| e.ret(Gpr::x(30))).unwrap();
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
