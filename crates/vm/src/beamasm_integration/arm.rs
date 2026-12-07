//! The arm side of the VM's BeamAsm load: the global assembler and compiled code instances.
//!
//! Port of erts/emulator/beam/jit/arm/instr_bs.cpp and beam_asm_module.cpp, OTP-29.1.1.

use super::*;
use arinsal_beam::BeamFile;
use arinsal_beamasm::beam_asm_global::BeamGlobalAssembler;
use arinsal_beamjit::emit_parsed_module;
use arinsal_term::{Term, global_atoms};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(test)]
mod tests;

/// The arm `beamasm_init`: the shared fragments and the `erts_beamasm` stub module, whose code pointers
/// are published as erts' `beam_*` globals.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:243-397 (beamasm_init), OTP-29.1.1.
pub(crate) fn beamasm_init() {
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp:198-242,313 (pick_allocator):
    // +JMsingle true, or any +JPperf mode, forces single-mapped RWX memory.
    let flags = arinsal_args::active_emulator_flags();
    let single_map =
        flags.jit_single_map || (flags.jit_perf_support & arinsal_args::BEAMASM_PERF_ENABLED) != 0;
    arinsal_a64::exec::pick_allocator(single_map)
        .unwrap_or_else(|error| panic!("beamasm_init: {error}"));
    // erts_exit(ERTS_ABORT_EXIT, ...) when the global code cannot be generated.
    let fragments = global_assembler().expect("beamasm_init: the arm fragments");
    let stubs = erts_beamasm_module(fragments);
    crate::beam_jit_main::publish(&crate::beam_jit_main::BeamCodePtrs {
        run_process: stubs.run_process,
        normal_exit: stubs.normal_exit,
        continue_exit: stubs.continue_exit,
        export_trampoline: fragments.export_trampoline(),
        save_calls_export: fragments.save_calls_export(),
        save_calls_fun: fragments.save_calls_fun(),
        unloaded_fun: fragments.unloaded_fun(),
        i_line_breakpoint_cleanup: fragments.line_breakpoint_cleanup(),
        // `beam_exit = (ErtsCodePtr)bga->get_process_exit()` (beam_jit_main.cpp:395).
        exit: fragments.get_process_exit(),
        // `beam_bif_export_trap = (ErtsCodePtr)bga->get_bif_export_trap()`
        // (beam_jit_main.cpp:393).
        bif_export_trap: fragments.bif_export_trap(),
        exception_trace: stubs.exception_trace,
        return_trace: stubs.return_trace,
        return_to_trace: stubs.return_to_trace,
        call_trace_return: stubs.call_trace_return,
    });
}

/// The `beam_*` addresses that are entries of the `erts_beamasm` stub module.
struct BeamAsmStubs {
    run_process: usize,
    normal_exit: usize,
    continue_exit: usize,
    exception_trace: usize,
    return_trace: usize,
    return_to_trace: usize,
    call_trace_return: usize,
}

/// The `erts_beamasm` module of `beamasm_init`: per stub a function of its own
/// (`aligned_label` + `i_func_info(erts_beamasm, Name, Arity)` + entry label + the stub
/// instruction), whose entry label is the stub's address. The module lives as long as the
/// emulator (erts never frees `bma`).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:256-381 (beamasm_init: `operands`,
// `bma->emit(...)`, `bma->codegen`, `*op.target = bma->getCode(op.operand)`), OTP-29.1.1.
fn erts_beamasm_module(fragments: &BeamGlobalAssembler) -> BeamAsmStubs {
    use arinsal_beamasm::module::BeamModuleAssembler;
    use arinsal_term::atoms;
    #[derive(Clone, Copy)]
    enum Op {
        IApplyOnly,
        NormalExit,
        ContinueExit,
        ReturnTrace,
        ReturnToTrace,
        CallTraceReturn,
    }
    let operands = [
        (atoms::RUN_PROCESS, 3, Op::IApplyOnly),
        (atoms::NORMAL_EXIT, 0, Op::NormalExit),
        (atoms::CONTINUE_EXIT, 0, Op::ContinueExit),
        (atoms::EXCEPTION_TRACE, 0, Op::ReturnTrace),
        (atoms::RETURN_TRACE, 0, Op::ReturnTrace),
        (atoms::RETURN_TO_TRACE, 0, Op::ReturnToTrace),
        (atoms::CALL_TRACE_RETURN, 0, Op::CallTraceReturn),
    ];
    // `ERTS_DECL_AM(erts_beamasm)`.
    let mod_name = global_atoms()
        .intern("erts_beamasm")
        .expect("beamasm_init: the erts_beamasm atom");
    let mut bma = BeamModuleAssembler::new();
    bma.set_function_count(operands.len());
    bma.set_yield_fragments(fragments.yield_entries());
    let mut label = 1;
    let mut entries = [0_u32; 7];
    for (entry, &(name, arity, op)) in entries.iter_mut().zip(&operands) {
        let func_label = label;
        let entry_label = label + 1;
        label += 2;
        let emitted = bma
            .emit_i_func_label(func_label)
            .and_then(|()| {
                bma.emit_i_func_info(
                    func_label,
                    raw_word(Term::atom(mod_name)),
                    raw_word(Term::atom(name)),
                    arity,
                )
            })
            .and_then(|()| bma.emit_i_entry_label(entry_label))
            .and_then(|()| match op {
                Op::IApplyOnly => bma.emit_i_apply_only(),
                Op::NormalExit => bma.emit_normal_exit(),
                Op::ContinueExit => bma.emit_continue_exit(),
                Op::ReturnTrace => bma.emit_return_trace(),
                Op::ReturnToTrace => bma.emit_i_return_to_trace(),
                Op::CallTraceReturn => bma.emit_i_call_trace_return(),
            });
        // erts_exit(ERTS_ABORT_EXIT, ...) when the stubs cannot be generated.
        emitted.unwrap_or_else(|error| panic!("beamasm_init: erts_beamasm stub: {error:?}"));
        *entry = entry_label;
    }
    let module = Box::leak(Box::new(bma.finalize().unwrap_or_else(|error| {
        panic!("beamasm_init: erts_beamasm codegen: {error:?}")
    })));
    let code = |index: usize| {
        let label: u32 = entries[index];
        *module
            .entries
            .get(&label)
            .expect("erts_beamasm entry label") as usize
    };
    BeamAsmStubs {
        run_process: code(0),
        normal_exit: code(1),
        continue_exit: code(2),
        exception_trace: code(3),
        return_trace: code(4),
        return_to_trace: code(5),
        call_trace_return: code(6),
    }
}

