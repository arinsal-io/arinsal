//! The arm side of the VM's BeamAsm load: the module environment of the arm emitters,
//! their fragment sets and the compiled version they produce.
//!
//! Port of erts/emulator/beam/jit/arm/instr_bs.cpp and beam_asm_module.cpp, OTP-29.1.1.

use super::*;
use arinsal_beam::BeamFile;
use arinsal_beamasm::{
    dispatch::CompareHelpers, dispatch::DispatchFragments, guard::CompareShared,
};
use arinsal_beamjit::{ModuleEnv, compile_parsed_module_with_options};
use arinsal_term::{Term, TermBuilder, VecHeap, from_owned, global_atoms};
use num_bigint::BigInt;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock, Weak};

/// The arm `beamasm_init`: the shared fragments and the run-process stub, whose code pointers
/// are published as erts' `beam_*` globals.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:243-397 (beamasm_init), OTP-29.1.1.
pub(crate) fn beamasm_init() {
    // erts_exit(ERTS_ABORT_EXIT, ...) when the global code cannot be generated.
    let fragments = fragments().expect("beamasm_init: the arm fragments");
    crate::beam_jit_main::publish(&crate::beam_jit_main::BeamCodePtrs {
        run_process: fragments.run_process().map_or(0, |(start, _)| start),
        // arm's Rust process_main gives a call with no native caller the exit bridge as LR,
        // the stack bottom erts marks with `beam_normal_exit`.
        normal_exit: arinsal_beamasm::rt::arinsal_enter_native_return as *const () as usize,
        export_trampoline: fragments.export_trampoline(),
        save_calls_export: fragments.save_calls_export(),
        save_calls_fun: fragments.save_calls_fun(),
        unloaded_fun: fragments.unloaded_fun(),
        i_line_breakpoint_cleanup: fragments.line_breakpoint_cleanup(),
        // arm runs the Rust process_main shaped like beam_emu.c until its migration, so
        // `beam_exit` is that loop's `error_action_code` instruction (beam_emu.c `beam_exit_`).
        exit: crate::process::beam_exit_address(),
        // `beam_bif_export_trap = (ErtsCodePtr)bga->get_bif_export_trap()`
        // (beam_jit_main.cpp:393).
        bif_export_trap: fragments.bif_export_trap(),
        // arm still enters these through the `raw.rs` global_asm stubs until its own
        // erts_beamasm port; they are the `beam_*` CPs of BeamIsReturn*.
        exception_trace: arinsal_beamasm::rt::arinsal_exception_trace as *const () as usize,
        return_trace: arinsal_beamasm::rt::arinsal_return_trace as *const () as usize,
        return_to_trace: arinsal_beamasm::rt::arinsal_return_to_trace as *const () as usize,
        call_trace_return: arinsal_beamasm::rt::arinsal_call_trace_return as *const () as usize,
    });
    arinsal_beamasm::set_process_main_labels(fragments.dispatch_nif(), fragments.dispatch_bif());
}

/// The `call_nif_yield_helper` global fragment, which `call_nif` code jumps to.
pub(crate) fn call_nif_yield_helper() -> Option<usize> {
    fragments().map(DispatchFragments::call_nif_yield_helper)
}

fn fragments() -> Option<&'static DispatchFragments> {
    static FRAGMENTS: OnceLock<Option<DispatchFragments>> = OnceLock::new();
    FRAGMENTS
        .get_or_init(|| {
            let fragments = DispatchFragments::with_line_breakpoint_helpers(
                arinsal_beamasm::dispatch::DispatchRuntimeHelpers {
                    export: crate::native_helpers::arinsal_beamasm_export_trampoline as *const ()
                        as usize,
                    light_bif: crate::native_helpers::arinsal_beamasm_call_light_bif_shared
                        as *const () as usize,
                    light_bif_gc: crate::raw::gc_ffi::erts_gc_after_bif_call_lhf as *const ()
                        as usize,
                    exception_resolver: crate::beam_common::handle_error as *const () as usize,
                    save_calls_export: crate::native_helpers::arinsal_beamasm_save_calls_export
                        as *const () as usize,
                    unloaded_fun: crate::native_helpers::arinsal_beamasm_fun_resolver as *const ()
                        as usize,
                    save_calls_fun: crate::fun_dispatch::arinsal_beamasm_save_calls_fun as *const ()
                        as usize,
                    compare: CompareHelpers {
                        eq: crate::utils::eq as *const () as usize,
                        cmp_atoms: crate::native_hooks::erts_cmp_atoms as *const () as usize,
                        cmp_compound: crate::native_hooks::erts_cmp_compound as *const () as usize,
                    },
                    line_breakpoint: arinsal_beamasm::dispatch::LineBreakpointHelpers {
                        garbage_collect: yield_fragments()?.garbage_collect(),
                        prepare_call:
                            crate::raw::line_breakpoint::arinsal_beamasm_line_breakpoint_prepare
                                as *const () as usize,
                        cleanup:
                            crate::raw::line_breakpoint::arinsal_beamasm_line_breakpoint_cleanup
                                as *const () as usize,
                    },
                    apply: crate::raw::beam_common_ffi::apply as *const () as usize,
                    call_error_handler: crate::native_helpers::arinsal_beamasm_call_error_handler
                        as *const () as usize,
                    beam_jit_call_nif: crate::beam_jit_common::beam_jit_call_nif as *const ()
                        as usize,
                    beam_jit_call_bif: crate::beam_jit_common::beam_jit_call_bif as *const ()
                        as usize,
                    erts_call_nif_early: crate::natives::nif::erts_call_nif_early as *const ()
                        as usize,
                    context_switch: yield_fragments()?.context_switch(),
                    do_schedule: yield_fragments()?.do_schedule(),
                    the_active_code_index: std::ptr::from_ref(
                        &crate::code_ix::the_active_code_index,
                    ) as usize,
                    erts_generic_breakpoint: crate::trace_bp::erts_generic_breakpoint as *const ()
                        as usize,
                    debug_bp_error_handler: crate::beam_common::call_error_handler_abi as *const ()
                        as usize,
                    raise_exception_shared: raise_fragments()?.raise_exception_shared(),
                },
            )
            .ok()?;
            Some(fragments)
        })
        .as_ref()
}

/// Registers the global run-process fragment in the initialized code-index range array.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:327-397 (`erts_beamasm` module range),
// OTP-29.1.1.
pub(crate) fn register_global_code_ranges() {
    if let Some((start, end)) = fragments()
        .expect("beamasm_init: the arm fragments")
        .run_process()
    {
        // The stub has no module or function name in erts; `undefined` is an existing atom for
        // the metadata needed by the native entry bridge.
        let names = arinsal_term::global_atoms();
        let module = "$beam_run_process";
        let undefined = names.get("undefined").expect("predefined atom");
        let info = crate::NativeFunction {
            fragment: true,
            start,
            end,
            module,
            module_atom: undefined,
            function: module,
            function_atom: undefined,
            arity: 3,
            line: None,
            file: None,
            file_term: None,
            line_table: Default::default(),
        };
        crate::register_native_function(info).expect("register run-process stub");
    }
}

fn yield_fragments() -> Option<&'static arinsal_beamasm::yield_frag::YieldFragments> {
    static FRAGMENTS: OnceLock<Option<arinsal_beamasm::yield_frag::YieldFragments>> =
        OnceLock::new();
    FRAGMENTS
        .get_or_init(|| {
            arinsal_beamasm::yield_frag::YieldFragments::new(
                crate::erl_gc::erts_garbage_collect_nobump as *const () as usize,
                crate::PROCESS_STATE_OFFSET as u32,
            )
            .ok()
        })
        .as_ref()
}

fn raise_fragments() -> Option<&'static arinsal_beamasm::raise_frag::RaiseFragments> {
    static FRAGMENTS: OnceLock<Option<arinsal_beamasm::raise_frag::RaiseFragments>> =
        OnceLock::new();
    FRAGMENTS
        .get_or_init(|| {
            arinsal_beamasm::raise_frag::RaiseFragments::new(
                crate::beam_common::handle_error as *const () as usize,
                crate::beam_common::erts_sanitize_freason as *const () as usize,
                yield_fragments().map_or(0, |fragments| fragments.context_switch()),
            )
            .ok()
        })
        .as_ref()
}

fn receive_fragments() -> Option<&'static arinsal_beamasm::receive_frag::ReceiveFragments> {
    static FRAGMENTS: OnceLock<Option<arinsal_beamasm::receive_frag::ReceiveFragments>> =
        OnceLock::new();
    FRAGMENTS
        .get_or_init(|| {
            arinsal_beamasm::receive_frag::ReceiveFragments::new(
                crate::receive::erts_proc_sig_receive_helper,
                crate::beam_jit_common::beam_jit_decode_dist,
                crate::beam_jit_common::beam_jit_wait_unlocked,
                crate::beam_jit_common::beam_jit_wait_locked,
                yield_fragments()?.context_switch(),
                arinsal_beamasm::receive_frag::MsgOffsets {
                    sig_qs_save: crate::PROCESS_SIGQ_SAVE_OFFSET as u32,
                    message_term: crate::ERTS_MESSAGE_TERM_OFFSET as u32,
                    state: crate::PROCESS_STATE_OFFSET as u32,
                    def_arg_reg5: crate::PROCESS_DEF_ARG_REG5_OFFSET as u32,
                },
            )
            .ok()
        })
        .as_ref()
}

fn map_fragments() -> Option<&'static arinsal_beamasm::map::MapFragments> {
    static FRAGMENTS: OnceLock<Option<arinsal_beamasm::map::MapFragments>> = OnceLock::new();
    FRAGMENTS
        .get_or_init(|| {
            arinsal_beamasm::map::MapFragments::new(raise_fragments()?.raise_exception()).ok()
        })
        .as_ref()
}

static MODULES: AtomicU64 = AtomicU64::new(0);
static NATIVE: AtomicU64 = AtomicU64::new(0);
static NATIVE_CALLS: AtomicU64 = AtomicU64::new(0);
static NATIVE_YIELDS: AtomicU64 = AtomicU64::new(0);
static CALL_UNPORTED: AtomicU64 = AtomicU64::new(0);
/// `CallUnported` exits per target, kept only under `ARINSAL_BEAMASM_STATS`.
static CALL_UNPORTED_TARGETS: std::sync::Mutex<std::collections::BTreeMap<String, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
static PRINTED: AtomicBool = AtomicBool::new(false);
fn lifetime_trace_enabled() -> bool {
    crate::native_bridge::lifetime_trace_enabled()
}

/// Owns a compiled module version and the heap that backs its embedded literals.
pub(crate) struct CompiledVersion {
    module: String,
    /// The `-on_load` function the emitter found.
    pub(crate) on_load: Option<(String, u8)>,
    /// The code-memory offsets of the patch slots of each import-table entry
    /// (`imports[index].patches`), which the install fills with the import's `Export`
    /// (`beamasm_patch_import` of `beam_load_finalize_code`).
    import_patches: HashMap<u32, Vec<usize>>,
    installed: AtomicBool,
    memory: std::sync::Mutex<arinsal_a64::exec::CodeMemory>,
    /// The native entry breakpoint of each function: its name atom and arity, the patch site
    /// and the branch the site holds while the breakpoint is off.
    trace_breakpoints: Vec<((arinsal_term::Atom, u8), usize, u32)>,
    // Line breakpoint patch sites: source line, branch word offset, original branch.
    line_breakpoints: Vec<(u32, usize, u32)>,
    // Return addresses of enabled line-breakpoint hits, ascending.
    line_breakpoint_returns: Vec<(usize, usize)>,
    literal_heap: std::sync::Mutex<Option<Arc<VecHeap>>>,
    // The module's literal area, which native code refers to directly.
    _module_literals: arinsal_loader::LiteralArea,
    // Coverage pointers embedded in native code remain valid through the code version's lifetime.
    _coverage: Option<arinsal_loader::Coverage>,
    native_functions: crate::native_bridge::FunctionTable,
    /// The code address of each exported function (`beamasm_get_code` of its label), which
    /// `erts_finish_loading` writes into the export.
    export_addresses: Vec<(Mfa, usize)>,
    code_start: usize,
    code_end: usize,
    /// The `catches` of the module assembler: (code-memory offset of the tag load, handler address).
    catches: Vec<(usize, usize)>,
    /// `catches` of the module (`ErtsCodeIndex`-independent list head into `bccix`), set by
    /// `patch_catches` at install.
    catch_head: std::sync::atomic::AtomicU32,
    lambda_entries: Vec<Arc<arinsal_term::FunEntry>>,
    lambda_targets: Vec<(Arc<arinsal_term::FunEntry>, usize)>,
}