/// `bga->get_process_main()`: the generated loop called by the normal scheduler thread.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:413-418 (process_main), OTP-29.1.1.
pub(crate) fn process_main_ptr() -> usize {
    global_assembler()
        .expect("beamasm_init emits process_main")
        .get_process_main()
}

/// The `call_nif_yield_helper` global fragment, which `call_nif` code jumps to.
pub(crate) fn call_nif_yield_helper() -> Option<usize> {
    global_assembler().map(BeamGlobalAssembler::call_nif_yield_helper)
}

/// The one `BeamGlobalAssembler`: every global fragment (yield, raise, receive, arithmetic,
/// dispatch, map).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:243-290 (`bga = new BeamGlobalAssembler`),
// OTP-29.1.1.
fn global_assembler() -> Option<&'static arinsal_beamasm::beam_asm_global::BeamGlobalAssembler> {
    static GLOBAL: OnceLock<Option<arinsal_beamasm::beam_asm_global::BeamGlobalAssembler>> =
        OnceLock::new();
    GLOBAL
        .get_or_init(|| {
            let ga = arinsal_beamasm::beam_asm_global::BeamGlobalAssembler::new(
                arinsal_beamasm::beam_asm_global::ProcessOffsets {
                    state: crate::PROCESS_STATE_OFFSET as u32,
                    sig_qs_save: crate::PROCESS_SIGQ_SAVE_OFFSET as u32,
                    message_term: crate::ERTS_MESSAGE_TERM_OFFSET as u32,
                    def_arg_reg5: crate::PROCESS_DEF_ARG_REG5_OFFSET as u32,
                },
            )
            .ok()?;
            // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:85
            // (beamasm_metadata_insert("global", ...)), OTP-29.1.1.
            let ranges = ga.metadata_ranges();
            crate::native_bridge::beamasm_metadata_insert_global(&ranges);
            Some(ga)
        })
        .as_ref()
}

static MODULES: AtomicU64 = AtomicU64::new(0);
static NATIVE: AtomicU64 = AtomicU64::new(0);
static PRINTED: AtomicBool = AtomicBool::new(false);
fn lifetime_trace_enabled() -> bool {
    crate::native_bridge::lifetime_trace_enabled()
}

/// Owns the executable and writable regions of a compiled module version.
pub(crate) struct CompiledVersion {
    /// The code-memory offsets of the patch slots of each import-table entry
    /// (`imports[index].patches`), which the install fills with the import's `Export`
    /// (`beamasm_patch_import` of `beam_load_finalize_code`).
    import_patches: HashMap<u32, Vec<usize>>,
    memory: std::sync::Mutex<arinsal_a64::exec::CodeMemory>,
    /// `inst_p->code_hdr`: the address of the `BeamCodeHeader` the module image starts with.
    code_hdr: usize,
    /// The code address of each exported function (`beamasm_get_code` of its label), which
    /// `erts_finish_loading` writes into the export.
    export_addresses: Vec<(Mfa, usize)>,
    code_start: usize,
    code_end: usize,
    /// The `catches` of the module assembler: (code-memory offset of the tag load, handler address).
    catches: Vec<(usize, usize)>,
    /// Assembler lambda trampolines and `ArgLambda` patch sites until finalization.
    lambda_entries: arinsal_a64::buf::IdMap<usize>,
    lambda_patches: arinsal_a64::buf::IdMap<Vec<usize>>,
    /// `stp->lambda_literals` until the finalizer fills the entry words.
    lambda_literals: Vec<Option<u64>>,
}

/// Enable or remove native entry breakpoints for traced functions of one module.
// Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:231-250, OTP-29.1.1.
// Batched per module: a per-function call rescanned every version's breakpoint table, which made
// a `{'_','_','_'}` trace pattern quadratic in the loaded code.
pub(crate) fn patch_native_breakpoints(version: &CompiledVersion, wanted: &[(usize, bool)]) {
    if wanted.is_empty() {
        return;
    }
    let Ok(mut memory) = version.memory.lock() else {
        return;
    };
    for &(ci, enabled) in wanted {
        if !version.contains_code(ci) {
            continue;
        }
        // Port of erts/emulator/beam/beam_bp.c:625-640 (consolidate_bp_data /
        // uninstall_breakpoint), OTP-29.1.1.
        let ci = ci - version.code_start;
        let _ = if enabled {
            erts_asm_bp_set_flag(&mut memory, ci, ERTS_ASM_BP_FLAG_BP)
        } else {
            erts_asm_bp_unset_flag(&mut memory, ci, ERTS_ASM_BP_FLAG_BP)
        };
    }
}

use arinsal_beamasm::common::beam_asm_h::{BREAKPOINT_FLAG_OFFSET, ERTS_ASM_BP_FLAG_BP};
/// Bytes from a function's `ErtsCodeInfo` to the branch of its breakpoint trampoline: the
/// `ErtsCodeInfo` itself, then the `str x30` of emit_enter_erlang_frame.
// Port of erts/emulator/beam/jit/beam_asm.h:234-238 (`(Uint32 *)rw_p + 1` on AArch64),
// OTP-29.1.1.
const TRAMPOLINE_BRANCH_OFFSET: usize = arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES + 4;
/// `B .enabled`: the trampoline branch rerouted to the `bl` of the shared breakpoint fragment.
// Port of erts/emulator/beam/jit/beam_asm.h:186-197 (erts_asm_bp_enable), OTP-29.1.1.
const BP_BRANCH_ENABLED: u32 = 0x1400_0001;
/// `B .next`, restored when the final breakpoint flag is cleared.
// Port of erts/emulator/beam/jit/beam_asm.h:199-210 (erts_asm_bp_disable), OTP-29.1.1.
const BP_BRANCH_DISABLED: u32 = 0x1400_0002;

/// Sets `flag` in the `breakpoint_flag` of the `ErtsCodeInfo` at offset `ci`; the first flag
/// reroutes the trampoline branch to the shared breakpoint fragment.
// Port of erts/emulator/beam/jit/beam_asm.h:227-242 (erts_asm_bp_set_flag), OTP-29.1.1.
fn erts_asm_bp_set_flag(
    memory: &mut arinsal_a64::exec::CodeMemory,
    ci: usize,
    flag: u8,
) -> Result<(), arinsal_a64::exec::ExecError> {
    memory.write(ci, TRAMPOLINE_BRANCH_OFFSET + 4, |rw| {
        if rw[BREAKPOINT_FLAG_OFFSET] == 0 {
            rw[TRAMPOLINE_BRANCH_OFFSET..].copy_from_slice(&BP_BRANCH_ENABLED.to_le_bytes());
        }
        rw[BREAKPOINT_FLAG_OFFSET] |= flag;
    })
}

/// Clears `flag`; when no flag is left, the trampoline branch goes back to `disabled`, the
/// branch past the prologue.
// Port of erts/emulator/beam/jit/beam_asm.h:244-262 (erts_asm_bp_unset_flag) and 199-210
// (erts_asm_bp_disable), OTP-29.1.1.
fn erts_asm_bp_unset_flag(
    memory: &mut arinsal_a64::exec::CodeMemory,
    ci: usize,
    flag: u8,
) -> Result<(), arinsal_a64::exec::ExecError> {
    memory.write(ci, TRAMPOLINE_BRANCH_OFFSET + 4, |rw| {
        rw[BREAKPOINT_FLAG_OFFSET] &= !flag;
        if rw[BREAKPOINT_FLAG_OFFSET] == 0 {
            rw[TRAMPOLINE_BRANCH_OFFSET..].copy_from_slice(&BP_BRANCH_DISABLED.to_le_bytes());
        }
    })
}

impl CompiledVersion {
    /// `erts_is_line_breakpoint_code(p)`: `None` for `IS_NOT_LINE_BP`, else whether the
    /// breakpoint is enabled.
    // Port of erts/emulator/beam/beam_bp.c (erts_is_line_breakpoint_code), OTP-29.1.1.
    pub(crate) fn erts_is_line_breakpoint_code(&self, address: usize) -> Option<bool> {
        let expected_target = global_assembler()?.line_breakpoint();
        let _memory = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::beamasm_integration::raw::line_breakpoint_state(address, expected_target)
    }