/// Enable or remove native entry breakpoints for traced functions of one module.
// Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:231-250, OTP-29.1.1.
// Batched per module: a per-function call rescanned every version's breakpoint table, which made
// a `{'_','_','_'}` trace pattern quadratic in the loaded code.
pub(crate) fn patch_native_breakpoints(module: &str, wanted: &[(&str, u8, bool)]) {
    if wanted.is_empty() {
        return;
    }
    let Ok(versions) = compiled_versions().read() else {
        return;
    };
    let atoms = global_atoms();
    let wanted = wanted
        .iter()
        .filter_map(|&(function, arity, enabled)| Some(((atoms.get(function)?, arity), enabled)))
        .collect::<HashMap<_, _>>();
    for version in versions
        .iter()
        .filter_map(Weak::upgrade)
        .filter(|version| version.module == module)
    {
        let Ok(mut memory) = version.memory.lock() else {
            continue;
        };
        for (key, offset, branch) in &version.trace_breakpoints {
            let Some(&enabled) = wanted.get(key) else {
                continue;
            };
            // Port of erts/emulator/beam/beam_bp.c:625-640 (consolidate_bp_data /
            // uninstall_breakpoint), OTP-29.1.1.
            let ci = *offset - TRAMPOLINE_BRANCH_OFFSET;
            let _ = if enabled {
                erts_asm_bp_set_flag(&mut memory, ci, ERTS_ASM_BP_FLAG_BP)
            } else {
                erts_asm_bp_unset_flag(&mut memory, ci, *branch, ERTS_ASM_BP_FLAG_BP)
            };
        }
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
    disabled: u32,
    flag: u8,
) -> Result<(), arinsal_a64::exec::ExecError> {
    memory.write(ci, TRAMPOLINE_BRANCH_OFFSET + 4, |rw| {
        rw[BREAKPOINT_FLAG_OFFSET] &= !flag;
        if rw[BREAKPOINT_FLAG_OFFSET] == 0 {
            rw[TRAMPOLINE_BRANCH_OFFSET..].copy_from_slice(&disabled.to_le_bytes());
        }
    })
}

/// The address standing for the instrumented function in the stack frame of a native
/// line-breakpoint hit whose breakpoint call returns to `address`; `None` when `address` is
/// not such a return address.
pub(crate) fn line_breakpoint_site(address: usize) -> Option<usize> {
    let versions = compiled_versions().read().ok()?;
    versions
        .iter()
        .filter_map(Weak::upgrade)
        .find_map(|version| {
            if !(version.code_start..version.code_end).contains(&address) {
                return None;
            }
            let index = version
                .line_breakpoint_returns
                .binary_search_by_key(&address, |(resume, _)| *resume)
                .ok()?;
            Some(version.line_breakpoint_returns[index].1)
        })
}

impl CompiledVersion {
    pub(crate) fn has_line(&self, line: u32) -> bool {
        self.native_functions
            .iter()
            .any(|function| function.line_table.has_line(line))
    }

    /// Reads the instruction at each line site as `erts_is_line_breakpoint_code` does.
    // Port of erts/emulator/beam/beam_bp.c (erts_is_line_breakpoint_code), OTP-29.1.1.
    pub(crate) fn line_breakpoint_enabled(&self, line: u32) -> bool {
        let Some((_, offset, _)) = self
            .line_breakpoints
            .iter()
            .find(|(site_line, _, _)| *site_line == line)
        else {
            return false;
        };
        let memory = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::beamasm_integration::raw::read_code_u32(memory.ptr_at(*offset)) == 0xd503_201f
    }

    /// Reads and patches each code site, as `line_breakpoint_finisher` does per location.
    // Port of erts/emulator/beam/erl_debugger.c (line_breakpoint_finisher), OTP-29.1.1.
    pub(crate) fn set_line_breakpoint(&self, line: u32, enabled: bool) {
        let mut memory = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &(site_line, offset, branch) in &self.line_breakpoints {
            if site_line != line {
                continue;
            }
            let current_enabled =
                crate::beamasm_integration::raw::read_code_u32(memory.ptr_at(offset))
                    == 0xd503_201f;
            if current_enabled != enabled {
                let instruction = if enabled { 0xd503_201f_u32 } else { branch };
                memory
                    .write_bytes(offset, &instruction.to_le_bytes())
                    .expect("line breakpoint site inside the module's code");
            }
        }
    }

    /// Address of the code entry for this version's `-on_load` function.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:994 (get_on_load_address), OTP-29.1.1.
    pub(crate) fn on_load_address(&self) -> Option<usize> {
        let (name, arity) = self.on_load.as_ref()?;
        self.native_functions
            .iter()
            .find(|native| native.function == *name && native.arity == *arity)
            .map(|native| native.start)
    }

    /// Whether `address` lies in this version's generated code.
    pub(crate) fn contains_code(&self, address: usize) -> bool {
        (self.code_start..self.code_end).contains(&address)
    }

    /// `code_hdr->functions[index]`: the function with number `index` of this version.
    // Port of erts/emulator/beam/beam_code.h (BeamCodeHeader.functions), OTP-29.1.1: the code
    // is emitted in function order, so the address order is the function order.
    pub(crate) fn function(&self, index: usize) -> Option<&crate::NativeFunction> {
        self.native_functions.get(index)
    }

    /// Resolves a native PC to its function in this compiled module version.
    // Port of erts/emulator/beam/beam_ranges.c:245-289 (erts_lookup_function_info), OTP-29.1.1.
    pub(crate) fn native_function_for_pc(&self, pc: usize) -> Option<&crate::NativeFunction> {
        let index = self
            .native_functions
            .partition_point(|function| function.start <= pc);
        self.native_functions
            .get(index.checked_sub(1)?)
            .filter(|function| pc < function.end)
    }

    /// The `ErtsCodeInfo` address of the native code of `function/arity`.
    pub(crate) fn code_info(&self, function: arinsal_term::Atom, arity: u8) -> Option<usize> {
        self.trace_breakpoints
            .iter()
            .find(|(key, _, _)| *key == (function, arity))
            .map(|(_, offset, _)| self.code_start + offset - TRAMPOLINE_BRANCH_OFFSET)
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
        let offset = ci - self.code_start;
        let Some(&(_, _, disabled)) = self
            .trace_breakpoints
            .iter()
            .find(|(_, site, _)| *site == offset + TRAMPOLINE_BRANCH_OFFSET)
        else {
            return;
        };
        let mut memory = self
            .memory
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        erts_asm_bp_unset_flag(&mut memory, offset, disabled, flag)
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
        self: &Arc<Self>,
        module: &arinsal_loader::Module,
        deferred: bool,
    ) -> bool {
        if !self.native_functions.is_empty()
            && crate::native_bridge::register_native_module(
                &self.native_functions,
                self.code_start,
                self.code_end,
            )
            .is_err()
        {
            return false;
        }
        self.patch_catches();
        let code_index = crate::code_ix::global().staging();
        for (entry, target) in &self.lambda_targets {
            entry.set_fun_code(code_index, *target);
        }
        if let Ok(mut versions) = compiled_versions().write() {
            versions.retain(|version| version.strong_count() != 0);
            versions.push(Arc::downgrade(self));
        }
        self.installed.store(true, Ordering::Release);
        publish_module(module, &self.export_addresses, deferred, |imports| {
            self.patch_imports(imports);
        });
        true
    }
    /// Queues the version's literals for release; its exports were redirected by
    /// `delete_code` when it stopped being current. Run when the version is freed explicitly (purge
    /// `complete`, a load that reclaims it), never from drop: the code is gone at that point
    /// whatever else still holds this value, like the explicit free of the old code header in
    /// erts.
    // Port of erts/emulator/beam/beam_bif_load.c (erts_internal_purge_module_2 complete:
    // erts_queue_release_literals after the code is freed), OTP-29.1.1.
    pub(crate) fn unpublish(&self) {
        // Port of erts/emulator/beam/beam_bif_load.c:2269 (beam_catches_delmod in purge
        // complete), OTP-29.1.1.
        let code = crate::code_ix::global();
        crate::beam_catches::beam_catches_delmod(
            code,
            self.catch_head
                .swap(crate::beam_catches::BEAM_CATCHES_NIL, Ordering::Relaxed),
            self.code_start,
            self.code_end - self.code_start,
            code.active(),
        );
        self.retire_literals();
    }

    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:507-530 (patchCatches) and
    // jit/asm_load.c:1175 (`inst_p->catches = beamasm_patch_catches`), OTP-29.1.1: every catch of
    // the module is consed onto the staging pool and its tag written into the `mov` that loads it.
    /// `beamasm_patch_import` of every import-table entry: each of its sites holds the `Export`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:533-543 (patchImport), OTP-29.1.1.
    fn patch_imports(&self, imports: &[&'static Arc<arinsal_term::ExportEntry>]) {
        let mut memory = self
            .memory
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (index, import) in imports.iter().enumerate() {
            let word = (Arc::as_ptr(import) as u64).to_le_bytes();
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

    fn patch_catches(&self) {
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
        self.catch_head.store(catch_no, Ordering::Relaxed);
    }

    fn retire_literals(&self) {
        let heap = self
            .literal_heap
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(heap) = heap {
            // Port of erts/emulator/beam/beam_bif_load.c:2341
            // (erts_queue_release_literals), OTP-29.1.1: purged code literals
            // are copied out by the same collector as interpreter literals.
            if lifetime_trace_enabled() {
                eprintln!(
                    "[beamasm-lifetime] retire literal heap module={} words={}",
                    self.module,
                    heap.used_words()
                );
            }
            arinsal_pterm::global_store().retire_module_area(heap);
        }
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
    pub(crate) fn coverage_mode(&self) -> u64 {
        self._coverage
            .as_ref()
            .map_or(0, |coverage| coverage.mode as u64)
    }

    /// `hdr->num_functions`.
    pub(crate) fn coverage_num_functions(&self) -> usize {
        self.native_functions.len()
    }

    /// `hdr->line_coverage_len`.
    pub(crate) fn line_coverage_len(&self) -> usize {
        self._coverage.as_ref().map_or(0, |coverage| coverage.len())
    }

    /// `hdr->functions[index]->mfa.{function,arity}`.
    pub(crate) fn coverage_function_mfa(&self, index: usize) -> Option<(arinsal_term::Atom, u8)> {
        let function = self.native_functions.get(index)?;
        Some((function.function_atom, function.arity))
    }

    /// `hdr->coverage` as a byte table.
    pub(crate) fn coverage_byte(&self, index: usize) -> u8 {
        self._coverage
            .as_ref()
            .and_then(|coverage| coverage.load(index))
            .unwrap_or(0) as u8
    }

    /// `hdr->coverage` as a word table.
    pub(crate) fn coverage_word(&self, index: usize) -> u64 {
        self._coverage
            .as_ref()
            .and_then(|coverage| coverage.load(index))
            .unwrap_or(0)
    }

    /// `hdr->line_coverage_valid[index]`.
    pub(crate) fn line_coverage_valid(&self, index: usize) -> bool {
        self._coverage
            .as_ref()
            .is_some_and(|coverage| index < coverage.len())
    }

    /// `lt->loc_tab[index]`.
    pub(crate) fn line_location(&self, index: usize) -> u32 {
        self._coverage
            .as_ref()
            .and_then(|coverage| coverage.lines.get(index).copied())
            .unwrap_or(0)
    }

    /// `hdr->loc_index_to_cover_id[index]`.
    pub(crate) fn loc_index_to_cover_id(&self, index: usize) -> u32 {
        self._coverage
            .as_ref()
            .and_then(|coverage| coverage.cover_ids.get(index).copied())
            .unwrap_or(0)
    }

    /// Line-instruction index range of function `index`.
    pub(crate) fn coverage_func_range(&self, index: usize) -> (usize, usize) {
        let Some(coverage) = self._coverage.as_ref() else {
            return (0, 0);
        };
        let mut start = None;
        let mut end = 0;
        for (probe, owner) in coverage.function_owners.iter().enumerate() {
            if *owner as usize == index {
                if start.is_none() {
                    start = Some(probe);
                }
                end = probe + 1;
            }
        }
        (start.unwrap_or(end), end)
    }

    /// `sys_memset(hdr->coverage, 0, …)`.
    pub(crate) fn reset_coverage(&self) -> bool {
        let Some(coverage) = self._coverage.as_ref() else {
            return false;
        };
        coverage.reset();
        true
    }
}

impl Drop for CompiledVersion {
    fn drop(&mut self) {
        // Port of erts/emulator/beam/beam_bif_load.c (purge: fun entries of the purged code
        // dispatch to the unloaded-fun handler), OTP-29.1.1: a cleared slot sends the call
        // to the call_fun resolver, which raises through the error handler.
        // Port of erts/emulator/beam/erl_fun.c:157-179 (fun_purge_foreach: entries of the
        // purged code enter beam_unloaded_fun), OTP-29.1.1.
        let unloaded = arinsal_term::beam_unloaded_fun();
        for entry in &self.lambda_entries {
            for ix in 0..arinsal_term::ERTS_NUM_CODE_IX {
                let target = entry.dispatch_target.address(ix);
                if self.code_start <= target && target < self.code_end {
                    // set_fun_code refuses a pending purge (erl_fun.c erts_set_fun_code).
                    // fun_purge_foreach already stored the old address in the marker and
                    // unloaded one index; the other indexes may still enter this area.
                    if entry
                        .pend_purge_address
                        .load(std::sync::atomic::Ordering::Acquire)
                        == 0
                    {
                        entry.set_fun_code(ix, unloaded);
                    } else {
                        entry.dispatch_target.set_address(ix, unloaded);
                    }
                }
            }
        }
        if self.installed.load(Ordering::Acquire) {
            self.retire_literals();
        }
        if self.installed.load(Ordering::Acquire) && !self.native_functions.is_empty() {
            crate::native_bridge::unregister_native_module(self.code_start, self.code_end);
        }
        if lifetime_trace_enabled() {
            eprintln!(
                "[beamasm-lifetime] CodeMemory drop module={} range={:#x}..{:#x}",
                self.module, self.code_start, self.code_end
            );
        }
    }
}

fn compiled_versions() -> &'static RwLock<Vec<Weak<CompiledVersion>>> {
    static VERSIONS: OnceLock<RwLock<Vec<Weak<CompiledVersion>>>> = OnceLock::new();
    VERSIONS.get_or_init(|| RwLock::new(Vec::new()))
}

pub(crate) fn owns_native_address(address: usize) -> bool {
    let Ok(versions) = compiled_versions().read() else {
        return false;
    };
    versions.iter().any(|version| {
        version
            .upgrade()
            .is_some_and(|version| version.code_start <= address && address < version.code_end)
    })
}

struct VmModuleEnv<'a> {
    literal_heap: std::cell::RefCell<&'a mut VecHeap>,
    dynamic_integer_literals: std::cell::RefCell<Vec<u64>>,
    literals: Vec<u64>,
    /// The literals the load added after those of the file, by literal index.
    /// The words of the added literals, by literal index minus `literals.len()`.
    added_literals: std::cell::RefCell<Vec<Option<u64>>>,
    zero_capture_funs: HashMap<u32, u64>,
    lambda_entries: HashMap<u32, Arc<arinsal_term::FunEntry>>,
    /// `stp->bif_imports`: the BIF function of each import, zero for a non-BIF.
    bif_imports: Vec<usize>,
    export_trampoline: usize,
    light_bif_fragment: usize,
    light_bif_helper_fragment: usize,
    breakpoint_fragment: usize,
    line_breakpoint_fragment: usize,
    /// `BIF_TRAP_EXPORT(BIF_send_2)`: the `erlang:send/2` export of the module's code.
    send_export: usize,
    string_table_base: usize,
    functions: Vec<(String, u8)>,
    coverage: Option<arinsal_loader::Coverage>,
    lambda_targets: std::cell::RefCell<HashMap<u32, usize>>,
    _lifetime: std::marker::PhantomData<&'a BeamFile>,
}

impl<'a> VmModuleEnv<'a> {
    fn new(
        beam: &'a BeamFile,
        module: &arinsal_loader::Module,
        literal_heap: &'a mut VecHeap,
        bif_imports: Vec<usize>,
        send_export: usize,
        fragments: &DispatchFragments,
    ) -> Result<Self, String> {
        let mut literals = Vec::with_capacity(beam.literals.len());
        for index in 0..beam.literals.len() {
            // Port of erts/emulator/beam/jit/asm_load.c (beamasm_codegen: literals live in the
            // module's literal area), OTP-29.1.1: native code refers to the same literal terms
            // as the interpreter's code of this module.
            let term = module
                .literal_term(index as u32)
                .ok_or_else(|| format!("literal {index} is not decoded"))?;
            literals.push(raw_word(term));
        }
        // Port of erts/emulator/beam/generators.tab:255-295 (gen.create_local_record): the
        // definition literal of every record follows the BEAM literals.
        literals.extend(module.record_defs.iter().map(|cons| raw_word(*cons)));
        let mut zero_capture_funs = HashMap::new();
        let lambda_entries = module
            .funs
            .iter()
            .map(|slot| (slot.entry.old_index, Arc::clone(&slot.entry)))
            .collect();
        for lambda in beam.lambdas.iter().filter(|lambda| lambda.num_free == 0) {
            let slot = module
                .funs
                .iter()
                .find(|slot| slot.entry.old_index == lambda.index)
                .ok_or_else(|| format!("zero-capture fun {} has no loaded entry", lambda.index))?;
            let term = TermBuilder::new(literal_heap)
                .local_fun(&slot.entry, &[])
                .map_err(|error| format!("zero-capture fun {}: {error:?}", lambda.index))?;
            zero_capture_funs.insert(lambda.index, raw_word(term));
        }
        Ok(Self {
            literal_heap: std::cell::RefCell::new(literal_heap),
            dynamic_integer_literals: std::cell::RefCell::new(Vec::new()),
            literals,
            added_literals: std::cell::RefCell::new(Vec::new()),
            zero_capture_funs,
            lambda_entries,
            bif_imports,
            export_trampoline: fragments.export_trampoline(),
            light_bif_fragment: fragments.call_light_bif(),
            light_bif_helper_fragment: fragments.call_light_bif_helper(),
            breakpoint_fragment: fragments.breakpoint(),
            line_breakpoint_fragment: fragments.line_breakpoint(),
            send_export,
            string_table_base: module.strings.as_ptr() as usize,
            functions: if module.awaits_native_functions() {
                // A module without the interpreter form: its functions in code order, the
                // indices of its function coverage slots (asm_load.c:757-769).
                beam.code
                    .instructions
                    .iter()
                    .filter(|instruction| instruction.op == arinsal_spec::Opcode::FuncInfo)
                    .filter_map(|instruction| {
                        let name = match instruction.args.get(1)? {
                            arinsal_beam::Operand::Atom(index) => beam.atom(*index)?,
                            _ => return None,
                        };
                        let arity = match instruction.args.get(2)? {
                            arinsal_beam::Operand::U(arity) => u8::try_from(*arity).ok()?,
                            _ => return None,
                        };
                        Some((name.to_owned(), arity))
                    })
                    .collect()
            } else {
                module
                    .functions
                    .iter()
                    .map(|(_, function, arity)| ((*function).to_owned(), *arity))
                    .collect()
            },
            coverage: module.coverage.clone(),
            lambda_targets: std::cell::RefCell::new(HashMap::new()),
            _lifetime: std::marker::PhantomData,
        })
    }
}

impl VmModuleEnv<'_> {
    // Port of erts/emulator/beam/beam_file.c (beamfile_add_literal), OTP-29.1.1.
    fn make_integer_literal(&self, value: BigInt) -> Result<u64, String> {
        let mut heap = self.literal_heap.borrow_mut();
        from_owned(&arinsal_etf::OwnedTerm::BigInt(value), &mut **heap)
            .map(raw_word)
            .map_err(|error| format!("integer literal: {error:?}"))
    }

    fn add_dynamic_integer_literal(&self, value: BigInt) -> Result<i64, String> {
        let word = self.make_integer_literal(value)?;
        let mut literals = self.dynamic_integer_literals.borrow_mut();
        let index = i64::try_from(literals.len()).map_err(|_| "dynamic literal index overflow")?;
        literals.push(word);
        Ok(!index)
    }
}

impl ModuleEnv for VmModuleEnv<'_> {
    fn function_coverage_probe(
        &self,
        function: &str,
        arity: u8,
    ) -> Option<arinsal_beamjit::CoverageProbe> {
        let coverage = self.coverage.as_ref()?;
        if !matches!(
            coverage.mode,
            arinsal_loader::CoverageMode::Function | arinsal_loader::CoverageMode::FunctionCounters
        ) {
            return None;
        }
        let owner = self
            .functions
            .iter()
            .position(|(name, found_arity)| name == function && *found_arity == arity)?;
        let index = coverage
            .function_owners
            .iter()
            .position(|owner_index| *owner_index as usize == owner)?;
        Some(arinsal_beamjit::CoverageProbe {
            address: coverage.probe_address(index)?,
            flags: coverage.stores_flags(),
        })
    }

    fn line_coverage_probe(
        &self,
        location: u32,
        cover_id: u32,
    ) -> Option<arinsal_beamjit::CoverageProbe> {
        let coverage = self.coverage.as_ref()?;
        if !matches!(
            coverage.mode,
            arinsal_loader::CoverageMode::Line | arinsal_loader::CoverageMode::LineCounters
        ) {
            return None;
        }
        let index = coverage.line_probe_mappings.iter().find_map(
            |(found_location, found_cover_id, counter)| {
                (*found_location == location && *found_cover_id == cover_id)
                    .then_some(*counter as usize)
            },
        )?;
        Some(arinsal_beamjit::CoverageProbe {
            address: coverage.probe_address(index)?,
            flags: coverage.stores_flags(),
        })
    }

    fn integer_literal(&self, value: i64) -> Result<i64, String> {
        self.add_dynamic_integer_literal(BigInt::from(value))
    }

    fn bigint_literal(&self, decimal: &str) -> Result<u64, String> {
        let value = decimal
            .parse::<num_bigint::BigInt>()
            .map_err(|error| format!("bignum literal: {error}"))?;
        self.make_integer_literal(value)
    }

    fn tuple_literal(&self, elements: &[u64]) -> Result<u64, String> {
        let terms = elements
            .iter()
            .map(|word| crate::native_hooks::from_raw(*word))
            .collect::<Vec<_>>();
        let mut heap = self.literal_heap.borrow_mut();
        TermBuilder::new(&mut **heap)
            .tuple(&terms)
            .map(raw_word)
            .map_err(|error| format!("tuple literal: {error:?}"))
    }

    fn sort_map_keys(&self, keys: &[u64]) -> Result<Vec<usize>, String> {
        let terms = keys
            .iter()
            .map(|word| crate::native_hooks::from_raw(*word))
            .collect::<Vec<_>>();
        let mut order = (0..terms.len()).collect::<Vec<_>>();
        order.sort_by(|&a, &b| arinsal_maps::flatmap_key_cmp(terms[a], terms[b]));
        Ok(order)
    }

    fn map_key_hash(&self, beam: &BeamFile, key: arinsal_beamasm::module::ArgVal) -> u64 {
        match key {
            arinsal_beamasm::module::ArgVal::Immediate(word) => {
                arinsal_term::internal_hash(crate::native_hooks::from_raw(word))
            }
            arinsal_beamasm::module::ArgVal::Literal(index) => self
                .literal(beam, index)
                .map(|word| arinsal_term::internal_hash(crate::native_hooks::from_raw(word)))
                .unwrap_or(0),
            _ => 0,
        }
    }

    fn atom(&self, _beam: &BeamFile, index: u32) -> Result<u64, String> {
        // The atoms of the transformed code are global atom indexes.
        let atom = arinsal_term::Atom(index);
        global_atoms()
            .text(atom)
            .ok_or_else(|| format!("atom index {index} is out of range"))?;
        Ok(raw_word(Term::atom(atom)))
    }

    fn add_literal(&self, index: u32, word: u64) -> Result<(), String> {
        let at = (index as usize)
            .checked_sub(self.literals.len())
            .ok_or_else(|| format!("added literal {index} overlaps those of the file"))?;
        let mut added = self.added_literals.borrow_mut();
        if added.len() <= at {
            added.resize(at + 1, None);
        }
        added[at] = Some(word);
        Ok(())
    }

    fn literal(&self, _beam: &BeamFile, index: i64) -> Result<u64, String> {
        if index < 0 {
            return self
                .dynamic_integer_literals
                .borrow()
                .get((!index) as usize)
                .copied()
                .ok_or_else(|| format!("dynamic literal index {index} is out of range"));
        }
        let index = index as usize;
        if let Some(word) = self.literals.get(index) {
            return Ok(*word);
        }
        let at = index.wrapping_sub(self.literals.len());
        self.added_literals
            .borrow()
            .get(at)
            .copied()
            .flatten()
            .ok_or_else(|| format!("literal index {index} is out of range"))
    }

    fn literal_count(&self, _beam: &BeamFile) -> usize {
        self.literals.len() + self.added_literals.borrow().len()
    }

    fn dynamic_literal_count(&self) -> usize {
        self.dynamic_integer_literals.borrow().len()
    }

    fn zero_capture_fun(&self, _beam: &BeamFile, lambda: u32) -> Result<u64, String> {
        self.zero_capture_funs
            .get(&lambda)
            .copied()
            .ok_or_else(|| format!("lambda {lambda} has no fun without free variables"))
    }

    fn import(&self, beam: &BeamFile, index: u32) -> Result<u32, String> {
        let import = beam
            .imports
            .get(index as usize)
            .ok_or_else(|| format!("import index {index} is out of range"))?;
        beam.atom(import.module_atom)
            .ok_or_else(|| format!("import module atom {} is missing", import.module_atom))?;
        beam.atom(import.function_atom)
            .ok_or_else(|| format!("import function atom {} is missing", import.function_atom))?;
        // Preserve the BEAM import slot; OTP patches this slot after export publication
        // in `jit/asm_load.c:532-547` (OTP-29.1.1).
        Ok(index)
    }

    fn lambda_fun_entry(&self, _beam: &BeamFile, index: u32) -> Result<(usize, u8), String> {
        self.lambda_entries
            .get(&index)
            .map(|entry| (Arc::as_ptr(entry) as usize, entry.arity))
            .ok_or_else(|| format!("lambda {index} has no loaded fun entry"))
    }

    fn raise_class_helper(&self) -> usize {
        crate::beam_common::erts_sanitize_freason as *const () as usize
    }

    fn raw_raise_helper(&self) -> usize {
        crate::exceptions::raw_raise as *const () as usize
    }

    fn sys_perf_counter(&self) -> usize {
        arinsal_sched::sys_time::erts_sys_perf_counter as *const () as usize
    }

    fn erts_this_node(&self) -> usize {
        arinsal_term::erts_this_node_addr()
    }

    fn build_stacktrace_helper(&self) -> Option<arinsal_beamasm::catch::BuildStacktraceHook> {
        Some(crate::exceptions::build_stacktrace)
    }

    fn process_dictionary_get_helper(&self) -> usize {
        crate::natives::erl_process_dict::erts_pd_hash_get as *const () as usize
    }

    fn publish_lambda_target(
        &self,
        _beam: &BeamFile,
        index: u32,
        target: usize,
    ) -> Result<(), String> {
        let _entry = self
            .lambda_entries
            .get(&index)
            .ok_or_else(|| format!("lambda {index} has no loaded fun entry"))?;
        // Port of erts/emulator/beam/erl_fun.c:48-53 (erts_set_fun_code), OTP-29.1.1.
        self.lambda_targets.borrow_mut().insert(index, target);
        Ok(())
    }

    fn export_trampoline(&self) -> usize {
        self.export_trampoline
    }

    fn light_bif_fragment(&self) -> usize {
        self.light_bif_fragment
    }
    fn light_bif_helper_fragment(&self) -> usize {
        self.light_bif_helper_fragment
    }
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:612-624 (emit_send: the BIF pointer
    // of `send/2` passed in ARG8), OTP-29.1.1.
    fn send_bif_func(&self) -> usize {
        let send = crate::raw::jit_ffi::export_entry(self.send_export);
        crate::bif_table::function(send.bif_number())
    }
    fn breakpoint_fragment(&self) -> usize {
        self.breakpoint_fragment
    }
    fn line_breakpoint_fragment(&self) -> usize {
        self.line_breakpoint_fragment
    }
    fn yield_fragments(&self) -> arinsal_beamasm::yield_frag::YieldEntries {
        yield_fragments()
            .expect("VM yield fragments are initialized")
            .entries()
    }

    fn raise_fragments(&self) -> (usize, usize, usize) {
        let fragments = raise_fragments().expect("VM raise fragments are initialized");
        (
            fragments.raise_shared(),
            fragments.raise_exception_shared(),
            fragments.func_info_shared(),
        )
    }
    fn map_error_fragments(&self) -> Option<(usize, usize, usize)> {
        raise_fragments().map(|fragments| {
            (
                fragments.map_get_badmap(),
                fragments.map_get_badkey(),
                fragments.map_size_error(),
            )
        })
    }
    fn send_export_entry(&self) -> usize {
        self.send_export
    }

    fn bif_fragments(&self) -> arinsal_beamasm::raise_frag::BifFragments {
        raise_fragments()
            .expect("VM raise fragments are initialized")
            .bif_fragments()
    }
    fn compare_shared(&self) -> CompareShared {
        let mut shared = fragments().map_or(CompareShared::default(), |fragments| CompareShared {
            eq_exact: fragments.bif_is_eq_exact_shared(),
            ne_exact: fragments.bif_is_ne_exact_shared(),
            arith: fragments.arith_compare_shared(),
            element_guard: fragments.bif_element_guard_shared(),
            eq_exact_list: fragments.is_eq_exact_list_shared(),
            eq: 0,
        });
        // The general path of `=:=` / `=/=` calls `eq` directly, with or without fragments.
        shared.eq = crate::utils::eq as *const () as usize;
        shared
    }
    fn call_bif_shared_fragment(&self) -> usize {
        fragments().map_or(0, DispatchFragments::call_bif_shared)
    }

    fn bif_mfa_function(&self, module: &str, function: &str, arity: u8) -> Result<u64, String> {
        call_bif_mfa_function(module, function, arity)
    }
    fn map_runtime(&self) -> arinsal_beamasm::map::MapRuntime {
        map_fragments()
            .map(arinsal_beamasm::map::MapFragments::runtime)
            .unwrap_or_default()
    }
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:110-151 (i_bif*: `mov ARG, bif->f`) and
    // jit/asm_load.c:532-547 (`stp->bif_imports[i]->f`), OTP-29.1.1: the BIF function is bound
    // when the call site is emitted, never looked up by name per call. An import is a plain BIF
    // when `bif_table` has its body.
    fn import_bif(&self, _beam: &BeamFile, index: u32) -> usize {
        self.bif_imports
            .get(index as usize)
            .copied()
            .filter(|&bif| crate::bif_table::is_body(bif))
            .unwrap_or(0)
    }
    fn string_table_base(&self, _beam: &BeamFile) -> usize {
        self.string_table_base
    }
    fn binary_literal(&self, bytes: &[u8]) -> Result<u64, String> {
        let mut heap = self.literal_heap.borrow_mut();
        TermBuilder::new(&mut **heap)
            .bitstring(bytes, bytes.len() * 8)
            .map(raw_word)
            .map_err(|error| format!("binary literal: {error:?}"))
    }
    fn exception_resolver(&self) -> arinsal_beamasm::catch::ExceptionResolver {
        crate::beam_common::handle_error
    }
    fn fun_resolver(&self) -> arinsal_beamasm::fun::FunResolver {
        crate::native_helpers::arinsal_beamasm_fun_resolver
    }
    fn add_stacktrace_helper(&self) -> arinsal_beamasm::catch::AddStacktraceHook {
        crate::beam_common::add_stacktrace
    }
    fn big_to_float_helper(&self) -> arinsal_beamasm::float::BigToFloat {
        crate::big::big_to_double
    }
    fn receive_hooks(&self) -> arinsal_beamasm::receive::ReceiveHooks {
        arinsal_beamasm::receive::ReceiveHooks {
            recv_marker_reserve: crate::receive::erts_msgq_recv_marker_insert,
            recv_marker_bind: crate::receive::erts_msgq_recv_marker_bind,
            recv_marker_clear: crate::receive::erts_msgq_recv_marker_clear,
            recv_marker_use: crate::receive::erts_msgq_recv_marker_set_save,
            loop_rec_shared: receive_fragments().map_or(
                0,
                arinsal_beamasm::receive_frag::ReceiveFragments::loop_rec_shared,
            ),
            remove_message: crate::beam_jit_common::beam_jit_remove_message,
            set_save_next: crate::receive::erts_msgq_set_save_next,
            wait_unlocked_shared: receive_fragments().map_or(
                0,
                arinsal_beamasm::receive_frag::ReceiveFragments::wait_unlocked_shared,
            ),
            wait_locked_shared: receive_fragments().map_or(
                0,
                arinsal_beamasm::receive_frag::ReceiveFragments::wait_locked_shared,
            ),
            take_receive_lock: crate::beam_jit_common::beam_jit_take_receive_lock,
            wait_timeout: crate::beam_jit_common::beam_jit_wait_timeout,
            timeout_locked: crate::beam_jit_common::beam_jit_timeout_locked,
            timeout: crate::beam_jit_common::beam_jit_timeout,
        }
    }
    fn apply_runtime(&self) -> arinsal_beamasm::misc::ApplyRuntime {
        let fragments = fragments();
        arinsal_beamasm::misc::ApplyRuntime {
            apply_fun_shared: fragments.map_or(0, DispatchFragments::apply_fun_shared),
            fun_resolver: crate::native_helpers::arinsal_beamasm_fun_resolver,
        }
    }
}

/// Compile a module and retain both its executable mapping and embedded literals.
// Port of erts/emulator/beam/beam_load.c:125-230 and jit/asm_load.c:947-1155, OTP-29.1.1.
pub(crate) fn compile(
    beam: &arinsal_beam::BeamFile,
    module: &mut arinsal_loader::Module,
    _md5: Option<[u8; 16]>,
    line_breakpoints: bool,
    _code_ix: &crate::code_ix::CodeIndexes,
    failure: &mut Option<arinsal_beamjit::CompileError>,
) -> Option<Arc<CompiledVersion>> {
    if lifetime_trace_enabled() {
        eprintln!(
            "[beamasm-lifetime] compile module={} module_ptr={:p}",
            module.name, module
        );
    }
    let fragments = fragments()?;
    arinsal_loader::file_atoms(beam).ok()?;
    let bif_imports = bif_imports(module);
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:612-624 (emit_send: the `send/2`
    // export is the one `send` calls), OTP-29.1.1.
    let send_export = Arc::as_ptr(crate::export::active_export_entry((
        arinsal_term::atoms::ERLANG,
        arinsal_term::atoms::SEND,
        2,
    ))?) as usize;
    // Literals no loaded instruction uses; a literal heap so literal checks see them as such.
    let mut literal_heap = Box::new(VecHeap::new_literal());
    let env = VmModuleEnv::new(
        beam,
        module,
        &mut literal_heap,
        bif_imports,
        send_export,
        fragments,
    )
    .ok()?;
    let trace = crate::calls::trace_boot_enabled();
    if trace {
        eprintln!("arinsal boot: beamasm compiling {}", beam.module);
    }
    let compiled = match compile_parsed_module_with_options(beam, &env, line_breakpoints) {
        Ok(compiled) => compiled,
        Err(error) => {
            *failure = Some(error);
            return None;
        }
    };
    // Port of erts/emulator/beam/jit/asm_load.c:1177-1260 (beam_load_finalize_code): the
    // function table and the exports of a module that was not decoded come from what the
    // emitter found.
    if module.awaits_native_functions() {
        let found = compiled
            .functions
            .iter()
            .map(|function| arinsal_loader::NativeFunction {
                atom: arinsal_term::Atom(function.atom),
                arity: function.arity,
                entry_label: function.entry_label,
                nif_stub: function.nif_stub,
            })
            .collect::<Vec<_>>();
        if let Err(error) = module.finish_native(beam, &found) {
            eprintln!(
                "arinsal boot: beamasm finish failed for {}: {error:?}",
                beam.module
            );
            return None;
        }
    }
    let module = &*module;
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
    // Fun entries whose dispatch this version may publish; purging the version resets them.
    let lambda_entries = env.lambda_entries.values().cloned().collect::<Vec<_>>();
    let lambda_targets = env
        .lambda_targets
        .borrow()
        .iter()
        .filter_map(|(index, target)| {
            env.lambda_entries
                .get(index)
                .cloned()
                .map(|entry| (entry, *target))
        })
        .collect();
    drop(env);
    MODULES.fetch_add(1, Ordering::Relaxed);
    NATIVE.fetch_add(runtime_functions.len() as u64, Ordering::Relaxed);
    let mut function_starts = compiled
        .functions
        .iter()
        .filter_map(|function| compiled.native.entries.get(&function.label))
        .map(|entry| *entry as usize + arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES)
        .collect::<Vec<_>>();
    function_starts.sort_unstable();
    let code_start = compiled.native.memory.as_ptr() as usize;
    let Some(code_end) = compiled
        .native
        .memory
        .blocks()
        .iter()
        .filter_map(|block| block.offset.checked_add(block.size))
        .chain([compiled.native.memory.used()])
        .max()
        .and_then(|end| code_start.checked_add(end))
    else {
        if lifetime_trace_enabled() {
            eprintln!(
                "[beamasm-lifetime] CodeMemory drop module={} range={:#x}..unknown reason=invalid code block",
                compiled.name, code_start
            );
        }
        return None;
    };
    if lifetime_trace_enabled() {
        eprintln!(
            "[beamasm-lifetime] CodeMemory alloc module={} range={:#x}..{:#x}",
            compiled.name, code_start, code_end
        );
    }
    let export_addresses = runtime_functions
        .iter()
        .filter_map(|function| {
            // Port of erts/emulator/beam/jit/asm_load.c:1177-1195 (exports: beamasm_get_code of
            // each export label), OTP-29.1.1. A BIF export is no exception: its body is
            // `call_bif_mfa` (ops.tab is_mfa_bif).
            let name = arinsal_term::Atom(function.atom);
            module.export_slot_atom(name, u32::from(function.arity))?;
            let entry = compiled.native.entries.get(&function.label)?;
            Some((
                (module.name_atom, name, u32::from(function.arity)),
                *entry as usize + arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES,
            ))
        })
        .collect::<Vec<_>>();
    let module_text = global_atoms().text(module.name_atom)?;
    let mut native_functions = Vec::with_capacity(compiled.functions.len());
    let mut line_entries = compiled
        .native
        .line_table
        .iter()
        .map(|entry| (code_start + entry.offset, entry))
        .collect::<Vec<_>>();
    line_entries.sort_by_key(|(address, _)| *address);
    // `BeamCodeLineTab` keeps packed file/line values in `loc_tab` and one shared filename
    // table; each function points at its window in the module-wide PC table.
    let mut file_indices = HashMap::new();
    let mut file_names = Vec::new();
    let location_table: Arc<[crate::NativeLine]> = line_entries
        .iter()
        .map(|&(address, entry)| {
            let file_identity = Arc::as_ptr(&entry.file) as *const () as usize;
            let file_index = *file_indices.entry(file_identity).or_insert_with(|| {
                let index = file_names.len();
                file_names.push(crate::NativeFile {
                    name: Arc::clone(&entry.file),
                    file_term: module.line_file_terms.get(&*entry.file).copied(),
                });
                index
            });
            // Port of beam_code.h:31-39 (`MAKE_LOCATION`): file indices must fit in eight
            // bits with 255 reserved, and line numbers in the lower 24 bits.
            let location = if file_index < 255 && u64::from(entry.line) < (1 << 24) - 1 {
                ((file_index as u32) << 24) | entry.line
            } else {
                0
            };
            crate::NativeLine { address, location }
        })
        .collect();
    let file_names: Arc<[crate::NativeFile]> = file_names.into();
    let location_addresses: Arc<[usize]> = location_table
        .iter()
        .map(|entry| entry.address)
        .chain(std::iter::once(code_end))
        .collect();
    for function in &compiled.functions {
        let Some(start) =
            compiled.native.entries.get(&function.label).map(|entry| {
                *entry as usize + arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES
            })
        else {
            if lifetime_trace_enabled() {
                eprintln!(
                    "[beamasm-lifetime] CodeMemory drop module={} range={:#x}..{:#x} reason=missing entry {}:{}",
                    compiled.name, code_start, code_end, function.name, function.arity
                );
            }
            return None;
        };
        let end = function_starts
            .get(function_starts.partition_point(|entry| *entry <= start))
            .copied()
            .unwrap_or(code_end);
        native_functions.push(crate::NativeFunction {
            fragment: false,
            start,
            end,
            module: module_text,
            module_atom: module.name_atom,
            function: global_atoms().text(arinsal_term::Atom(function.atom))?,
            function_atom: arinsal_term::Atom(function.atom),
            arity: function.arity,
            line: None,
            file: None,
            // A `line` instruction before the function's `func_info` still names its first
            // instructions, so the nearest preceding entry belongs to the function.
            line_table: {
                let before = location_table.partition_point(|entry| entry.address <= start);
                let first = before.saturating_sub(1);
                let last = location_table
                    .partition_point(|entry| entry.address < end)
                    .max(first);
                crate::NativeLines::window(
                    &location_table,
                    &location_addresses,
                    &file_names,
                    first,
                    last,
                )
            },
            file_term: None,
        });
    }
    // BeamCodeHeader.functions is ordered by code address for erts_lookup_function_info.
    native_functions.sort_unstable_by_key(|function| function.start);
    let native_functions: crate::native_bridge::FunctionTable = Arc::from(native_functions);
    if lifetime_trace_enabled() {
        eprintln!(
            "[beamasm-lifetime] compiled module={} range={:#x}..{:#x} native={}",
            compiled.name,
            code_start,
            code_end,
            native_functions.len()
        );
    }
    let by_label = compiled
        .functions
        .iter()
        .map(|function| (function.label, function))
        .collect::<HashMap<_, _>>();
    let trace_breakpoints = compiled
        .native
        .trace_breakpoints
        .iter()
        .filter_map(|(&label, &(offset, branch))| {
            let function = by_label.get(&label)?;
            let atom = arinsal_term::Atom(function.atom);
            Some(((atom, function.arity), offset, branch))
        })
        .collect();
    let version = Arc::new(CompiledVersion {
        module: compiled.name.clone(),
        import_patches: compiled.native.import_patches.clone(),
        on_load: compiled
            .on_load
            .and_then(|index| compiled.functions.get(index))
            .map(|function| (function.name.to_owned(), function.arity)),
        installed: AtomicBool::new(false),
        memory: std::sync::Mutex::new(compiled.native.memory),
        trace_breakpoints,
        line_breakpoints: compiled.native.line_breakpoints.clone(),
        line_breakpoint_returns: compiled
            .native
            .line_breakpoint_returns
            .iter()
            .map(|(resume, site)| (code_start + resume, code_start + site))
            .collect(),
        literal_heap: std::sync::Mutex::new(Some(Arc::from(literal_heap))),
        _module_literals: module.literal_area(),
        _coverage: module.coverage.clone(),
        native_functions,
        export_addresses,
        code_start,
        code_end,
        catches: compiled
            .native
            .catches
            .iter()
            .map(|site| (site.patch, site.handler as usize))
            .collect(),
        catch_head: std::sync::atomic::AtomicU32::new(crate::beam_catches::BEAM_CATCHES_NIL),
        lambda_entries,
        lambda_targets,
    });
    Some(version)
}

fn raw_word(term: Term) -> u64 {
    term.tagged_word()
}

/// Installs the arm trace-return hook in `extra_tmp[0]` (former `tmp_mem[5]`): arm's `return_trace`,
/// `i_return_to_trace` and `i_call_trace_return` stubs call it (erts calls
/// `beam_jit_return_to_trace` and friends by address instead).
pub(crate) fn set_trace_return_hook(registers: &mut arinsal_beamasm::SchedulerRegisters) {
    registers.extra_tmp[0] =
        crate::native_helpers::arinsal_beamasm_native_trace_return as *const () as usize as u64;
}

pub(crate) fn count_native_call() {
    // Debug statistics only: a counter shared by every scheduler thread is a contended
    // cache line on the scheduling path.
    if crate::debug_env::beamasm_stats() {
        NATIVE_CALLS.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn count_native_yield() {
    // Debug statistics only: a counter shared by every scheduler thread is a contended
    // cache line on the scheduling path.
    if crate::debug_env::beamasm_stats() {
        NATIVE_YIELDS.fetch_add(1, Ordering::Relaxed);
    }
}
/// Marks the next `CallUnported` as the scheduler redoing a parked call, not a native exit.
pub(crate) fn note_call_retry() {
    if crate::debug_env::beamasm_stats() {
        CALL_RETRY.with(|flag| flag.set(true));
    }
}

thread_local! {
    static CALL_RETRY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Counts a `CallUnported` exit and attributes it to its target (sentinel kind or export MFA).
pub(crate) fn count_call_unported(
    target_pc: usize,
    trapped: Option<(arinsal_term::Atom, arinsal_term::Atom, usize)>,
    x0: Term,
) {
    // Debug statistics only: a counter shared by every scheduler thread is a contended
    // cache line on the scheduling path.
    if !crate::debug_env::beamasm_stats() {
        return;
    }
    // A redone call after a schedule-in is not a native exit: erts resumes it at `c_p->i`.
    let retry = CALL_RETRY.with(|flag| flag.replace(false));
    if !retry {
        CALL_UNPORTED.fetch_add(1, Ordering::Relaxed);
    }
    use arinsal_beamasm::dispatch as d;
    let atoms = arinsal_term::global_atoms();
    let name = match target_pc {
        d::RETURN_TO_DISPATCH_IDENTITY => "return_to_dispatch".to_owned(),
        pc if d::decode_line_breakpoint_identity(pc).is_some() => "line_breakpoint".to_owned(),
        pc if pc == crate::bif_traps::bif_export_trap_pc() => match trapped {
            Some((m, f, a)) => format!(
                "bif_export_trap {}:{}/{a}",
                atoms.text(m).unwrap_or("?"),
                atoms.text(f).unwrap_or("?")
            ),
            None => "bif_export_trap ?".to_owned(),
        },
        pc => match export_dispatch(pc) {
            Some(export) => {
                let module = atoms.text(export.module()).unwrap_or("?");
                let function = atoms.text(export.function()).unwrap_or("?");
                let class = crate::natives::bif_classification(export.bif_number())
                    .map_or(arinsal_loader::ImportClass::Remote, |entry| entry.0);
                let light = crate::bif_table::is_light_bif(export.bif_number());
                format!(
                    "export {module}:{function}/{} class={class:?} light={light}{}",
                    export.arity(),
                    x0.as_atom()
                        .and_then(|atom| atoms.text(atom))
                        .filter(|_| export.arity() > 0)
                        .map(|text| format!(" x0={text}"))
                        .unwrap_or_default()
                )
            }
            None => format!("unknown {pc:#x}"),
        },
    };
    let name = if retry {
        format!("(retry) {name}")
    } else {
        name
    };
    let mut table = CALL_UNPORTED_TARGETS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *table.entry(name).or_insert(0) += 1;
}

pub(crate) fn print_stats() {
    if !crate::debug_env::beamasm_stats() || PRINTED.swap(true, Ordering::Relaxed) {
        return;
    }
    eprintln!(
        "ARINSAL_BEAMASM_STATS modules={} native_functions={} native_calls={} native_yields={} call_unported={}",
        MODULES.load(Ordering::Relaxed),
        NATIVE.load(Ordering::Relaxed),
        NATIVE_CALLS.load(Ordering::Relaxed),
        NATIVE_YIELDS.load(Ordering::Relaxed),
        CALL_UNPORTED.load(Ordering::Relaxed)
    );
    let table = CALL_UNPORTED_TARGETS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut rows: Vec<_> = table.iter().collect();
    rows.sort_by(|a, b| b.1.cmp(a.1));
    for (name, count) in rows {
        eprintln!("ARINSAL_BEAMASM_STATS call_unported {count} {name}");
    }
}