    /// Reads and patches each code site, as `line_breakpoint_finisher` does per location.
    // Port of erts/emulator/beam/erl_debugger.c (line_breakpoint_finisher), OTP-29.1.1.
    pub(crate) fn set_line_breakpoint(&self, line: u32, enabled: bool) {
        let Some(expected_target) = global_assembler().map(|fragments| fragments.line_breakpoint())
        else {
            return;
        };
        let mut memory = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut index = 0;
        while let Some(address) =
            crate::beam_ranges::erts_find_next_code_for_line(self.code_hdr, line, &mut index)
        {
            if let Some(current_enabled) =
                crate::beamasm_integration::raw::line_breakpoint_state(address, expected_target)
                && current_enabled != enabled
            {
                let instruction = if enabled {
                    0x1400_0001_u32
                } else {
                    0x1400_0002_u32
                };
                memory
                    .write_bytes(address - self.code_start, &instruction.to_le_bytes())
                    .expect("line breakpoint site inside the module's code");
            }
        }
    }

    /// Address of the code entry for this version's `-on_load` function.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:994 (get_on_load_address), OTP-29.1.1.
    pub(crate) fn on_load_address(&self) -> Option<usize> {
        // `erts_codeinfo_to_code(code_hdr->on_load)`.
        let ci = crate::code_ix::raw::code_header_on_load(self.code_hdr);
        (ci != 0).then(|| ci + arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES)
    }

    /// `ci_rw->gen_bp = value` through the writable alias of the code.
    // Port of erts/emulator/beam/beam_bp.c (erts_writable_code_ptr + `ci_rw->gen_bp`),
    // OTP-29.1.1.
    pub(crate) fn write_gen_bp(&self, ci: usize, value: usize) {
        let at = ci + std::mem::offset_of!(arinsal_term::ErtsCodeInfo, gen_bp);
        let mut memory = self
            .memory
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        memory
            .write_bytes(at - self.code_start, &value.to_ne_bytes())
            .expect("code info inside the module's code");
    }

    /// Whether `address` lies in this version's generated code.
    pub(crate) fn contains_code(&self, address: usize) -> bool {
        (self.code_start..self.code_end).contains(&address)
    }

    /// `code_hdr->functions[index]`: the `ErtsCodeInfo` of the function with number `index`.
    // Port of erts/emulator/beam/beam_code.h (BeamCodeHeader.functions), OTP-29.1.1.
    pub(crate) fn function(&self, index: usize) -> Option<usize> {
        let functions = crate::code_ix::raw::code_header_functions(self.code_hdr);
        functions[..functions.len() - 1].get(index).copied()
    }

    /// `inst_p->code_hdr`, used by callers that search `code_hdr->functions`.
    // Port of erts/emulator/beam/module.h (erl_module_instance.code_hdr), OTP-29.1.1.
    pub(crate) fn code_header(&self) -> usize {
        self.code_hdr
    }

    /// [`erts_asm_bp_set_flag`] on the `ErtsCodeInfo` at address `ci`.
    pub(crate) fn erts_asm_bp_set_flag(&self, ci: usize, flag: u8) {
        let mut memory = self
            .memory
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        erts_asm_bp_set_flag(&mut memory, ci - self.code_start, flag)
            .expect("code info inside the module's code");
    }

    /// [`erts_asm_bp_unset_flag`] on the `ErtsCodeInfo` at address `ci`.
    pub(crate) fn erts_asm_bp_unset_flag(&self, ci: usize, flag: u8) {
        let mut memory = self
            .memory
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        erts_asm_bp_unset_flag(&mut memory, ci - self.code_start, flag)
            .expect("code info inside the module's code");
    }

    /// Copies `call_nif` code over the function whose `ErtsCodeInfo` is at `ci`, from
    /// `prologue` bytes into its code on.
    // Port of erts/emulator/beam/erl_nif.c:5149-5160 (load_nif_1st_finisher: sys_memcpy behind
    // BEAM_ASM_FUNC_PROLOGUE_SIZE), OTP-29.1.1.
    pub(crate) fn copy_call_nif(&self, ci: usize, code: &[u8], prologue: usize) {
        let code_rw = ci - self.code_start + arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES;
        let mut memory = self
            .memory
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        memory
            .write_bytes(code_rw + prologue, &code[prologue..])
            .expect("function body inside the module's code");
    }

    // Port of erts/emulator/beam/beam_load.c:258 and jit/asm_load.c:1149-1218, OTP-29.1.1.
    /// `deferred` is set for code with an on_load function: its exports are written into
    /// `trampoline.not_loaded.deferred` until erlang:finish_after_on_load/2.
    pub(crate) fn install(
        &mut self,
        staging: &crate::code_ix::Staging,
        beam: &BeamFile,
        deferred: bool,
    ) -> u32 {
        crate::native_bridge::register_native_module(staging, self.code_hdr, self.code_end);
        let catches = self.patch_catches();
        crate::export::finish_loading(staging, beam, &self.export_addresses, deferred, |imports| {
            self.patch_imports(imports);
        });
        self.import_patches = HashMap::new();
        let literals = std::mem::take(&mut self.lambda_literals);
        let entries = std::mem::take(&mut self.lambda_entries);
        let patches = std::mem::take(&mut self.lambda_patches);
        let code_ix = staging.ix();
        {
            let mut memory = self
                .memory
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (index, (lambda, literal)) in
                beam.lambdas.entries().iter().zip(literals).enumerate()
            {
                let index = index as u32;
                let entry = put_lambda(beam.module_atom(), beam.checksum, index, lambda);
                if let Some(literal) = literal {
                    raw::bind_lambda_literal(literal, entry);
                }
                entry.set_fun_code(code_ix, entries[&index]);
                arinsal_beamasm::module::FinalizedModule::patch_lambda(
                    &mut memory,
                    patches.get(&index).map(Vec::as_slice).unwrap_or_default(),
                    std::ptr::from_ref(entry) as usize,
                )
                .expect("lambda patch sites are in the prepared code");
            }
        }
        catches
    }
    /// Removes the version's code range.
    /// Run when the version is freed explicitly (purge
    /// `complete`, a load that reclaims it), never from drop: the code is gone at that point
    /// whatever else still holds this value, like the explicit free of the old code header in
    /// erts.
    // Port of erts/emulator/beam/beam_bif_load.c (erts_internal_purge_module_2 complete:
    // erts_queue_release_literals after the code is freed), OTP-29.1.1.
    pub(crate) fn unpublish(&self) {
        crate::native_bridge::unregister_native_module(self.code_hdr);
    }

    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:507-530 (patchCatches) and
    // jit/asm_load.c:1175 (`inst_p->catches = beamasm_patch_catches`), OTP-29.1.1: every catch of
    // the module is consed onto the staging pool and its tag written into the `mov` that loads it.
    /// `beamasm_patch_import` of every import-table entry: each of its sites holds the `Export`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:533-543 (patchImport), OTP-29.1.1.
    fn patch_imports(&self, imports: &[&'static arinsal_term::ExportEntry]) {
        let mut memory = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (index, import) in imports.iter().enumerate() {
            let word = (std::ptr::from_ref(*import) as u64).to_le_bytes();
            for &site in self
                .import_patches
                .get(&(index as u32))
                .into_iter()
                .flatten()
            {
                memory
                    .write_bytes(site, &word)
                    .expect("import patch site is inside the module's code");
            }
        }
    }

    fn patch_catches(&self) -> u32 {
        let mut catch_no = crate::beam_catches::BEAM_CATCHES_NIL;
        let mut memory = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &(patch, handler) in &self.catches {
            catch_no =
                crate::beam_catches::beam_catches_cons(handler, catch_no, std::ptr::null_mut());
            let tag = arinsal_beamasm::catch::make_catch(catch_no);
            // With the current tag scheme, more than 33 million catches can exist at once.
            assert!(tag >> 31 == 0, "catch table exhausted");
            // `movz w9, #lo; movk w9, #hi, lsl 16`.
            let movz = 0x5280_0009_u32 | (((tag & 0xffff) as u32) << 5);
            let movk = 0x72a0_0009_u32 | ((((tag >> 16) & 0xffff) as u32) << 5);
            let mut words = [0u8; 8];
            words[..4].copy_from_slice(&movz.to_le_bytes());
            words[4..].copy_from_slice(&movk.to_le_bytes());
            memory
                .write_bytes(patch, &words)
                .expect("catch tag site is inside the module's code");
        }
        catch_no
    }

    /// The half-open address range of this version's native code.
    pub(crate) fn code_range(&self) -> (usize, usize) {
        (self.code_start, self.code_end)
    }

    /// `modp->curr.code_hdr != NULL`.
    pub(crate) fn has_code_hdr(&self) -> bool {
        true
    }

    /// `hdr->coverage_mode`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (coverage_mode), OTP-29.1.1.
    pub(crate) fn coverage_mode(&self) -> u64 {
        crate::code_ix::raw::code_header_coverage_mode(self.code_hdr)
    }

    /// `hdr->num_functions`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_function_coverage), OTP-29.1.1.
    pub(crate) fn coverage_num_functions(&self) -> usize {
        crate::code_ix::raw::code_header_functions(self.code_hdr).len() - 1
    }

    /// `hdr->line_coverage_len`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_line_coverage), OTP-29.1.1.
    pub(crate) fn line_coverage_len(&self) -> usize {
        crate::code_ix::raw::code_header_line_coverage_len(self.code_hdr)
    }

    /// `hdr->functions[index]->mfa.{function,arity}`.
    pub(crate) fn coverage_function_mfa(&self, index: usize) -> Option<(arinsal_term::Atom, u8)> {
        let mfa = crate::natives::raw::code_info(self.function(index)?).mfa;
        Some((
            crate::native_hooks::from_raw(mfa.function).as_atom()?,
            mfa.arity as u8,
        ))
    }

    /// `hdr->coverage` as a byte table.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_function_coverage, get_line_coverage), OTP-29.1.1.
    pub(crate) fn coverage_byte(&self, index: usize) -> u8 {
        crate::code_ix::raw::code_header_coverage_byte(self.code_hdr, index)
    }

    /// `hdr->coverage` as a word table.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_function_coverage, get_line_coverage), OTP-29.1.1.
    pub(crate) fn coverage_word(&self, index: usize) -> u64 {
        crate::code_ix::raw::code_header_coverage_word(self.code_hdr, index)
    }

    /// `hdr->line_coverage_valid[index]`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_line_coverage), OTP-29.1.1.
    pub(crate) fn line_coverage_valid(&self, index: usize) -> bool {
        crate::code_ix::raw::code_header_line_coverage_valid(self.code_hdr, index)
    }

    /// `lt->loc_tab[index]`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_line_coverage), OTP-29.1.1.
    pub(crate) fn line_location(&self, index: usize) -> u32 {
        let line_table = crate::code_ix::raw::code_header_line_table(self.code_hdr);
        crate::code_ix::raw::line_tab_loc(line_table, index)
    }

    /// `hdr->loc_index_to_cover_id[index]`.
    // Port of erts/emulator/beam/erl_bif_coverage.c (get_cover_id_line), OTP-29.1.1.
    pub(crate) fn loc_index_to_cover_id(&self, index: usize) -> u32 {
        crate::code_ix::raw::code_header_loc_index_to_cover_id(self.code_hdr, index)
    }

    /// Line-instruction index range of function `index`.
    // Port of erts/emulator/beam/erl_bif_coverage.c:238-239, OTP-29.1.1.
    pub(crate) fn coverage_func_range(&self, index: usize) -> (usize, usize) {
        let line_table = crate::code_ix::raw::code_header_line_table(self.code_hdr);
        (
            crate::code_ix::raw::line_tab_func_index(line_table, index),
            crate::code_ix::raw::line_tab_func_index(line_table, index + 1),
        )
    }

    /// `sys_memset(hdr->coverage, 0, …)`.
    // Port of erts/emulator/beam/erl_bif_coverage.c:466-478, OTP-29.1.1.
    pub(crate) fn reset_coverage(&self) -> bool {
        let bytes = match self.coverage_mode() {
            1 => self.coverage_num_functions(),
            2 => self.coverage_num_functions() * 8,
            3 => self.line_coverage_len(),
            4 => self.line_coverage_len() * 8,
            _ => return false,
        };
        crate::beamasm_integration::raw::memset(
            crate::code_ix::raw::code_header_coverage(self.code_hdr),
            bytes,
        );
        true
    }
}

/// Compile a module and retain both its executable mapping and embedded literals.
// Port of erts/emulator/beam/beam_load.c:125-230 and jit/asm_load.c:947-1155, OTP-29.1.1.
pub(crate) fn compile(
    state: &mut arinsal_beamops::LoaderState,
    input: &[u8],
    line_breakpoints: bool,
) -> Result<Arc<CompiledVersion>, arinsal_beamjit::CompileError> {
    let fragments = global_assembler().expect("beamasm_init built the global assembler");
    let bif_imports = arinsal_beamjit::bif_imports(&state.beam);
    let module_name = global_atoms()
        .text(state.beam.module_atom())
        .unwrap_or_default();
    let trace = crate::calls::trace_boot_enabled();
    if trace {
        eprintln!("arinsal boot: beamasm compiling {module_name}");
    }
    if let Err(error) = state.beam_load_prepare_emit(
        &bif_imports,
        line_breakpoints,
        crate::erl_init::erts_coverage_mode(),
    ) {
        return Err(arinsal_beamjit::CompileError::Assemble(format!(
            "{module_name}: {error}"
        )));
    }
    let emitted = emit_parsed_module(state, input, fragments)?;
    let lambda_literals: Vec<Option<i64>> = state.lambda_literals().collect();
    // Port of erts/emulator/beam/jit/asm_load.c:947-1000 (beam_load_finish_emit): the line
    // table's room, then the string table, the optional chunks and the checksum.
    let beam = &state.beam;
    let line_size = (!beam.lines.items().is_empty()).then(|| super::line_table_size(state));
    let debug_size = (beam.debug.item_count() > 0).then(|| super::debug_table_size(state));
    let (strings, attributes, compile_info, checksum) = (
        beam.strings.slice(input),
        beam.attributes.slice(input),
        beam.compile_info.slice(input),
        beam.checksum,
    );
    let ba = arinsal_beamjit::beamasm_ba_mut(state).expect("stp->ba of beam_load_prepare_emit");
    if let Some(line_size) = line_size {
        ba.embed_bss("line", line_size);
    }
    if let Some(debug_size) = debug_size {
        ba.embed_bss("debug", debug_size);
    }
    for (label, bytes) in [
        ("str", strings),
        ("attr", attributes),
        ("compile", compile_info),
        ("md5", checksum.as_slice()),
    ] {
        ba.embed_rodata(label, bytes);
    }
    // Transfer ownership of the coverage tables to the prepared code.
    state.transfer_coverage();
    let load_hdr = *state
        .load_hdr()
        .expect("load_hdr of beam_load_prepare_emit");
    // Move the code to its final location.
    let mut compiled = match arinsal_beamjit::beamasm_codegen(state, emitted) {
        Ok(compiled) => compiled,
        Err(error) => {
            return Err(error);
        }
    };
    // Port of erts/emulator/beam/jit/asm_load.c:1030-1067 (beam_load_finish_emit), OTP-29.1.1.
    let literal_area = arinsal_beam::beamfile_move_literals(&mut state.beam);
    let literal_area_ptr = literal_area.as_ptr();
    // Ensure deallocation of the literals in case the prepared code is deallocated.
    state.set_literal_area(literal_area);
    let beam = &state.beam;
    let statics = 0..beam.static_literals.count() as i64;
    let dynamics = (0..beam.dynamic_literals.count() as i64).map(|i| !i);
    for index in statics.chain(dynamics) {
        let term = arinsal_beam::beamfile_get_literal(beam, index);
        if let Err(error) = compiled.native.patch_literal(index, raw_word(term)) {
            return Err(arinsal_beamjit::CompileError::Assemble(format!(
                "{module_name}: literal {index}: {error:?}"
            )));
        }
    }
    // Port of erts/emulator/beam/jit/asm_load.c:1118-1122 (beam_load_finish_emit), OTP-29.1.1.
    if let Err(error) = compiled.native.patch_strings() {
        return Err(arinsal_beamjit::CompileError::Assemble(format!(
            "{module_name}: string table: {error:?}"
        )));
    }
    let lambda_literals = lambda_literals
        .into_iter()
        .map(|index| index.map(|index| raw_word(arinsal_beam::beamfile_get_literal(beam, index))))
        .collect();
    // Port of erts/emulator/beam/jit/asm_load.c:1177-1195 (beam_load_finalize_code), OTP-29.1.1:
    // every function of the module, a static NIF's call-NIF body included, is native code the
    // export addresses point at.
    let runtime_functions = compiled.functions.iter().collect::<Vec<_>>();
    if let Some(directory) = crate::debug_env::beamasm_dump()
        && let Err(error) = arinsal_beamasm::write_global_note(std::path::Path::new(directory))
    {
        eprintln!("arinsal beamasm dump: could not write global.asm: {error}");
    }
    if trace {
        eprintln!(
            "arinsal boot: beamasm compiled {} native={}",
            compiled.name,
            runtime_functions.len()
        );
        for function in &runtime_functions {
            eprintln!(
                "arinsal boot: beamasm native function {}/{}",
                function.name, function.arity
            );
        }
    }
    MODULES.fetch_add(1, Ordering::Relaxed);
    NATIVE.fetch_add(runtime_functions.len() as u64, Ordering::Relaxed);
    let code_start = compiled.native.memory.as_ptr() as usize;
    let code_end = code_start
        + compiled
            .native
            .memory
            .blocks()
            .iter()
            .map(|block| block.offset + block.size)
            .chain([compiled.native.memory.used()])
            .max()
            .expect("the span's used end");
    if lifetime_trace_enabled() {
        eprintln!(
            "[beamasm-lifetime] CodeMemory alloc module={} range={:#x}..{:#x}",
            compiled.name, code_start, code_end
        );
    }
    // Port of erts/emulator/beam/jit/asm_load.c:1177-1195 (beamasm_get_code), OTP-29.1.1.
    let mut export_addresses = Vec::with_capacity(beam.exports.count());
    for export in beam.exports.entries() {
        let name = export
            .function
            .as_atom()
            .expect("beamfile_read checked ExpT");
        let entry = *compiled
            .native
            .entries
            .get(&(export.label as u32))
            .expect("an export label is defined") as usize;
        export_addresses.push(((beam.module_atom(), name, export.arity as u32), entry));
    }
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp (BeamModuleAssembler::codegen: the
    // header copied from `stp->load_hdr`, `functions[]`, `on_load`) and
    // jit/asm_load.c:1030-1074 (beam_load_finish_emit: `literal_area`, `line_table`): the image's
    // head holds the module's `BeamCodeHeader` and `BeamCodeLineTab`, which the range of the
    // module starts with.
    let code_hdr = code_start + compiled.native.code_header;
    let mut compiled = compiled;
    let mut function_infos = Vec::with_capacity(compiled.functions.len());
    for function in &compiled.functions {
        let Some(entry) = compiled.native.entries.get(&function.label) else {
            return Err(arinsal_beamjit::CompileError::Assemble(format!(
                "{module_name}: function {}/{} has no native entry",
                function.name, function.arity
            )));
        };
        // The entry of a function label is its `ErtsCodeInfo`; its code follows.
        function_infos.push((*entry as usize, function));
    }
    function_infos.sort_unstable_by_key(|(ci, _)| *ci);
    let num_functions = beam.code.function_count as usize;
    if function_infos.len() != num_functions {
        return Err(arinsal_beamjit::CompileError::Assemble(format!(
            "{module_name}: {} functions emitted of {num_functions}",
            function_infos.len()
        )));
    }
    let section = |label| {
        compiled
            .native
            .get_rodata(label)
            .map_or(0, |offset| code_start + offset)
    };
    // Port of erts/emulator/beam/jit/asm_load.c:1081-1117: the chunks and their decoded sizes.
    let decoded_size = |chunk: &[u8]| {
        if chunk.is_empty() {
            Some(0)
        } else {
            arinsal_etf::decode_ext_size(chunk)
                .ok()
                .map(|size| size as u64)
        }
    };
    let (Some(attr_size_on_heap), Some(compile_size_on_heap)) =
        (decoded_size(attributes), decoded_size(compile_info))
    else {
        let name = if decoded_size(attributes).is_none() {
            "module attributes"
        } else {
            "compilation information"
        };
        return Err(arinsal_beamjit::CompileError::Assemble(format!(
            "bad external term representation of {name}"
        )));
    };
    let has_line_table = line_size.is_some();
    let hdr = arinsal_beamasm::common::beam_code::BeamCodeHeader {
        attr_ptr: if attributes.is_empty() {
            0
        } else {
            section("attr")
        },
        attr_size: attributes.len() as u64,
        attr_size_on_heap,
        compile_ptr: if compile_info.is_empty() {
            0
        } else {
            section("compile")
        },
        compile_size: compile_info.len() as u64,
        compile_size_on_heap,
        md5_ptr: section("md5"),
        literal_area: literal_area_ptr,
        on_load: compiled
            .on_load
            .and_then(|index| compiled.functions.get(index))
            .and_then(|function| compiled.native.entries.get(&function.label))
            .map_or(0, |entry| *entry as usize),
        line_table: if has_line_table { section("line") } else { 0 },
        debug: if debug_size.is_some() {
            section("debug")
        } else {
            0
        },
        ..load_hdr
    };
    let functions_at = code_hdr
        + std::mem::offset_of!(
            arinsal_beamasm::common::beam_code::BeamCodeHeader,
            functions
        );
    // The header, then (asm_load.c:1072-1078) `code_hdr_rw->line_table = finish_line_table`
    // and `code_hdr_rw->debug = finish_debug_table`, through the writable view.
    let memory = &mut compiled.native.memory;
    let text_base = code_start + compiled.native.text_offset;
    let span = memory.capacity();
    memory
        .write(0, span, |rw| {
            let mut rw = super::raw::ModuleRw::new(rw, code_start);
            for (index, word) in hdr.head_words().into_iter().enumerate() {
                rw.put(code_hdr + index * 8, word);
            }
            for (index, (ci, _)) in function_infos.iter().enumerate() {
                rw.put(functions_at + index * 8, *ci as u64);
            }
            rw.put(functions_at + num_functions * 8, code_end as u64);
            if has_line_table {
                super::finish_line_table(
                    &mut rw,
                    hdr.line_table,
                    state,
                    text_base,
                    code_end - text_base,
                );
            }
            if debug_size.is_some() {
                super::finish_debug_table(&mut rw, hdr.debug, state);
            }
        })
        .expect("the span itself");
    if lifetime_trace_enabled() {
        eprintln!(
            "[beamasm-lifetime] compiled module={} range={:#x}..{:#x} native={}",
            compiled.name,
            code_start,
            code_end,
            function_infos.len()
        );
    }
    let version = Arc::new(CompiledVersion {
        import_patches: compiled.native.import_patches,
        memory: std::sync::Mutex::new(compiled.native.memory),
        code_hdr,
        export_addresses,
        code_start,
        code_end,
        catches: compiled
            .native
            .catches
            .iter()
            .map(|site| (site.patch, site.handler as usize))
            .collect(),
        lambda_entries: compiled
            .native
            .lambda_entries
            .into_iter()
            .map(|(index, target)| (index, target as usize))
            .collect(),
        lambda_patches: compiled.native.lambda_patches,
        lambda_literals,
    });
    Ok(version)
}

fn raw_word(term: Term) -> u64 {
    term.tagged_word()
}

pub(crate) fn print_stats() {
    if !crate::debug_env::beamasm_stats() || PRINTED.swap(true, Ordering::Relaxed) {
        return;
    }
    eprintln!(
        "ARINSAL_BEAMASM_STATS modules={} native_functions={}",
        MODULES.load(Ordering::Relaxed),
        NATIVE.load(Ordering::Relaxed),
    );
}
