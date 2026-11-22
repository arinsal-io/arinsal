//! Process-wide BeamAsm dispatch fragments.

use arinsal_a64::{
    buf::{BufferError, CodeBuffer},
    enc::{Cond, Gpr, Shift, Shifted, VecReg},
    exec::{CodeMemory, ExecError},
};

use crate::common::beam_asm_h::{BREAKPOINT_FLAG_OFFSET, ERTS_ASM_BP_FLAG_BP_NIF_CALL_NIF_EARLY};
use crate::common::process;
use crate::{Update, emit_enter_runtime, emit_leave_runtime, rt::arinsal_enter_native_return};

const RUNTIME_UPDATE: Update = Update::HEAP_ALLOC
    .union(Update::STACK)
    .union(Update::REDUCTIONS)
    .union(Update::X_REGS);
/// Port of erts/emulator/beam/erl_vm.h, OTP-29.1.1: maximum arity of a BIF written in C.
const MAX_BIF_ARITY: usize = 4;
pub(crate) const TRAP_REASON: u16 = 1 << 10;

/// Executable fragments shared by every compiled module in one VM process.
pub struct DispatchFragments {
    memory: CodeMemory,
    export_offset: usize,
    light_bif_offset: usize,
    light_bif_helper_offset: usize,
    /// Helper-ABI fragment for call breakpoints. `call_light_bif_shared` is not its entry:
    /// erts calls `erts_generic_breakpoint` from the trampoline itself.
    breakpoint_offset: usize,
    line_breakpoint_offset: usize,
    line_breakpoint_cleanup_offset: usize,
    /// The beam_run_process stub (erl_process.c:12616): start and end addresses, when built.
    run_process_offsets: Option<(usize, usize)>,
    save_calls_export_offset: usize,
    apply_fun_offset: usize,
    unloaded_fun_offset: usize,
    save_calls_fun_offset: usize,
    bif_is_eq_exact_offset: usize,
    bif_is_ne_exact_offset: usize,
    eq_exact_list_offset: usize,
    arith_compare_offset: usize,
    bif_element_guard_offset: usize,
    call_nif_early_offset: usize,
    call_nif_shared_offset: usize,
    dispatch_nif_offset: usize,
    call_nif_yield_helper_offset: usize,
    call_bif_shared_offset: usize,
    dispatch_bif_offset: usize,
    bif_export_trap_offset: usize,
}

/// C functions called by the comparison fragments (`eq`, `erts_cmp_atoms`, `erts_cmp_compound`).
#[derive(Clone, Copy, Debug, Default)]
pub struct CompareHelpers {
    /// `eq(Eterm, Eterm) -> int`. Non-zero means equal.
    pub eq: usize,
    /// `erts_cmp_atoms(Eterm, Eterm) -> int`.
    pub cmp_atoms: usize,
    /// `erts_cmp_compound(Eterm, Eterm, int, int) -> Sint`.
    pub cmp_compound: usize,
}

/// Runtime helpers used by the shared native line-breakpoint fragment.
#[derive(Clone, Copy, Debug, Default)]
pub struct LineBreakpointHelpers {
    /// The process-wide `garbage_collect` fragment (`YieldFragments::garbage_collect`), called
    /// when the live X registers do not fit on the stack.
    pub garbage_collect: usize,
    /// Resolves the current source location and returns `erts_internal:breakpoint/4`.
    pub prepare_call: usize,
    /// Restores the live X register prefix from the Erlang stack.
    pub cleanup: usize,
}

/// Runtime callbacks used by the shared export and instrumentation fragments.
#[derive(Clone, Copy, Debug, Default)]
pub struct DispatchRuntimeHelpers {
    /// Shared export-entry trampoline helper.
    pub export: usize,
    /// Shared light-BIF helper.
    pub light_bif: usize,
    /// Collection helper run when a light BIF's result leaves a collection desired
    /// (`erts_gc_after_bif_call_lhf`). Zero disables the inline GC-desired test.
    pub light_bif_gc: usize,
    /// Shared exception resolver.
    pub exception_resolver: usize,
    /// Process-saving-calls export helper.
    pub save_calls_export: usize,
    /// Unloaded-fun resolver.
    pub unloaded_fun: usize,
    /// Process-saving-calls fun helper.
    pub save_calls_fun: usize,
    /// Comparison-BIF helpers.
    pub compare: CompareHelpers,
    /// Native line-breakpoint helpers.
    pub line_breakpoint: LineBreakpointHelpers,
    /// `apply()` of the run-process stub (`beam_common.c apply`, `op_i_apply_only`). Zero builds
    /// no stub.
    pub apply: usize,
    /// `call_error_handler` of the export trampoline: `(c_p, Export.info) -> Export*` of
    /// `error_handler:undefined_function/3` with X0..X2 set up, or zero. Zero builds none.
    pub call_error_handler: usize,
    /// `beam_jit_call_nif(c_p, I, reg, fp, NifMod) -> Eterm`, called by `call_nif_shared`.
    pub beam_jit_call_nif: usize,
    /// `beam_jit_call_bif(c_p, reg, I, func, arity) -> Eterm`, called by `call_bif_shared`.
    pub beam_jit_call_bif: usize,
    /// `erts_call_nif_early(c_p, ci) -> ErtsCodePtr`, called by `call_nif_early`.
    pub erts_call_nif_early: usize,
    /// Entry of `context_switch_simplified` (`YieldFragments::context_switch`).
    pub context_switch: usize,
    /// Entry of `do_schedule` (`YieldFragments::do_schedule`).
    pub do_schedule: usize,
    /// Address of `the_active_code_index`, reloaded by `emit_leave_runtime<eCodeIndex>`.
    pub the_active_code_index: usize,
    /// `erts_generic_breakpoint(c_p, ci, reg)`, called by `generic_bp_local`.
    pub erts_generic_breakpoint: usize,
    /// erts `call_error_handler(c_p, mfa, reg, func)`, called by `debug_bp`.
    pub debug_bp_error_handler: usize,
    /// Entry of `raise_exception_shared` (`RaiseFragments::raise_exception_shared`).
    pub raise_exception_shared: usize,
}

/// Top byte of the identity a native line-breakpoint site sends through the light-BIF
/// fragment; bits 32..48 hold the live X register count and bits 0..32 the source line.
const LINE_BREAKPOINT_TAG: usize = 0xF8 << 56;

/// Identity of an enabled `i_line_breakpoint_trampoline` hit at `line` with `live` X registers.
pub const fn line_breakpoint_identity(line: u32, live: u16) -> usize {
    LINE_BREAKPOINT_TAG | (live as usize) << 32 | line as usize
}

/// Decodes a legacy executor line-breakpoint identity into `(line, live)`.
pub const fn decode_line_breakpoint_identity(identity: usize) -> Option<(u32, u16)> {
    if identity >> 56 != 0xF8 {
        return None;
    }
    Some((identity as u32, (identity >> 32) as u16))
}

/// `target_pc` of the exit a traced native return takes so the executor can emit its
/// `return_to` event; `resume_pc` is the caller continuation.
pub const RETURN_TO_DISPATCH_IDENTITY: usize = usize::MAX - 0xF6;
impl DispatchFragments {
    /// Emits the export and light-BIF runtime fragments once for the VM.
    /// `save_calls_helper(c_p, export)` records a remote call of a process saving calls and
    /// returns the export's address in the active code index.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:164-210 and
    // erts/emulator/beam/jit/arm/instr_bif.cpp:378-471, OTP-29.1.1.
    pub fn new(
        export_helper: usize,
        light_bif_helper: usize,
        exception_resolver: usize,
        save_calls_helper: usize,
    ) -> Result<Self, ExecError> {
        Self::with_fun_helpers(
            export_helper,
            light_bif_helper,
            exception_resolver,
            save_calls_helper,
            0,
            0,
        )
    }

    /// As [`DispatchFragments::new`], plus the fun dispatch fragments: `unloaded_fun_helper`
    /// is the `call_fun` resolver (`beam_jit_handle_unloaded_fun`) and
    /// `save_calls_fun_helper(c_p, fun)` returns the fun's address in its node's active code
    /// index.
    pub fn with_fun_helpers(
        export_helper: usize,
        light_bif_helper: usize,
        exception_resolver: usize,
        save_calls_helper: usize,
        unloaded_fun_helper: usize,
        save_calls_fun_helper: usize,
    ) -> Result<Self, ExecError> {
        Self::with_compare(
            export_helper,
            light_bif_helper,
            exception_resolver,
            save_calls_helper,
            unloaded_fun_helper,
            save_calls_fun_helper,
            CompareHelpers::default(),
        )
    }

    /// As [`DispatchFragments::with_fun_helpers`], plus the comparison fragments.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:67-131 and
    // instr_common.cpp:2113-2176, OTP-29.1.1.
    pub fn with_compare(
        export_helper: usize,
        light_bif_helper: usize,
        exception_resolver: usize,
        save_calls_helper: usize,
        unloaded_fun_helper: usize,
        save_calls_fun_helper: usize,
        compare: CompareHelpers,
    ) -> Result<Self, ExecError> {
        Self::with_line_breakpoint_helpers(DispatchRuntimeHelpers {
            export: export_helper,
            light_bif: light_bif_helper,
            // Without a collection helper the GC-desired test never fires: a test header
            // publishes zero fragment and binary sizes.
            light_bif_gc: 0,
            exception_resolver,
            save_calls_export: save_calls_helper,
            unloaded_fun: unloaded_fun_helper,
            save_calls_fun: save_calls_fun_helper,
            compare,
            line_breakpoint: LineBreakpointHelpers::default(),
            apply: 0,
            call_error_handler: 0,
            beam_jit_call_nif: 0,
            beam_jit_call_bif: 0,
            erts_call_nif_early: 0,
            context_switch: 0,
            do_schedule: 0,
            the_active_code_index: 0,
            erts_generic_breakpoint: 0,
            debug_bp_error_handler: 0,
            raise_exception_shared: 0,
        })
    }

    /// As [`DispatchFragments::with_compare`], plus the line-breakpoint runtime helpers.
    pub fn with_line_breakpoint_helpers(
        helpers: DispatchRuntimeHelpers,
    ) -> Result<Self, ExecError> {
        let DispatchRuntimeHelpers {
            export: export_helper,
            light_bif: light_bif_helper,
            light_bif_gc: light_bif_gc_helper,
            exception_resolver,
            save_calls_export: save_calls_helper,
            unloaded_fun: unloaded_fun_helper,
            save_calls_fun: save_calls_fun_helper,
            compare,
            line_breakpoint: line_breakpoint_helpers,
            apply,
            call_error_handler,
            beam_jit_call_nif,
            beam_jit_call_bif,
            erts_call_nif_early,
            context_switch,
            do_schedule,
            the_active_code_index,
            erts_generic_breakpoint,
            debug_bp_error_handler,
            raise_exception_shared,
        } = helpers;
        let mut code = CodeBuffer::new();
        let export = code.new_label();
        let light_bif = code.new_label();
        let light_bif_without_pointer = code.new_label();
        let breakpoint = code.new_label();
        let line_breakpoint = code.new_label();
        let raise_exception = code.new_label();
        let run_process = code.new_label();
        let save_calls_export = code.new_label();
        let apply_fun = code.new_label();
        let unloaded_fun = code.new_label();
        let save_calls_fun = code.new_label();
        let bif_is_eq_exact = code.new_label();
        let bif_is_ne_exact = code.new_label();
        let eq_exact_list = code.new_label();
        let arith_compare = code.new_label();
        let bif_element_guard = code.new_label();
        let bif_export_trap = code.new_label();
        let nif = NifFragmentLabels {
            call_nif_early: code.new_label(),
            call_nif_shared: code.new_label(),
            dispatch_nif: code.new_label(),
            call_nif_yield_helper: code.new_label(),
            call_bif_shared: code.new_label(),
            dispatch_bif: code.new_label(),
        };
        code.bind(export)
            .map_err(|_error| ExecError::InvalidSize("dispatch fragment"))?;
        emit_export_fragment(
            &mut code,
            export_helper,
            call_error_handler,
            erts_generic_breakpoint,
            nif.call_bif_shared,
            raise_exception,
        )
        .map_err(|_| ExecError::InvalidSize("export trampoline"))?;
        code.bind(light_bif)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_call_light_bif_shared(
            &mut code,
            light_bif_helper,
            light_bif_gc_helper,
            exception_resolver,
            false,
        )
        .map_err(|_| ExecError::InvalidSize("light BIF fragment"))?;
        code.bind(light_bif_without_pointer)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_call_light_bif_shared(
            &mut code,
            light_bif_helper,
            light_bif_gc_helper,
            exception_resolver,
            true,
        )
        .map_err(|_| ExecError::InvalidSize("light BIF helper fragment"))?;
        // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:176-229
        // (emit_i_breakpoint_trampoline_shared), OTP-29.1.1: the trampoline only calls this
        // fragment; it passes (c_p, identity, site) and a trap return to the helper. That is the
        // helper ABI, not ARG3/ARG4 of call_light_bif_shared.
        code.bind(breakpoint)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_breakpoint_shared(
            &mut code,
            BreakpointRuntime {
                generic_breakpoint: erts_generic_breakpoint,
                call_error_handler: debug_bp_error_handler,
                raise_exception_shared,
            },
            nif.call_nif_early,
        )
        .map_err(|_| ExecError::InvalidSize("breakpoint fragment"))?;
        code.bind(line_breakpoint)
            .map_err(|_error| ExecError::InvalidSize("dispatch fragment"))?;
        let line_breakpoint_cleanup =
            emit_line_breakpoint_shared(&mut code, line_breakpoint_helpers)
                .map_err(|_| ExecError::InvalidSize("line-breakpoint fragment"))?;
        // Port of erts/emulator/beam/beam_emu.c:693-694 (beam_run_process = op_i_apply_only): the
        // start stub applies X0..X2 and branches to the resolved code, as a tail call.
        code.bind(run_process)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        if apply != 0 {
            emit_run_process_fragment(&mut code, apply, raise_exception)
                .map_err(|_| ExecError::InvalidSize("run-process fragment"))?;
        }
        code.bind(save_calls_export)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_save_calls_export_fragment(&mut code, save_calls_helper)
            .map_err(|_| ExecError::InvalidSize("save_calls export fragment"))?;
        code.bind(apply_fun)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_apply_fun_fragment(&mut code)
            .map_err(|_| ExecError::InvalidSize("apply/2 fragment"))?;
        code.bind(unloaded_fun)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_unloaded_fun_fragment(&mut code, unloaded_fun_helper, raise_exception)
            .map_err(|_| ExecError::InvalidSize("unloaded fun fragment"))?;
        code.bind(save_calls_fun)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_save_calls_fun_fragment(&mut code, save_calls_fun_helper)
            .map_err(|_| ExecError::InvalidSize("save_calls fun fragment"))?;
        emit_nif_fragments(
            &mut code,
            nif,
            BifNifRuntime {
                beam_jit_call_nif,
                beam_jit_call_bif,
                erts_call_nif_early,
                context_switch,
                do_schedule,
                the_active_code_index,
            },
            raise_exception,
        )
        .map_err(|_| ExecError::InvalidSize("call_nif fragments"))?;
        code.bind(raise_exception)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_raise_exception_fragment(&mut code, exception_resolver)
            .map_err(|_| ExecError::InvalidSize("raise exception fragment"))?;
        code.bind(bif_is_eq_exact)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_bif_is_eq_exact_shared(&mut code, compare.eq)
            .map_err(|_| ExecError::InvalidSize("bif_is_eq_exact fragment"))?;
        code.bind(bif_is_ne_exact)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_bif_is_ne_exact_shared(&mut code, compare.eq)
            .map_err(|_| ExecError::InvalidSize("bif_is_ne_exact fragment"))?;
        code.bind(eq_exact_list)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_is_eq_exact_list_shared(&mut code)
            .map_err(|_| ExecError::InvalidSize("is_eq_exact_list fragment"))?;
        code.bind(arith_compare)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_arith_compare_shared(&mut code, compare.cmp_atoms, compare.cmp_compound)
            .map_err(|_| ExecError::InvalidSize("arith_compare fragment"))?;
        code.bind(bif_element_guard)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_bif_element_guard_shared(&mut code)
            .map_err(|_| ExecError::InvalidSize("bif_element fragment"))?;
        code.bind(bif_export_trap)
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        emit_bif_export_trap(&mut code)
            .map_err(|_| ExecError::InvalidSize("bif_export_trap fragment"))?;
        let (words, labels) = code
            .finish_with_labels()
            .map_err(|_| ExecError::InvalidSize("dispatch fragment"))?;
        let bytes = words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<_>>();
        let mut memory = CodeMemory::new(bytes.len().max(4))?;
        let offset = memory.alloc(bytes.len().max(4))?;
        memory.write_bytes(offset, &bytes)?;
        // `ARINSAL_BEAMASM_DUMP`: the shared fragments' code image and entry offsets, so the
        // fragments a profile samples can be listed like a module's code.
        if let Some(directory) = crate::dump::dump_directory() {
            let directory = std::path::Path::new(directory);
            let entries = [
                ("export", export),
                ("call_light_bif", light_bif),
                ("call_light_bif_helper", light_bif_without_pointer),
                ("breakpoint", breakpoint),
                ("apply_fun", apply_fun),
                ("raise_exception", raise_exception),
                ("bif_is_eq_exact", bif_is_eq_exact),
                ("bif_is_ne_exact", bif_is_ne_exact),
                ("arith_compare", arith_compare),
                ("bif_element_guard", bif_element_guard),
            ];
            let map = entries
                .iter()
                .map(|(name, label)| format!("{name} {}\n", labels[label]))
                .collect::<String>();
            let _ = std::fs::create_dir_all(directory);
            let _ = std::fs::write(directory.join("fragments.bin"), &bytes);
            let _ = std::fs::write(
                directory.join("fragments.base"),
                format!("{:x}", memory.ptr_at(0) as usize),
            );
            let _ = std::fs::write(directory.join("fragments.map"), map);
        }
        Ok(Self {
            memory,
            export_offset: labels[&export],
            light_bif_offset: labels[&light_bif],
            light_bif_helper_offset: labels[&light_bif_without_pointer],
            breakpoint_offset: labels[&breakpoint],
            line_breakpoint_offset: labels[&line_breakpoint],
            line_breakpoint_cleanup_offset: labels[&line_breakpoint_cleanup],
            run_process_offsets: (apply != 0)
                .then(|| (labels[&run_process], labels[&save_calls_export])),
            save_calls_export_offset: labels[&save_calls_export],
            apply_fun_offset: labels[&apply_fun],
            unloaded_fun_offset: labels[&unloaded_fun],
            save_calls_fun_offset: labels[&save_calls_fun],
            bif_is_eq_exact_offset: labels[&bif_is_eq_exact],
            bif_is_ne_exact_offset: labels[&bif_is_ne_exact],
            eq_exact_list_offset: labels[&eq_exact_list],
            arith_compare_offset: labels[&arith_compare],
            bif_element_guard_offset: labels[&bif_element_guard],
            call_nif_early_offset: labels[&nif.call_nif_early],
            call_nif_shared_offset: labels[&nif.call_nif_shared],
            dispatch_nif_offset: labels[&nif.dispatch_nif],
            call_nif_yield_helper_offset: labels[&nif.call_nif_yield_helper],
            call_bif_shared_offset: labels[&nif.call_bif_shared],
            dispatch_bif_offset: labels[&nif.dispatch_bif],
            bif_export_trap_offset: labels[&bif_export_trap],
        })
    }

    /// `beam_bif_export_trap`: where `ERTS_BIF_PREP_TRAP` leaves `c_p->i`. Entered on
    /// schedule-in with the trapping call's CP on top of the stack.
    pub fn bif_export_trap(&self) -> usize {
        self.memory.ptr_at(self.bif_export_trap_offset) as usize
    }

    /// Shared export-entry trampoline address.
    pub fn export_trampoline(&self) -> usize {
        self.memory.ptr_at(self.export_offset) as usize
    }

    /// Entry of every export in `ERTS_SAVE_CALLS_CODE_IX` (`beam_save_calls_export`).
    pub fn save_calls_export(&self) -> usize {
        self.memory.ptr_at(self.save_calls_export_offset) as usize
    }

    /// Shared light-BIF fragment address.
    pub fn call_light_bif(&self) -> usize {
        self.memory.ptr_at(self.light_bif_offset) as usize
    }

    /// Shared light-BIF fragment for exports without a published BIF pointer: the helper
    /// dispatches them, so the call site passes no ARG8.
    pub fn call_light_bif_helper(&self) -> usize {
        self.memory.ptr_at(self.light_bif_helper_offset) as usize
    }

    /// Fragment the native call-breakpoint trampoline enters.
    ///
    /// The caller has already placed `c_p`, the breakpoint identity and the site in the
    /// argument registers. `call_light_bif_shared` does not read those.
    pub fn breakpoint(&self) -> usize {
        self.memory.ptr_at(self.breakpoint_offset) as usize
    }

    /// Entry of `call_nif_early`, branched to by the breakpoint trampoline of a function
    /// whose `ERTS_ASM_BP_FLAG_CALL_NIF_EARLY` is set.
    pub fn call_nif_early(&self) -> usize {
        self.memory.ptr_at(self.call_nif_early_offset) as usize
    }

    /// Entry of `call_nif_shared`: ARG3 points just past an `ErtsCodeInfo` laid out as an
    /// `ErtsNativeFunc`.
    pub fn call_nif_shared(&self) -> usize {
        self.memory.ptr_at(self.call_nif_shared_offset) as usize
    }

    /// Entry of `dispatch_nif`: `c_p->i` points into an `ErtsNativeFunc` trampoline.
    pub fn dispatch_nif(&self) -> usize {
        self.memory.ptr_at(self.dispatch_nif_offset) as usize
    }

    /// Entry of `call_bif_shared`: ARG2 = the BIF's MFA, ARG3 = I, ARG4 = the function.
    pub fn call_bif_shared(&self) -> usize {
        self.memory.ptr_at(self.call_bif_shared_offset) as usize
    }

    /// Entry of `dispatch_bif`: `c_p->i` points into an `ErtsNativeFunc` BIF trampoline.
    pub fn dispatch_bif(&self) -> usize {
        self.memory.ptr_at(self.dispatch_bif_offset) as usize
    }

    /// Entry of `call_nif_yield_helper`, jumped to by every `call_nif` sequence.
    pub fn call_nif_yield_helper(&self) -> usize {
        self.memory.ptr_at(self.call_nif_yield_helper_offset) as usize
    }

    /// Fragment entered by the patchable `i_line_breakpoint_trampoline` call.
    pub fn line_breakpoint(&self) -> usize {
        self.memory.ptr_at(self.line_breakpoint_offset) as usize
    }

    /// Return address of the shared breakpoint-handler call's cleanup continuation.
    pub fn line_breakpoint_cleanup(&self) -> usize {
        self.memory.ptr_at(self.line_breakpoint_cleanup_offset) as usize
    }

    /// The beam_run_process stub: `(start, end)` addresses, or `None` when it was not built.
    pub fn run_process(&self) -> Option<(usize, usize)> {
        self.run_process_offsets.map(|(start, end)| {
            (
                self.memory.ptr_at(start) as usize,
                self.memory.ptr_at(end) as usize,
            )
        })
    }

    /// `apply_fun_shared`: unpacks the `apply/2` argument list in X1 into the X registers.
    pub fn apply_fun_shared(&self) -> usize {
        self.memory.ptr_at(self.apply_fun_offset) as usize
    }

    /// Entry of every code index of a fun entry without loaded code (`beam_unloaded_fun`).
    pub fn unloaded_fun(&self) -> usize {
        self.memory.ptr_at(self.unloaded_fun_offset) as usize
    }

    /// Entry of every local fun in `ERTS_SAVE_CALLS_CODE_IX` (`beam_save_calls_fun`).
    pub fn save_calls_fun(&self) -> usize {
        self.memory.ptr_at(self.save_calls_fun_offset) as usize
    }

    /// `bif_is_eq_exact_shared`: terms in x0 and x1, `true` or `false` in x0.
    pub fn bif_is_eq_exact_shared(&self) -> usize {
        self.memory.ptr_at(self.bif_is_eq_exact_offset) as usize
    }

    /// `bif_is_ne_exact_shared`: terms in x0 and x1, `true` or `false` in x0.
    pub fn bif_is_ne_exact_shared(&self) -> usize {
        self.memory.ptr_at(self.bif_is_ne_exact_offset) as usize
    }

    /// `is_eq_exact_list_shared`: terms in x0 and x1, equality in the Z flag.
    pub fn is_eq_exact_list_shared(&self) -> usize {
        self.memory.ptr_at(self.eq_exact_list_offset) as usize
    }

    /// `bif_element_guard_shared`: position in x0, tuple in x1. The element is returned in x0,
    /// or `THE_NON_VALUE` with the arguments copied to x2 and x3 when `element/2` fails.
    pub fn bif_element_guard_shared(&self) -> usize {
        self.memory.ptr_at(self.bif_element_guard_offset) as usize
    }

    /// `arith_compare_shared`: terms in x0 and x1, the relation left in the flags.
    pub fn arith_compare_shared(&self) -> usize {
        self.memory.ptr_at(self.arith_compare_offset) as usize
    }
}

/// Highest number of `apply/2` arguments: erts bails at MAX_REG - 1, as the highest X
/// register is reserved for the loader.
const APPLY_MAX_ARGS: u16 = 1024 - 1;

// Registers of the comparison fragments, named after erts' ARG*/TMP* (arm/beam_asm.hpp).
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const TMP1: Gpr = Gpr::x(8);
const TMP2: Gpr = Gpr::x(9);
const TMP3: Gpr = Gpr::x(10);
const TMP4: Gpr = Gpr::x(11);
const TMP5: Gpr = Gpr::x(12);
/// `TAG_PRIMARY_IMMED1` / `_TAG_PRIMARY_MASK`.
const TAG_PRIMARY_IMMED1: u64 = 3;
/// `_TAG_IMMED2_MASK` and `_TAG_IMMED2_ATOM`.
const TAG_IMMED2_MASK: u64 = 0x3f;
const TAG_IMMED2_ATOM: u16 = 0x0b;
/// `HEADER_FLONUM` (`_make_header(1, _TAG_HEADER_FLOAT)`).
const HEADER_FLONUM: u64 = (1 << 6) | 0x18;
/// `am_false` / `am_true` (`make_atom(0)` / `make_atom(1)`).
const AM_FALSE: u64 = 0x0b;
const AM_TRUE: u64 = 0x4b;

// Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:67-99 (emit_bif_is_eq_exact_shared),
// OTP-29.1.1. ARG1 and ARG2 are the terms; the atom `true` or `false` is returned in ARG1.
fn emit_bif_is_eq_exact_shared(code: &mut CodeBuffer, eq: usize) -> Result<(), BufferError> {
    let succ = code.new_label();
    let fail = code.new_label();
    code.emit(|e| e.cmp_reg(ARG1, ARG2, Shift::Lsl, 0))?;
    code.b_cond(Cond::Eq, succ)?;
    emit_is_unequal_based_on_tags(code)?;
    code.b_cond(Cond::Eq, fail)?;
    emit_framed_call(code, eq, false)?;
    code.cbz(Gpr::w(0), fail)?;
    code.bind(succ)?;
    code.emit(|e| {
        e.mov_const(ARG1, AM_TRUE)?;
        e.ret(Gpr::x(30))
    })?;
    code.bind(fail)?;
    code.emit(|e| {
        e.mov_const(ARG1, AM_FALSE)?;
        e.ret(Gpr::x(30))
    })
}

// Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:101-131 (emit_bif_is_ne_exact_shared),
// OTP-29.1.1.
fn emit_bif_is_ne_exact_shared(code: &mut CodeBuffer, eq: usize) -> Result<(), BufferError> {
    let succ = code.new_label();
    let fail = code.new_label();
    code.emit(|e| e.cmp_reg(ARG1, ARG2, Shift::Lsl, 0))?;
    code.b_cond(Cond::Eq, fail)?;
    emit_is_unequal_based_on_tags(code)?;
    code.b_cond(Cond::Eq, succ)?;
    emit_framed_call(code, eq, false)?;
    code.cbnz(Gpr::w(0), fail)?;
    code.bind(succ)?;
    code.emit(|e| {
        e.mov_const(ARG1, AM_TRUE)?;
        e.ret(Gpr::x(30))
    })?;
    code.bind(fail)?;
    code.emit(|e| {
        e.mov_const(ARG1, AM_FALSE)?;
        e.ret(Gpr::x(30))
    })
}

// Port of erts/emulator/beam/jit/arm/instr_common.cpp:1672-1705
// (emit_is_eq_exact_list_shared), OTP-29.1.1. x0 and x1 hold the terms; the Z flag reports equality.
fn emit_is_eq_exact_list_shared(code: &mut CodeBuffer) -> Result<(), BufferError> {
    let loop_label = code.new_label();
    let mid = code.new_label();
    let done = code.new_label();
    let tmp1 = Gpr::x(8);
    let tmp2 = Gpr::x(9);

    code.b(mid)?;
    code.bind(loop_label)?;
    code.emit(|e| {
        e.and_imm(ARG1, ARG1, !3)?;
        e.and_imm(ARG2, ARG2, !3)?;
        e.ldp(tmp1, ARG1, ARG1, 0)?;
        e.ldp(tmp2, ARG2, ARG2, 0)?;
        e.cmp_reg(tmp1, tmp2, Shift::Lsl, 0)
    })?;
    code.b_cond(Cond::Ne, done)?;

    code.bind(mid)?;
    code.emit(|e| e.cmp_reg(ARG1, ARG2, Shift::Lsl, 0))?;
    code.b_cond(Cond::Eq, done)?;
    code.emit(|e| {
        e.orr_reg(
            tmp1,
            ARG1,
            Shifted {
                reg: ARG2,
                shift: Shift::Lsl,
                amount: 0,
            },
        )
    })?;
    // Both unequal tails must be conses to continue the list walk.
    code.tbz(tmp1, 1, loop_label)?;
    code.emit(|e| e.cmp_imm(tmp1, 0, false))?;
    code.bind(done)?;
    code.emit(|e| e.ret(Gpr::x(30)))
}

// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:698-711 (emit_is_unequal_based_on_tags),
// OTP-29.1.1. Z is set when the tags alone prove the terms differ.
fn emit_is_unequal_based_on_tags(code: &mut CodeBuffer) -> Result<(), BufferError> {
    let super_tmp = Gpr::x(14);
    code.emit(|e| {
        e.orr_reg(
            super_tmp,
            ARG1,
            Shifted {
                reg: ARG2,
                shift: Shift::Lsl,
                amount: 0,
            },
        )?;
        e.and_imm(super_tmp, super_tmp, TAG_PRIMARY_IMMED1)?;
        e.cmp_imm(super_tmp, TAG_PRIMARY_IMMED1 as u16, false)
    })
}

// Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp (emit_bif_element_helper and
// emit_bif_element_guard_shared), OTP-29.1.1. ARG1 is the 1-based position and ARG2 the tuple;
// the arguments are also copied to ARG3 and ARG4 so a body caller can raise `badarg` with them.
fn emit_bif_element_guard_shared(code: &mut CodeBuffer) -> Result<(), BufferError> {
    let fail = code.new_label();
    code.emit(|e| {
        e.mov_reg(Gpr::x(2), ARG1)?;
        e.mov_reg(Gpr::x(3), ARG2)
    })?;
    code.tbnz(ARG2, 0, fail)?;
    code.emit(|e| {
        e.sub_imm(TMP1, ARG2, 2, false)?;
        e.ldr_uoff(TMP2, TMP1, 0)?;
        e.tst_imm(TMP2, 0x3f)
    })?;
    code.b_cond(Cond::Ne, fail)?;
    code.emit(|e| {
        e.and_imm(TMP3, ARG1, 0xf)?;
        e.cmp_imm(TMP3, 0xf, false)?;
        e.ccmp_imm(ARG1, 0xf, 0b0100, Cond::Eq)
    })?;
    code.b_cond(Cond::Eq, fail)?;
    code.emit(|e| {
        e.asr_imm(TMP3, ARG1, 4)?;
        e.cmp_reg(TMP3, TMP2, Shift::Lsr, 6)
    })?;
    code.b_cond(Cond::Hi, fail)?;
    code.emit(|e| {
        e.ldr_regoff(ARG1, TMP1, TMP3, 3)?;
        e.ret(Gpr::x(30))
    })?;
    code.bind(fail)?;
    code.emit(|e| {
        e.mov_reg(ARG1, Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
}

// Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_arith_compare_shared),
// OTP-29.1.1. The relation is returned in the flags (the same codes `cmp` / `fcmpe` set).
fn emit_arith_compare_shared(
    code: &mut CodeBuffer,
    cmp_atoms: usize,
    cmp_compound: usize,
) -> Result<(), BufferError> {
    let atom_compare = code.new_label();
    let generic_compare = code.new_label();
    code.emit(|e| {
        e.orr_reg(
            TMP1,
            ARG1,
            Shifted {
                reg: ARG2,
                shift: Shift::Lsl,
                amount: 0,
            },
        )
    })?;
    // Not boxed: bit 0 of the primary tag is set (`emit_is_boxed`).
    code.tbnz(TMP1, 0, atom_compare)?;
    // `emit_ptr_val` is the identity when literals are not a distinct pointer tag, so the
    // header is at the tagged pointer minus `TAG_PRIMARY_BOXED`.
    code.emit(|e| {
        e.ldur(TMP3, ARG1, -2)?;
        e.ldur(TMP4, ARG2, -2)?;
        e.mov_const(TMP5, HEADER_FLONUM)?;
        e.cmp_reg(TMP3, TMP5, Shift::Lsl, 0)?;
        e.ccmp_reg(TMP4, TMP5, 0, Cond::Eq)
    })?;
    code.b_cond(Cond::Ne, generic_compare)?;
    code.emit(|e| {
        e.ldur_d(VecReg(0), ARG1, 6)?;
        e.ldur_d(VecReg(1), ARG2, 6)?;
        e.fcmpe(VecReg(0), VecReg(1))?;
        e.ret(Gpr::x(30))
    })?;

    code.bind(atom_compare)?;
    code.emit(|e| {
        e.and_imm(TMP1, ARG1, TAG_IMMED2_MASK)?;
        e.and_imm(TMP2, ARG2, TAG_IMMED2_MASK)?;
        e.sub_imm(TMP1, TMP1, TAG_IMMED2_ATOM, false)?;
        e.sub_imm(TMP2, TMP2, TAG_IMMED2_ATOM, false)?;
        e.orr_reg(
            TMP1,
            TMP1,
            Shifted {
                reg: TMP2,
                shift: Shift::Lsl,
                amount: 0,
            },
        )
    })?;
    code.cbnz(TMP1, generic_compare)?;
    emit_framed_call(code, cmp_atoms, false)?;
    code.emit(|e| {
        e.tst_reg(Gpr::w(0), Gpr::w(0), Shift::Lsl, 0)?;
        e.ret(Gpr::x(30))
    })?;

    code.bind(generic_compare)?;
    emit_framed_call(code, cmp_compound, true)?;
    code.emit(|e| {
        e.tst_reg(ARG1, ARG1, Shift::Lsl, 0)?;
        e.ret(Gpr::x(30))
    })
}

// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:437-445,459-536,539-601
// (emit_enter_runtime_frame / emit_enter_runtime<0> / emit_leave_runtime / emit_leave_runtime_frame),
// OTP-29.1.1. `zero_extra` loads the two trailing zeros of `erts_cmp_compound(X, Y, 0, 0)`.
fn emit_framed_call(
    code: &mut CodeBuffer,
    target: usize,
    zero_extra: bool,
) -> Result<(), BufferError> {
    code.emit(|e| {
        e.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -16)?;
        e.mov_reg(Gpr::x(29), Gpr::sp())
    })?;
    emit_enter_runtime(code, 6, Update::NONE)?;
    code.emit(|e| {
        if zero_extra {
            e.mov_reg(Gpr::x(2), Gpr::xzr())?;
            e.mov_reg(Gpr::x(3), Gpr::xzr())?;
        }
        e.mov_const(Gpr::x(17), target as u64)?;
        e.blr(Gpr::x(17))
    })?;
    emit_leave_runtime(code, 6, Update::NONE)?;
    code.emit(|e| {
        e.mov_reg(Gpr::sp(), Gpr::x(29))?;
        e.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 16)
    })
}

// Port of erts/emulator/beam/jit/arm/instr_fun.cpp:253-328 (emit_apply_fun_shared), OTP-29.1.1:
// the fun (X0) goes to x3 and the arity to x2 for `call_fun`; x0 is zero once every argument is
// in the X registers. A malformed list or one with too many elements sets BADARG or
// SYSTEM_LIMIT and returns nonzero with X0 and X1 untouched; the caller raises with
// `apply_mfa` (erlang:apply/2) as erts' `raise_error` label does.
fn emit_apply_fun_fragment(code: &mut CodeBuffer) -> Result<(), BufferError> {
    let unpack_next = code.new_label();
    let malformed_list = code.new_label();
    let finished = code.new_label();
    code.emit(|e| {
        e.mov_reg(Gpr::x(2), Gpr::xzr())?;
        e.mov_reg(Gpr::x(3), Gpr::x(25))?;
        e.mov_reg(Gpr::x(5), Gpr::x(26))
    })?;
    // No X register is live: the arguments are written straight to the X register array.
    emit_enter_runtime(code, 0, Update::X_REGS)?;
    code.emit(|e| {
        e.mov_reg(Gpr::x(9), Gpr::x(5))?;
        crate::arm::beam_asm::load_x_reg_array(e, Gpr::x(10))
    })?;
    code.bind(unpack_next)?;
    code.emit(|e| e.cmp_imm(Gpr::x(9), 0x3b, false))?;
    code.b_cond(Cond::Eq, finished)?;
    // _TAG_PRIMARY_MASK - TAG_PRIMARY_LIST == 1 << 1: anything but a cons has bit 1 set.
    code.tbnz(Gpr::x(9), 1, malformed_list)?;
    code.emit(|e| {
        e.sub_imm(Gpr::x(9), Gpr::x(9), 1, false)?;
        e.ldp(Gpr::x(11), Gpr::x(9), Gpr::x(9), 0)?;
        e.str_post(Gpr::x(11), Gpr::x(10), 8)?;
        e.add_imm(Gpr::x(2), Gpr::x(2), 1, false)?;
        e.cmp_imm(Gpr::x(2), APPLY_MAX_ARGS, false)
    })?;
    code.b_cond(Cond::Cc, unpack_next)?;
    // Too many arguments: SYSTEM_LIMIT; anything but a proper list: BADARG. X0 and X1 (the
    // fun and the list) stay in their cached registers for the raise.
    let raise_error = code.new_label();
    let system_limit = (
        crate::exc::EXC_SYSTEM_LIMIT,
        arinsal_term::Term::atom(arinsal_term::atoms::SYSTEM_LIMIT).word(),
    );
    let badarg = (
        crate::exc::EXC_BADARG,
        arinsal_term::Term::atom(arinsal_term::atoms::BADARG).word(),
    );
    code.emit(|e| {
        e.mov_const(Gpr::x(9), system_limit.0)?;
        e.mov_const(Gpr::x(10), system_limit.1)
    })?;
    code.b(raise_error)?;
    code.bind(malformed_list)?;
    code.emit(|e| {
        e.mov_const(Gpr::x(9), badarg.0)?;
        e.mov_const(Gpr::x(10), badarg.1)
    })?;
    code.bind(raise_error)?;
    emit_leave_runtime(code, 0, Update::X_REGS)?;
    code.emit(|e| {
        e.str_uoff(Gpr::x(9), Gpr::x(21), process::FREASON as u32)?;
        e.str_uoff(Gpr::x(10), Gpr::x(21), process::FVALUE as u32)?;
        e.mov_const(Gpr::x(0), 1)?;
        e.ret(Gpr::x(30))
    })?;
    code.bind(finished)?;
    emit_leave_runtime(code, 6, Update::X_REGS)?;
    code.emit(|e| {
        e.mov_reg(Gpr::x(0), Gpr::xzr())?;
        e.ret(Gpr::x(30))
    })
}

// Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:164-210, OTP-29.1.1.
/// Branch to `collect` when a collection is desired after a BIF.
// Port of erts/emulator/beam/erl_gc.h:132-144 (ERTS_IS_GC_DESIRED_INTERNAL with F_DISABLE_GC)
// as emitted by erts/emulator/beam/jit/arm/instr_bif.cpp:488-523, OTP-29.1.1: the test reads
// the live process fields (`F_DISABLE_GC`, `mbuf_sz`, `off_heap.overhead`, `bin_vheap_sz`) and
// the cached HTOP (x23) and E (x20).
fn emit_gc_desired_test(
    code: &mut CodeBuffer,
    collect: arinsal_a64::buf::Label,
) -> Result<(), BufferError> {
    // Same shape as erts' ERTS_IS_GC_DESIRED_INTERNAL: Z is set when collection is
    // enabled, and each ccmp either compares or forces the flags that make `lt` true.
    // NZCV constants are erts' NZCV::kCF (C) and NZCV::kVF (V).
    const NZCV_CF: u8 = 0b0010;
    const NZCV_VF: u8 = 0b0001;
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::w(9), Gpr::x(21), process::FLAGS as u32)?;
        encoder.tst_imm(
            Gpr::w(9),
            u64::from(arinsal_term::pflags::F_FORCE_GC | arinsal_term::pflags::F_DISABLE_GC),
        )?;
        encoder.ldr_uoff(Gpr::x(12), Gpr::x(21), process::OFF_HEAP_OVERHEAD as u32)
    })?;
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(13), Gpr::x(21), process::BIN_VHEAP_SZ as u32)?;
        // Enabled: overhead against bin_vheap_sz. Disabled: C is set, so the next
        // condition fails and collection is taken.
        encoder.ccmp_reg(Gpr::x(12), Gpr::x(13), NZCV_CF, Cond::Eq)?;
        encoder.sub_reg(Gpr::x(9), Gpr::x(20), Gpr::x(23), Shift::Lsl, 0)?;
        encoder.asr_imm(Gpr::x(9), Gpr::x(9), 3)?;
        encoder.ldr_uoff(Gpr::x(11), Gpr::x(21), process::MBUF_SZ as u32)?;
        // Unless the binary test said "no collection" (LS), the flags force `lt`.
        encoder.ccmp_reg(Gpr::x(9), Gpr::x(11), NZCV_VF, Cond::Ls)
    })?;
    code.b_cond(Cond::Lt, collect)
}

/// `erts_gc_after_bif_call_lhf(c_p, live_hf_end, result, reg, arity)` with the BIF's result
/// in x0, inside an entered runtime; the frame holds the Export* at sp+16 and the
/// `live_hf_end` spilled before the BIF at sp+24. The result returns in x0.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:549-570 (gc_after_bif_call), OTP-29.1.1.
fn emit_gc_after_bif_call(code: &mut CodeBuffer, gc_helper: usize) -> Result<(), BufferError> {
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(2), Gpr::x(0))?;
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        encoder.ldp(Gpr::x(4), Gpr::x(1), Gpr::sp(), 16)?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(3))?;
        encoder.ldrb_uoff(Gpr::w(4), Gpr::x(4), crate::bif::EXPORT_ARITY_OFFSET as u16)?;
        encoder.mov_const(Gpr::x(17), gc_helper as u64)?;
        encoder.blr(Gpr::x(17))
    })
}

fn emit_export_fragment(
    code: &mut CodeBuffer,
    helper: usize,
    error_handler_helper: usize,
    generic_breakpoint: usize,
    call_bif_shared: arinsal_a64::buf::Label,
    raise_exception: arinsal_a64::buf::Label,
) -> Result<(), BufferError> {
    let interpreted = code.new_label();
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:166-173 (emit_export_trampoline),
    // OTP-29.1.1: the generic breakpoint is tested first, as it is the one most likely hit in
    // a loop; a traced export (a traced BIF included, via call_light_bif_shared's `trace`
    // label) enters `generic_bp_global`.
    let generic_bp_global = code.new_label();
    if generic_breakpoint != 0 {
        code.emit(|encoder| {
            encoder.ldr_uoff(
                Gpr::x(9),
                Gpr::x(0),
                arinsal_term::EXPORT_TRAMPOLINE_OP_OFFSET,
            )?;
            encoder.cmp_imm(
                Gpr::x(9),
                arinsal_term::OP_I_GENERIC_BREAKPOINT as u16,
                false,
            )
        })?;
        code.b_cond(Cond::Eq, generic_bp_global)?;
    }
    if error_handler_helper != 0 {
        // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:157-232
        // (emit_export_trampoline, `error_handler`), OTP-29.1.1: a stub calls
        // `call_error_handler`, which leaves `error_handler:undefined_function/3`'s
        // arguments in X0..X2, and the trampoline enters that export like any
        // dispatchable call. The caller's return address stays in x30.
        let not_error_handler = code.new_label();
        code.emit(|encoder| {
            encoder.ldr_uoff(
                Gpr::x(9),
                Gpr::x(0),
                arinsal_term::EXPORT_TRAMPOLINE_OP_OFFSET,
            )?;
            encoder.cmp_imm(Gpr::x(9), arinsal_term::OP_CALL_ERROR_HANDLER as u16, false)
        })?;
        code.b_cond(Cond::Ne, not_error_handler)?;
        code.emit(|encoder| {
            encoder.str_pre(Gpr::x(30), Gpr::x(20), -8)?;
            encoder.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -32)?;
            encoder.mov_reg(Gpr::x(29), Gpr::sp())?;
            encoder.str_uoff(Gpr::x(0), Gpr::sp(), 16)
        })?;
        emit_enter_runtime(code, 6, RUNTIME_UPDATE)?;
        code.emit(|encoder| {
            encoder.mov_reg(Gpr::x(1), Gpr::x(0))?;
            encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
            crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(2))?;
            encoder.mov_const(Gpr::x(17), error_handler_helper as u64)?;
            encoder.blr(Gpr::x(17))
        })?;
        emit_leave_runtime(code, 6, RUNTIME_UPDATE)?;
        code.emit(|encoder| encoder.mov_reg(Gpr::x(9), Gpr::x(0)))?;
        // Keep the export trampoline frame for the shared raise fragment: it
        // restores the BEAM continuation before calling handle_error.
        // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:207-223,
        // OTP-29.1.1.
        code.cbz(Gpr::x(9), raise_exception)?;
        code.emit(|encoder| {
            encoder.ldr_uoff(Gpr::x(0), Gpr::sp(), 16)?;
            encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 32)?;
            encoder.ldr_post(Gpr::x(10), Gpr::x(20), 8)
        })?;
        code.emit(|encoder| {
            encoder.mov_reg(Gpr::x(0), Gpr::x(9))?;
            encoder.ldr_regoff(Gpr::x(14), Gpr::x(0), Gpr::x(24), 3)?;
            encoder.br(Gpr::x(14))
        })?;
        code.bind(not_error_handler)?;
    }
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:183-199 (emit_export_trampoline,
    // `call_bif`), OTP-29.1.1: a hidden trap export (erts_init_trap_export) emulates a
    // `call_bif` instruction with ARG2 = &ep->info.mfa, ARG3 = c_p->i and
    // ARG4 = trampoline.bif.address, after pushing the return address as the prologue would.
    let not_call_bif = code.new_label();
    code.emit(|encoder| {
        encoder.ldr_uoff(
            Gpr::x(9),
            Gpr::x(0),
            arinsal_term::EXPORT_TRAMPOLINE_OP_OFFSET,
        )?;
        encoder.cmp_imm(Gpr::x(9), arinsal_term::OP_CALL_BIF_W as u16, false)
    })?;
    code.b_cond(Cond::Ne, not_call_bif)?;
    code.emit(|encoder| {
        encoder.ldr_uoff(
            Gpr::x(3),
            Gpr::x(0),
            arinsal_term::EXPORT_TRAMPOLINE_OP_OFFSET + 8,
        )
    })?;
    code.cbz(Gpr::x(3), not_call_bif)?;
    code.emit(|encoder| {
        encoder.add_imm(
            Gpr::x(1),
            Gpr::x(0),
            crate::bif::EXPORT_MFA_OFFSET as u16,
            false,
        )?;
        encoder.ldr_uoff(Gpr::x(2), Gpr::x(21), process::I as u32)?;
        // emit_enter_erlang_frame.
        encoder.str_pre(Gpr::x(30), Gpr::x(20), -8)
    })?;
    code.b(call_bif_shared)?;
    code.bind(not_call_bif)?;
    code.emit(|encoder| {
        // The call site loaded the export into ARG1 (x0) and called through its address, so the
        // pc a raising BIF is attributed to is the return address in x30
        // (erts_printable_return_address). A tail call site's x30 is the caller's
        // continuation, which is also where erts attributes it.
        encoder.str_uoff(Gpr::x(30), Gpr::x(19), tmp_mem_offset(6))?;
        // Interpreted targets have no native prologue to save this continuation.
        encoder.str_pre(Gpr::x(30), Gpr::x(20), -8)?;
        encoder.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -32)?;
        encoder.mov_reg(Gpr::x(29), Gpr::sp())?;
        // The Export* and `c_p->mbuf` before the BIF (`live_hf_end`).
        // Port of erts/emulator/beam/beam_jit_common.cpp (beam_jit_call_bif: `live_hf_end =
        // c_p->mbuf` before the call), OTP-29.1.1.
        encoder.ldr_uoff(Gpr::x(9), Gpr::x(21), process::MBUF as u32)?;
        encoder.stp(Gpr::x(0), Gpr::x(9), Gpr::sp(), 16)?;
        Ok(())
    })?;
    // Any other export the runtime still calls through this trampoline goes to the helper.
    let helper_call = code.new_label();
    let return_term = code.new_label();
    code.bind(helper_call)?;
    emit_enter_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        // Port of erts/emulator/beam/beam_jit_common.cpp (beam_jit_bif trampolines read the
        // BIF from their own Export), OTP-29.1.1: x2 = the Export*.
        encoder.mov_reg(Gpr::x(2), Gpr::x(0))?;
        encoder.add_imm(
            Gpr::x(9),
            Gpr::x(0),
            crate::bif::EXPORT_MFA_OFFSET as u16,
            false,
        )?;
        encoder.str_uoff(
            Gpr::x(9),
            Gpr::x(21),
            std::mem::offset_of!(crate::ProcessHeader, current) as u32,
        )?;
        encoder.mov_reg(Gpr::x(1), Gpr::x(0))?;
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(3))?;
        encoder.mov_const(Gpr::x(17), helper as u64)?;
        encoder.blr(Gpr::x(17))
    })?;
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:539-601, OTP-29.1.1.
    emit_leave_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| encoder.cmp_imm(Gpr::x(0), 0, false))?;
    code.b_cond(Cond::Eq, raise_exception)?;
    code.emit(|encoder| encoder.cmp_imm(Gpr::x(0), 1, false))?;
    code.b_cond(Cond::Eq, interpreted)?;
    // A BIF returns its term in x0. The continuation pushed on entry stays on E.
    code.bind(return_term)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(25), Gpr::x(0))?;
        encoder.ldr_post(Gpr::x(9), Gpr::x(20), 8)?;
        encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 32)?;
        encoder.ret(Gpr::x(30))
    })?;
    code.bind(interpreted)?;
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(17), Gpr::sp(), 16)?;
        encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 32)?;
        encoder.mov_const(Gpr::x(0), 2)?;
        encoder.str_uoff(Gpr::x(0), Gpr::x(19), crate::arm::beam_asm::tmp_mem_ref(3))?;
        encoder.mov_reg(Gpr::x(1), Gpr::x(17))?;
        // The native call site is the CP pushed on entry; it names the calling module.
        encoder.ldr_uoff(Gpr::x(2), Gpr::x(20), 0)?;
        encoder.mov_const(Gpr::x(17), arinsal_enter_native_return as *const () as u64)?;
        encoder.br(Gpr::x(17))
    })?;
    // Port of erts/emulator/beam/jit/arm/instr_trace.cpp:35-58 (emit_generic_bp_global),
    // OTP-29.1.1: enter an Erlang frame so the stack looks like a local breakpoint's, call
    // `erts_generic_breakpoint(c_p, &ep->info, reg)`, leave the Erlang frame (it may be the
    // return_trace frame erts_generic_breakpoint pushed, not ours) and tail-jump to the
    // address it returned (`trampoline.breakpoint.address`).
    code.bind(generic_bp_global)?;
    if generic_breakpoint != 0 {
        const UPDATE: Update = Update::HEAP_ALLOC
            .union(Update::REDUCTIONS)
            .union(Update::X_REGS);
        code.emit(|encoder| {
            encoder.str_pre(Gpr::x(30), Gpr::x(20), -8)?;
            encoder.add_imm(
                Gpr::x(1),
                Gpr::x(0),
                arinsal_term::EXPORT_INFO_OFFSET as u16,
                false,
            )
        })?;
        emit_enter_runtime(code, 6, UPDATE)?;
        code.emit(|encoder| {
            encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
            crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(2))?;
            encoder.mov_const(Gpr::x(17), generic_breakpoint as u64)?;
            encoder.blr(Gpr::x(17))
        })?;
        emit_leave_runtime(code, 6, UPDATE)?;
        code.emit(|encoder| {
            encoder.ldr_post(Gpr::x(30), Gpr::x(20), 8)?;
            encoder.br(Gpr::x(0))
        })?;
    }
    Ok(())
}

/// Records a remote call of a process saving calls, then continues through the export's
/// address in the active code index. The export entry is in x0 and the return address in
/// x30; both are preserved since this runs between caller and callee.
// Port of erts/emulator/beam/jit/arm/instr_call.cpp:123-148 (emit_dispatch_save_calls_export),
// OTP-29.1.1.
fn emit_save_calls_export_fragment(
    code: &mut CodeBuffer,
    helper: usize,
) -> Result<(), BufferError> {
    code.emit(|encoder| encoder.stp_pre(Gpr::x(30), Gpr::x(0), Gpr::sp(), -32))?;
    emit_enter_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(2), Gpr::x(0))?;
        encoder.mov_reg(Gpr::x(1), Gpr::x(0))?;
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        encoder.mov_const(Gpr::x(17), helper as u64)?;
        encoder.blr(Gpr::x(17))?;
        encoder.mov_reg(Gpr::x(17), Gpr::x(0))
    })?;
    emit_leave_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.ldp_post(Gpr::x(30), Gpr::x(0), Gpr::sp(), 32)?;
        encoder.br(Gpr::x(17))
    })
}

/// Calls a fun whose entry has no code in the active code index. Entered from a `call_fun`
/// site between caller and callee: ARG1 (x0) = the fun entry, ARG3 (x2) = expected fun header
/// bits, ARG4 (x3) = fun, ARG5 (x4) = the call site, x30 = the caller's continuation.
/// The helper either returns the address to continue with (the interpreter's fun call for an
/// unloaded fun, which runs the error handler) or zero with the exception set, raised with the
/// call site as the current pc.
// Port of erts/emulator/beam/jit/arm/instr_fun.cpp:34-62 (emit_unloaded_fun), OTP-29.1.1.
fn emit_unloaded_fun_fragment(
    code: &mut CodeBuffer,
    helper: usize,
    raise_exception: arinsal_a64::buf::Label,
) -> Result<(), BufferError> {
    let error = code.new_label();
    code.emit(|encoder| {
        // emit_enter_runtime_frame: only a native frame. E stays the caller's, so the runtime
        // sees the caller's stack like beam_jit_handle_unloaded_fun does in erts; the fun
        // (ARG4) and the call site (ARG5, which erts keeps in TMP_MEM1q) are saved in the
        // native frame.
        encoder.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -32)?;
        encoder.mov_reg(Gpr::x(29), Gpr::sp())?;
        encoder.stp(Gpr::x(3), Gpr::x(4), Gpr::sp(), 16)
    })?;
    emit_enter_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        encoder.mov_reg(Gpr::x(1), Gpr::x(3))?;
        encoder.lsr_imm(Gpr::x(2), Gpr::x(2), 8)?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(3))?;
        encoder.mov_const(Gpr::x(17), helper as u64)?;
        encoder.blr(Gpr::x(17))?;
        encoder.mov_reg(Gpr::x(17), Gpr::x(0))
    })?;
    emit_leave_runtime(code, 6, RUNTIME_UPDATE)?;
    code.cbz(Gpr::x(17), error)?;
    code.emit(|encoder| {
        encoder.ldp(Gpr::x(3), Gpr::x(4), Gpr::sp(), 16)?;
        encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 32)?;
        // emit_setup_dispatchable_call: ARG1 is the fun's entry, the Export* of an export fun
        // whose address may be the export trampoline or `beam_save_calls_export`.
        encoder.and_imm(Gpr::x(9), Gpr::x(3), !7)?;
        encoder.ldr_uoff(Gpr::x(0), Gpr::x(9), 8)?;
        encoder.br(Gpr::x(17))
    })?;
    code.bind(error)?;
    // erts raises with ARG2 = the saved call site; the shared raise fragment here reads the
    // exception pc from the top of E and pops the native frame itself.
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(9), Gpr::sp(), 24)?;
        encoder.str_pre(Gpr::x(9), Gpr::x(20), -8)?;
        encoder.str_uoff(
            Gpr::xzr(),
            Gpr::x(21),
            std::mem::offset_of!(crate::ProcessHeader, current) as u32,
        )
    })?;
    code.b(raise_exception)
}

/// Continues a local fun call of a process saving calls with its node's active code index.
/// ARG1 (x0) = the fun entry, ARG4 (x3) = fun and x30 = return address are preserved: this
/// runs between caller and callee.
// Port of erts/emulator/beam/jit/arm/instr_fun.cpp:139-149 (emit_dispatch_save_calls_fun),
// OTP-29.1.1. erts reads the one `the_active_code_index`; each node here has its own, which
// the helper reads.
fn emit_save_calls_fun_fragment(code: &mut CodeBuffer, helper: usize) -> Result<(), BufferError> {
    code.emit(|encoder| {
        encoder.stp_pre(Gpr::x(30), Gpr::x(3), Gpr::sp(), -32)?;
        encoder.str_uoff(Gpr::x(0), Gpr::sp(), 16)
    })?;
    emit_enter_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        encoder.mov_reg(Gpr::x(1), Gpr::x(3))?;
        encoder.mov_const(Gpr::x(17), helper as u64)?;
        encoder.blr(Gpr::x(17))?;
        encoder.mov_reg(Gpr::x(17), Gpr::x(0))
    })?;
    emit_leave_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(0), Gpr::sp(), 16)?;
        encoder.ldp_post(Gpr::x(30), Gpr::x(3), Gpr::sp(), 32)?;
        encoder.br(Gpr::x(17))
    })
}

// Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:220-286, OTP-29.1.1.
fn emit_raise_exception_fragment(
    code: &mut CodeBuffer,
    resolver: usize,
) -> Result<(), BufferError> {
    let exit = code.new_label();
    // The export trampoline's BEAM continuation remains on E as the current
    // exception PC; only its host ABI frame is removed here.
    code.emit(|encoder| {
        encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 32)?;
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        encoder.mov_reg(Gpr::x(1), Gpr::x(30))?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(2))?;
        // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:300-321
        // (raise_exception_shared: process, PC, registers, current MFA), OTP-29.1.1.
        encoder.ldr_uoff(
            Gpr::x(3),
            Gpr::x(21),
            std::mem::offset_of!(crate::ProcessHeader, current) as u32,
        )?;
        encoder.mov_const(Gpr::x(17), resolver as u64)?;
        encoder.blr(Gpr::x(17))
    })?;
    code.cbz(Gpr::x(0), exit)?;
    // handle_error wrote reg[0..3] (non-value, reason, raw trace, class) and
    // the catch frame's E. Reload them: the resolver is a runtime call, so the
    // X cache and the heap/stack cursors are stale.
    // Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:327-334
    // (leave_runtime then br to the handler) and beam_common.c:541-561, OTP-29.1.1.
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(25), Gpr::x(19), crate::arm::beam_asm::x_ref(0))?;
        encoder.ldr_uoff(Gpr::x(26), Gpr::x(19), crate::arm::beam_asm::x_ref(1))?;
        encoder.ldr_uoff(Gpr::x(27), Gpr::x(19), crate::arm::beam_asm::x_ref(2))?;
        encoder.ldr_uoff(Gpr::x(28), Gpr::x(19), crate::arm::beam_asm::x_ref(3))?;
        encoder.ldr_uoff(Gpr::x(20), Gpr::x(21), process::STOP as u32)?;
        encoder.ldr_uoff(Gpr::x(23), Gpr::x(21), process::HTOP as u32)?;
        encoder.br(Gpr::x(0))
    })?;
    code.bind(exit)?;
    // The host frame was already popped above; only the exit bridge remains. `handle_error`
    // saved the stacktrace on the heap through `c_p->htop`; the bridge spills the cached HTOP
    // and E, so reload them or the trace ends up above the top and is overwritten.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp (emit_leave_runtime, eHeapAlloc).
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(20), Gpr::x(21), process::STOP as u32)?;
        encoder.ldr_uoff(Gpr::x(23), Gpr::x(21), process::HTOP as u32)?;
        encoder.str_uoff(Gpr::x(0), Gpr::x(19), crate::arm::beam_asm::tmp_mem_ref(3))?;
        encoder.mov_const(Gpr::x(17), arinsal_enter_native_return as *const () as u64)?;
        encoder.br(Gpr::x(17))
    })
}

/// `emit_leave_runtime<eReductions | eHeapAlloc | eXRegs>` after a light BIF, with HTOP and E
/// reloaded by two word loads instead of one `ldp`. A BIF publishes HTOP with a single word
/// store; a 16-byte pair load that spans that fresh store and the stack word cannot be
/// forwarded from the store queue and waits for it to drain, which a short BIF (a three-cell
/// list reversal) exposes as a stall on the first instruction after the call.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp:539-601 (emit_leave_runtime), OTP-29.1.1,
// with the heap/stack reload split for the Apple core's store-to-load forwarding.
fn emit_leave_light_bif(code: &mut CodeBuffer) -> Result<(), BufferError> {
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(23), Gpr::x(21), process::HTOP as u32)?;
        encoder.ldr_uoff(Gpr::x(20), Gpr::x(21), process::STOP as u32)
    })?;
    emit_leave_runtime(
        code,
        MAX_BIF_ARITY,
        Update::REDUCTIONS.union(Update::X_REGS),
    )
}

/// Shared body of every `call_light_bif`.
///
/// On entry ARG3 (`x2`) is the call's entry address, ARG4 (`x3`) is the export and ARG8
/// (`x7`) is the BIF to call, as at erts' call site. With `helper_only` there is no BIF
/// pointer (the export is one the helper dispatches) and ARG8 is not read.
/// The fragment charges one reduction, calls the BIF, and either returns with
/// the result in XREG0 or leaves native code on a trap, an error or a yield.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:378-593 (emit_call_light_bif_shared),
// OTP-29.1.1.
fn emit_call_light_bif_shared(
    code: &mut CodeBuffer,
    helper: usize,
    gc_helper: usize,
    resolver: usize,
    helper_only: bool,
) -> Result<(), BufferError> {
    let trace = code.new_label();
    let yield_bif = code.new_label();
    let store = code.new_label();
    let check_return = code.new_label();
    let gc_after_bif = code.new_label();
    let not_value = code.new_label();
    let trap = code.new_label();
    let scheduler_error = code.new_label();
    // Host frame: x29, x30, the Export* (x4, reloaded by the GC path), and the result
    // (spilled only on the GC path). It is 32 bytes so the pops below use one offset.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:384-387, OTP-29.1.1:
    // spill the entry before the trace check. The trace path never returns here, and
    // the scheduler names the caller from this slot (`native_error_pc` / `tmp_mem[6]`).
    code.emit(|encoder| {
        encoder.str_uoff(Gpr::x(2), Gpr::x(19), crate::arm::beam_asm::tmp_mem_ref(6))
    })?;
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:388-397, OTP-29.1.1:
    // a traced BIF, or a process saving calls, dispatches through the export entry.
    code.emit(|encoder| {
        encoder.ldr_uoff(
            Gpr::w(9),
            Gpr::x(3),
            crate::bif::EXPORT_IS_BIF_TRACED_OFFSET,
        )?;
        encoder.cmp_imm(Gpr::w(9), 0, false)?;
        encoder.ccmp_imm(
            Gpr::x(24),
            crate::bif::ERTS_SAVE_CALLS_CODE_IX as u8,
            4,
            Cond::Eq,
        )
    })?;
    code.b_cond(Cond::Eq, trace)?;
    code.emit(|encoder| encoder.subs_imm(Gpr::w(22), Gpr::w(22), 1, false))?;
    code.b_cond(Cond::Le, yield_bif)?;
    // `emit_enter_runtime` runs before the host frame is made, as in erts.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:437-440 (emit_enter_runtime_frame),
    // OTP-29.1.1.
    emit_enter_runtime(code, MAX_BIF_ARITY, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -32)?;
        // The Export* and `c_p->mbuf` before the BIF (`live_hf_end`, erts' TMP_MEM2q/3q).
        // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:384-386, OTP-29.1.1.
        encoder.ldr_uoff(Gpr::x(9), Gpr::x(21), process::MBUF as u32)?;
        encoder.stp(Gpr::x(3), Gpr::x(9), Gpr::sp(), 16)?;
        encoder.add_imm(
            Gpr::x(10),
            Gpr::x(3),
            crate::bif::EXPORT_MFA_OFFSET as u16,
            false,
        )?;
        encoder.str_uoff(
            Gpr::x(10),
            Gpr::x(21),
            std::mem::offset_of!(crate::ProcessHeader, current) as u32,
        )?;
        encoder.mov_reg(Gpr::x(29), Gpr::sp())?;
        Ok(())
    })?;
    let helper_call = code.new_label();
    let after_bif = code.new_label();
    if helper_only {
        code.b(helper_call)?;
    } else {
        code.emit(|encoder| {
            // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:434-445, OTP-29.1.1:
            // `dynamic_runtime_call<3>(ARG8)` of the BIF itself: `(c_p, reg, I)`. x19 is the
            // register array and ARG3 the entry the call site loaded; the BIF finds its
            // export through `c_p->current`, stored above.
            encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
            crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(1))?;
            encoder.blr(Gpr::x(7))
        })?;
    }
    code.bind(after_bif)?;
    emit_leave_light_bif(code)?;
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:488-523 (ERTS_IS_GC_DESIRED_INTERNAL),
    // OTP-29.1.1: the test runs before the result is looked at, so a BIF that fails or traps
    // also collects the heap fragments that outgrew the free heap (erts_gc_after_bif_call_lhf
    // takes the non-value too). It reads the live process fields (`F_DISABLE_GC`, `mbuf_sz`,
    // `off_heap.overhead`, `bin_vheap_sz`) and the header's `htop`/`stop`, as erts does.
    // Without a collection helper no test is emitted (test fragments use zero sizes).
    if gc_helper != 0 {
        emit_gc_desired_test(code, gc_after_bif)?;
    }
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:516-546 (check_bif_return), OTP-29.1.1.
    code.bind(check_return)?;
    code.cbnz(Gpr::x(0), store)?;
    code.bind(not_value)?;
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(9), Gpr::x(21), process::FREASON as u32)?;
        encoder.cmp_imm(Gpr::x(9), TRAP_REASON, false)
    })?;
    code.b_cond(Cond::Eq, trap)?;
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:539-545 (`raise_exception_shared`),
    // OTP-29.1.1. Always call `handle_error`: it saves the trace before `next_catch`, even when
    // there is no native catch frame.
    code.emit(|encoder| encoder.mov_const(Gpr::x(17), resolver as u64))?;
    code.cbz(Gpr::x(17), scheduler_error)?;
    code.emit(|encoder| {
        // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:539-545, OTP-29.1.1:
        // handle_error(c_p, pc, reg, &export->info.mfa); the entry (pc) was spilled to
        // tmp_mem[6] and the Export* to the host frame.
        encoder.ldr_uoff(Gpr::x(3), Gpr::sp(), 16)?;
        encoder.add_imm(
            Gpr::x(3),
            Gpr::x(3),
            crate::bif::EXPORT_MFA_OFFSET as u16,
            false,
        )?;
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        encoder.ldr_uoff(Gpr::x(1), Gpr::x(19), crate::arm::beam_asm::tmp_mem_ref(6))?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(2))?;
        encoder.blr(Gpr::x(17))
    })?;
    code.cbz(Gpr::x(0), scheduler_error)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(17), Gpr::x(0))?;
        encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 32)?;
        encoder.ldr_uoff(Gpr::x(25), Gpr::x(19), crate::arm::beam_asm::x_ref(0))?;
        encoder.ldr_uoff(Gpr::x(26), Gpr::x(19), crate::arm::beam_asm::x_ref(1))?;
        encoder.ldr_uoff(Gpr::x(27), Gpr::x(19), crate::arm::beam_asm::x_ref(2))?;
        encoder.ldr_uoff(Gpr::x(28), Gpr::x(19), crate::arm::beam_asm::x_ref(3))?;
        encoder.ldr_uoff(Gpr::x(20), Gpr::x(21), process::STOP as u32)?;
        encoder.ldr_uoff(Gpr::x(23), Gpr::x(21), process::HTOP as u32)?;
        encoder.ldr_uoff(Gpr::w(22), Gpr::x(21), process::FCALLS as u32)?;
        encoder.br(Gpr::x(17))
    })?;
    code.bind(scheduler_error)?;
    // Pop the host frame; x29 is its frame pointer here. `handle_error` may have saved the
    // stacktrace through `c_p->htop`; the exit bridge spills the cached HTOP and E, so reload
    // them first (erts' emit_leave_runtime reloads HTOP after the runtime call).
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(20), Gpr::x(21), process::STOP as u32)?;
        encoder.ldr_uoff(Gpr::x(23), Gpr::x(21), process::HTOP as u32)?;
        encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 32)?;
        encoder.ldr_uoff(Gpr::x(30), Gpr::x(19), crate::arm::beam_asm::tmp_mem_ref(4))?;
        encoder.br(Gpr::x(30))
    })?;
    code.bind(store)?;
    code.emit(|encoder| {
        // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:518-523, OTP-29.1.1.
        // FCALLS may be 0 (`ERTS_VBUMP_ALL_REDS`); the next checked instruction
        // yields. Returning here keeps the current code index, so the call that
        // follows `process_flag(save_calls, _)` is not itself recorded.
        encoder.mov_reg(Gpr::x(25), Gpr::x(0))?;
        encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 32)?;
        encoder.ret(Gpr::x(30))
    })?;
    if gc_helper != 0 {
        // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:549-570 (gc_after_bif_call), OTP-29.1.1:
        // the result (a term or the non-value) is spilled, the runtime is entered as for the
        // BIF, and the collection roots the result, or the arguments when there is none; then
        // check_bif_return looks at what it returned.
        code.bind(gc_after_bif)?;
        emit_enter_runtime(code, MAX_BIF_ARITY, RUNTIME_UPDATE)?;
        emit_gc_after_bif_call(code, gc_helper)?;
        emit_leave_runtime(code, MAX_BIF_ARITY, RUNTIME_UPDATE)?;
        code.b(check_return)?;
    }
    code.bind(helper_call)?;
    code.emit(|encoder| {
        // x0 = c_p, x1 = export, x2 = export (site; breakpoints use a real one),
        // x3 = the Export*, x4 = `reg`.
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        encoder.mov_reg(Gpr::x(1), Gpr::x(3))?;
        encoder.mov_reg(Gpr::x(2), Gpr::x(3))?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(4))?;
        encoder.mov_const(Gpr::x(17), helper as u64)?;
        encoder.blr(Gpr::x(17))
    })?;
    code.b(after_bif)?;
    code.bind(trap)?;
    code.emit(|encoder| {
        // The bl that entered this fragment left the continuation in x30, saved in the
        // frame. That is the address a trapping BIF returns to, with the result in XREG0.
        encoder.ldr_uoff(Gpr::x(17), Gpr::sp(), 8)?;
        encoder.str_pre(Gpr::x(17), Gpr::x(20), -8)?;
        encoder.ldr_uoff(Gpr::x(1), Gpr::x(21), process::I as u32)?;
        encoder.mov_reg(Gpr::x(2), Gpr::x(17))?;
        encoder.mov_reg(Gpr::x(9), Gpr::xzr())?;
        encoder.str_uoff(Gpr::x(9), Gpr::x(21), process::FREASON as u32)?;
        encoder.mov_const(Gpr::x(0), 2)
    })?;
    emit_restore_and_exit_frame(code, 32)?;
    code.bind(yield_bif)?;
    code.emit(|encoder| {
        // c_p->i = entry, c_p->arity = the export's arity, then the yield bridge.
        encoder.str_uoff(Gpr::x(2), Gpr::x(21), process::I as u32)?;
        encoder.ldrb_uoff(Gpr::w(8), Gpr::x(3), crate::bif::EXPORT_ARITY_OFFSET as u16)?;
        encoder.strb_uoff(Gpr::w(8), Gpr::x(21), process::ARITY as u16)?;
        Ok(())
    })?;
    emit_enter_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.mov_const(Gpr::x(0), 1)?;
        encoder.str_uoff(Gpr::x(0), Gpr::x(19), crate::arm::beam_asm::tmp_mem_ref(3))?;
        encoder.mov_const(Gpr::x(30), arinsal_enter_native_return as *const () as u64)?;
        encoder.ret(Gpr::x(30))
    })?;
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:578-581 and
    // beam_asm.hpp:388-403 (emit_setup_dispatchable_call), OTP-29.1.1.
    code.bind(trace)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(0), Gpr::x(3))?;
        encoder.ldr_regoff(Gpr::x(14), Gpr::x(0), Gpr::x(24), 3)?;
        encoder.br(Gpr::x(14))
    })?;
    Ok(())
}

/// Runtime functions of the breakpoint fragments.
#[derive(Clone, Copy)]
struct BreakpointRuntime {
    /// `BeamInstr erts_generic_breakpoint(Process *, ErtsCodeInfo *, Eterm *)`.
    generic_breakpoint: usize,
    /// `const Export *call_error_handler(Process *, const ErtsCodeMFA *, Eterm *, Eterm)`.
    call_error_handler: usize,
    /// Entry of `raise_exception_shared` (ARG2 = pc, ARG4 = MFA).
    raise_exception_shared: usize,
}

/// `i_breakpoint_trampoline_shared`, `generic_bp_local` and `debug_bp`.
///
/// The trampoline is entered by `bl` from the function prologue, after
/// `emit_enter_erlang_frame`, so `x30` is the address behind it.
// Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:174-229
// (emit_i_breakpoint_trampoline_shared) and instr_trace.cpp:60-131 (emit_generic_bp_local,
// emit_debug_bp), OTP-29.1.1.
fn emit_breakpoint_shared(
    code: &mut CodeBuffer,
    runtime: BreakpointRuntime,
    call_nif_early: arinsal_a64::buf::Label,
) -> Result<(), BufferError> {
    const UPDATE: Update = Update::HEAP_ALLOC
        .union(Update::REDUCTIONS)
        .union(Update::X_REGS);
    const FLAG_OFFSET: i16 = (crate::common::beam_asm_h::FUNC_INFO_BYTES
        + crate::common::beam_asm_h::BEAM_ASM_FUNC_PROLOGUE_SIZE
        - BREAKPOINT_FLAG_OFFSET) as i16;
    // `BEAM_ASM_FUNC_PROLOGUE_SIZE + sizeof(ErtsCodeInfo)` and `+ sizeof(ErtsCodeMFA)`.
    const TO_CODE_INFO: u16 = (crate::common::beam_asm_h::BEAM_ASM_FUNC_PROLOGUE_SIZE
        + crate::common::beam_asm_h::FUNC_INFO_BYTES) as u16;
    const TO_CODE_MFA: u16 = (crate::common::beam_asm_h::BEAM_ASM_FUNC_PROLOGUE_SIZE
        + std::mem::size_of::<arinsal_term::ErtsCodeMfa>()) as u16;
    let tmp_mem1 = crate::arm::beam_asm::tmp_mem_ref(0);
    let bp_and_nif = code.new_label();
    let nif_only = code.new_label();
    let bp_only = code.new_label();
    let generic_bp_local = code.new_label();
    let debug_bp = code.new_label();
    let enter_runtime_frame = |code: &mut CodeBuffer| {
        code.emit(|encoder| {
            encoder.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -16)?;
            encoder.mov_reg(Gpr::x(29), Gpr::sp())
        })
    };
    let leave_runtime_frame = |code: &mut CodeBuffer| {
        code.emit(|encoder| {
            encoder.mov_reg(Gpr::sp(), Gpr::x(29))?;
            encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 16)
        })
    };

    code.emit(|encoder| {
        encoder.ldurb(Gpr::w(0), Gpr::x(30), -FLAG_OFFSET)?;
        encoder.cmp_imm(
            Gpr::x(0),
            u16::from(ERTS_ASM_BP_FLAG_BP_NIF_CALL_NIF_EARLY),
            false,
        )
    })?;
    code.b_cond(Cond::Eq, bp_and_nif)?;
    code.tbnz(Gpr::x(0), 0, nif_only)?;
    code.tbnz(Gpr::x(0), 1, bp_only)?;
    code.emit(|encoder| encoder.ret(Gpr::x(30)))?;

    code.bind(bp_and_nif)?;
    enter_runtime_frame(code)?;
    code.bl(generic_bp_local)?;
    leave_runtime_frame(code)?;
    // !! FALL THROUGH !!
    code.bind(nif_only)?;
    // call_nif_early returns on its own, unlike generic_bp_local.
    code.b(call_nif_early)?;

    code.bind(bp_only)?;
    enter_runtime_frame(code)?;
    code.bl(generic_bp_local)?;
    leave_runtime_frame(code)?;
    code.emit(|encoder| encoder.ret(Gpr::x(30)))?;

    // generic_bp_local: the real return address is at SP+8 (the trampoline's frame).
    code.bind(generic_bp_local)?;
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(1), Gpr::sp(), 8)?;
        // Stash the return address for `debug_bp`.
        encoder.str_uoff(Gpr::x(1), Gpr::x(19), tmp_mem1)?;
        encoder.sub_imm(Gpr::x(1), Gpr::x(1), TO_CODE_INFO, false)
    })?;
    enter_runtime_frame(code)?;
    emit_enter_runtime(code, 6, UPDATE)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(2))?;
        encoder.mov_const(Gpr::x(17), runtime.generic_breakpoint as u64)?;
        encoder.blr(Gpr::x(17))
    })?;
    emit_leave_runtime(code, 6, UPDATE)?;
    code.emit(|encoder| {
        encoder.cmp_imm(Gpr::x(0), arinsal_term::OP_I_DEBUG_BREAKPOINT as u16, false)
    })?;
    code.b_cond(Cond::Eq, debug_bp)?;
    leave_runtime_frame(code)?;
    code.emit(|encoder| encoder.ret(Gpr::x(30)))?;

    // debug_bp: reached only from generic_bp_local, with both runtime frames entered.
    code.bind(debug_bp)?;
    let error = code.new_label();
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(1), Gpr::x(19), tmp_mem1)?;
        encoder.sub_imm(Gpr::x(1), Gpr::x(1), TO_CODE_MFA, false)
    })?;
    emit_enter_runtime(code, 6, UPDATE)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(2))?;
        encoder.mov_const(
            Gpr::x(3),
            arinsal_term::Term::atom(arinsal_term::atoms::BREAKPOINT).word(),
        )?;
        encoder.mov_const(Gpr::x(17), runtime.call_error_handler as u64)?;
        encoder.blr(Gpr::x(17))
    })?;
    emit_leave_runtime(code, 6, UPDATE)?;
    // Skip both runtime frames (ours and the trampoline's) so that the error handler's code
    // runs instead of `call_nif_early`.
    leave_runtime_frame(code)?;
    leave_runtime_frame(code)?;
    code.cbz(Gpr::x(0), error)?;
    // emit_leave_erlang_frame; branch(emit_setup_dispatchable_call(ARG1)).
    code.emit(|encoder| {
        encoder.ldr_post(Gpr::x(30), Gpr::x(20), 8)?;
        encoder.ldr_regoff(Gpr::x(8), Gpr::x(0), Gpr::x(24), 3)?;
        encoder.br(Gpr::x(8))
    })?;
    code.bind(error)?;
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(1), Gpr::x(19), tmp_mem1)?;
        encoder.mov_const(Gpr::x(3), 0)?;
        encoder.mov_const(Gpr::x(17), runtime.raise_exception_shared as u64)?;
        encoder.br(Gpr::x(17))
    })
}

/// `bif_export_trap`: calls the export `c_p->current` points into, as a `call_ext` would, with
/// the CP the trapping BIF call left on the stack popped into LR. The callee's prologue pushes
/// it back, so the frame is the one the trapping call had.
// Port of erts/emulator/beam/jit/arm/beam_asm_global.cpp:136-155 (emit_bif_export_trap),
// OTP-29.1.1.
fn emit_bif_export_trap(code: &mut CodeBuffer) -> Result<(), BufferError> {
    const ARG1: Gpr = Gpr::x(0);
    const ACTIVE_CODE_IX: Gpr = Gpr::x(24);
    code.emit(|encoder| {
        encoder.ldr_uoff(ARG1, Gpr::x(21), process::CURRENT as u32)?;
        encoder.sub_imm(ARG1, ARG1, arinsal_term::EXPORT_MFA_OFFSET as u16, false)?;
        // emit_leave_erlang_frame.
        encoder.ldr_post(Gpr::x(30), Gpr::x(20), 8)?;
        // branch(emit_setup_dispatchable_call(ARG1)): `addresses[active_code_ix]`.
        encoder.ldr_regoff(Gpr::x(8), ARG1, ACTIVE_CODE_IX, 3)?;
        encoder.br(Gpr::x(8))
    })
}

/// Labels of the BIF and NIF call fragments.
#[derive(Clone, Copy)]
struct NifFragmentLabels {
    call_nif_early: arinsal_a64::buf::Label,
    call_nif_shared: arinsal_a64::buf::Label,
    dispatch_nif: arinsal_a64::buf::Label,
    call_nif_yield_helper: arinsal_a64::buf::Label,
    call_bif_shared: arinsal_a64::buf::Label,
    dispatch_bif: arinsal_a64::buf::Label,
}

/// Runtime functions the BIF and NIF call fragments call.
#[derive(Clone, Copy)]
struct BifNifRuntime {
    beam_jit_call_nif: usize,
    beam_jit_call_bif: usize,
    erts_call_nif_early: usize,
    /// Entry of `context_switch_simplified`.
    context_switch: usize,
    /// Entry of `do_schedule`.
    do_schedule: usize,
    /// Address of `the_active_code_index`.
    the_active_code_index: usize,
}

/// Emits `call_nif_early`, `call_nif_shared`, `call_bif_shared` (each with
/// `emit_bif_nif_epilogue`), `dispatch_bif`, `dispatch_nif` and `call_nif_yield_helper`.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:721-811 (emit_call_bif_shared,
// emit_dispatch_bif), 840-952 (emit_call_nif_early, emit_call_nif_shared, emit_dispatch_nif,
// emit_call_nif_yield_helper) and 630-719 (emit_bif_nif_epilogue), OTP-29.1.1.
fn emit_nif_fragments(
    code: &mut CodeBuffer,
    labels: NifFragmentLabels,
    runtime: BifNifRuntime,
    raise_exception: arinsal_a64::buf::Label,
) -> Result<(), BufferError> {
    const ARG3: Gpr = Gpr::x(2);
    const PROCESS_I: u32 = process::I as u32;
    const PROCESS_ARITY: u16 = process::ARITY as u16;
    const PROCESS_CURRENT: u32 = process::CURRENT as u32;
    const CODE_MFA_BYTES: u16 = core::mem::size_of::<crate::bif::ErtsCodeMfa>() as u16;
    const CODE_MFA_ARITY: i16 = core::mem::offset_of!(crate::bif::ErtsCodeMfa, arity) as i16;
    // `offsetof(ErtsNativeFunc, trampoline.call_bif_nif) - offsetof(..., trampoline.info.mfa)`.
    const NATIVE_FUNC_MFA_FROM_CALL: u16 = CODE_MFA_BYTES;
    // `offsetof(ErtsNativeFunc, trampoline.dfunc) - offsetof(..., trampoline.call_bif_nif)`.
    const NATIVE_FUNC_DFUNC_FROM_CALL: u32 = crate::common::beam_asm_h::BEAM_ASM_NFUNC_SIZE as u32;
    let BifNifRuntime {
        beam_jit_call_nif,
        beam_jit_call_bif,
        erts_call_nif_early,
        context_switch,
        do_schedule,
        the_active_code_index,
    } = runtime;
    let runtime_tail = EpilogueTargets {
        context_switch,
        do_schedule,
        the_active_code_index,
    };
    let prologue = crate::common::beam_asm_h::BEAM_ASM_FUNC_PROLOGUE_SIZE;

    // call_nif_early: ARG2 = the ErtsCodeInfo behind the trampoline's `bl`; the stub's code
    // from erts_call_nif_early is the phony I. The frame pushed by the trampoline is kept.
    code.bind(labels.call_nif_early)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(1), Gpr::x(30))?;
        encoder.sub_imm(
            Gpr::x(1),
            Gpr::x(1),
            (prologue + crate::common::beam_asm_h::FUNC_INFO_BYTES) as u16,
            false,
        )
    })?;
    emit_enter_runtime(code, 6, Update::NONE)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        encoder.mov_const(Gpr::x(17), erts_call_nif_early as u64)?;
        encoder.blr(Gpr::x(17))
    })?;
    emit_leave_runtime(code, 6, Update::NONE)?;
    code.emit(|encoder| encoder.mov_reg(ARG3, Gpr::x(0)))?;
    code.b(labels.call_nif_shared)?;

    // call_nif_shared: ARG3 = I, just past an ErtsCodeInfo; reductions are checked in module
    // code, not here.
    code.bind(labels.call_nif_shared)?;
    emit_enter_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        encoder.mov_reg(Gpr::x(1), ARG3)?;
        crate::arm::beam_asm::load_x_reg_array(encoder, ARG3)?;
        encoder.ldr_uoff(Gpr::x(3), Gpr::x(1), (4 + prologue) as u32)?;
        encoder.ldr_uoff(Gpr::x(4), Gpr::x(1), (12 + prologue) as u32)?;
        encoder.ldur(Gpr::x(5), Gpr::x(1), (16 + prologue) as i16)?;
        encoder.mov_const(Gpr::x(17), beam_jit_call_nif as u64)?;
        encoder.blr(Gpr::x(17))
    })?;
    emit_bif_nif_epilogue(code, &runtime_tail, raise_exception)?;

    // call_bif_shared: ARG2 = BIF MFA, ARG3 = I (need not point past an MFA), ARG4 = the
    // function to call. "Heavy" BIFs need up-to-date `c_p->i`, `c_p->current` and
    // `c_p->arity`; reductions are checked in module code, not here.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:721-790 (emit_call_bif_shared),
    // OTP-29.1.1, without ERTS_MSACC_EXTENDED_STATES.
    code.bind(labels.call_bif_shared)?;
    code.emit(|encoder| {
        // emit_enter_runtime_frame.
        encoder.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -16)?;
        encoder.mov_reg(Gpr::x(29), Gpr::sp())?;
        encoder.str_uoff(Gpr::x(1), Gpr::x(21), PROCESS_CURRENT)?;
        // `beam_jit_call_bif` wants the arity in ARG5.
        encoder.ldr_uoff(Gpr::w(4), Gpr::x(1), CODE_MFA_ARITY as u32)?;
        encoder.strb_uoff(Gpr::w(4), Gpr::x(21), PROCESS_ARITY)?;
        encoder.str_uoff(ARG3, Gpr::x(21), PROCESS_I)
    })?;
    emit_enter_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(1))?;
        // ARG3 (I), ARG4 (func) and ARG5 (arity) are already in place.
        encoder.mov_const(Gpr::x(17), beam_jit_call_bif as u64)?;
        encoder.blr(Gpr::x(17))?;
        // emit_leave_runtime_frame.
        encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 16)
    })?;
    emit_bif_nif_epilogue(code, &runtime_tail, raise_exception)?;

    // dispatch_bif: c_p->i points into the trampoline of an ErtsNativeFunc, right after the
    // `info` structure.
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:792-811 (emit_dispatch_bif),
    // OTP-29.1.1.
    code.bind(labels.dispatch_bif)?;
    code.emit(|encoder| {
        encoder.ldr_uoff(ARG3, Gpr::x(21), PROCESS_I)?;
        encoder.sub_imm(Gpr::x(1), ARG3, NATIVE_FUNC_MFA_FROM_CALL, false)?;
        encoder.ldr_uoff(Gpr::x(3), ARG3, NATIVE_FUNC_DFUNC_FROM_CALL)
    })?;
    code.b(labels.call_bif_shared)?;

    // dispatch_nif: c_p->i points into an ErtsNativeFunc trampoline, which already has the
    // NIF call layout.
    code.bind(labels.dispatch_nif)?;
    code.emit(|encoder| encoder.ldr_uoff(ARG3, Gpr::x(21), PROCESS_I))?;
    code.b(labels.call_nif_shared)?;

    // call_nif_yield_helper: ARG3 = the function's entry.
    code.bind(labels.call_nif_yield_helper)?;
    let yield_label = code.new_label();
    code.emit(|encoder| encoder.subs_imm(Gpr::w(22), Gpr::w(22), 1, false))?;
    code.b_cond(Cond::Le, yield_label)?;
    code.b(labels.call_nif_shared)?;
    code.bind(yield_label)?;
    code.emit(|encoder| {
        encoder.ldur(Gpr::w(9), ARG3, CODE_MFA_ARITY - CODE_MFA_BYTES as i16)?;
        encoder.strb_uoff(Gpr::w(9), Gpr::x(21), PROCESS_ARITY)?;
        encoder.sub_imm(Gpr::x(9), ARG3, CODE_MFA_BYTES, false)?;
        encoder.str_uoff(Gpr::x(9), Gpr::x(21), PROCESS_CURRENT)?;
        // Yield to `dispatch` rather than `entry`, so no second frame is pushed.
        encoder.add_imm(
            ARG3,
            ARG3,
            (crate::common::beam_asm_h::BEAM_ASM_NFUNC_SIZE + 24) as u16,
            false,
        )?;
        // context_switch_simplified: `c_p->i = ARG3`.
        encoder.str_uoff(ARG3, Gpr::x(21), PROCESS_I)?;
        encoder.mov_const(Gpr::x(17), context_switch as u64)?;
        encoder.br(Gpr::x(17))
    })?;
    Ok(())
}

/// The common tail of `call_bif_shared` and `call_nif_shared`, entered with the result in
/// ARG1 inside an entered runtime: return it to the continuation on E, context-switch on a
/// trap, or raise with `c_p->current` as the BIF MFA.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:630-719 (emit_bif_nif_epilogue),
// OTP-29.1.1.
/// Where `emit_bif_nif_epilogue` continues: the scheduler entries and the code index it reloads.
struct EpilogueTargets {
    context_switch: usize,
    do_schedule: usize,
    the_active_code_index: usize,
}

fn emit_bif_nif_epilogue(
    code: &mut CodeBuffer,
    tail: &EpilogueTargets,
    raise_exception: arinsal_a64::buf::Label,
) -> Result<(), BufferError> {
    const ARG3: Gpr = Gpr::x(2);
    const PROCESS_I: u32 = process::I as u32;
    const PROCESS_FREASON: u32 = process::FREASON as u32;
    const PROCESS_FLAGS: u32 = process::FLAGS as u32;
    // `active_code_ix` (beam_asm.hpp) and SUPER_TMP.
    const ACTIVE_CODE_IX: Gpr = Gpr::x(24);
    const SUPER_TMP: Gpr = Gpr::x(17);
    // Another process may have loaded new code and notified this one through the call, so the
    // active code index is reloaded with the rest (`Update::eCodeIndex`).
    emit_leave_runtime(code, 6, RUNTIME_UPDATE)?;
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:559-568 (emit_leave_runtime,
    // `eCodeIndex`), OTP-29.1.1: keep ERTS_SAVE_CALLS_CODE_IX while saving calls.
    code.emit(|encoder| {
        encoder.mov_const(SUPER_TMP, tail.the_active_code_index as u64)?;
        encoder.ldr_uoff(Gpr::w(17), SUPER_TMP, 0)?;
        encoder.cmp_imm(
            ACTIVE_CODE_IX,
            crate::bif::ERTS_SAVE_CALLS_CODE_IX as u16,
            false,
        )?;
        encoder.csel(ACTIVE_CODE_IX, ACTIVE_CODE_IX, SUPER_TMP, Cond::Eq)
    })?;
    let check_trap = code.new_label();
    let trap = code.new_label();
    let error = code.new_label();
    code.cbz(Gpr::x(0), check_trap)?;
    // Return to the continuation the trampoline pushed.
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(25), Gpr::x(0))?;
        encoder.ldr_post(Gpr::x(30), Gpr::x(20), 8)?;
        encoder.ret(Gpr::x(30))
    })?;
    code.bind(check_trap)?;
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(9), Gpr::x(21), PROCESS_FREASON)?;
        encoder.cmp_imm(Gpr::x(9), TRAP_REASON, false)
    })?;
    code.b_cond(Cond::Ne, error)?;
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:682-693 (emit_bif_nif_epilogue,
    // "test trap to hibernate"), OTP-29.1.1: a hibernate trap clears F_HIBERNATE_SCHED and
    // schedules out through `do_schedule`.
    code.emit(|encoder| encoder.ldr_uoff(Gpr::w(9), Gpr::x(21), PROCESS_FLAGS))?;
    code.tbz(
        Gpr::x(9),
        arinsal_term::pflags::F_HIBERNATE_SCHED.trailing_zeros() as u8,
        trap,
    )?;
    code.emit(|encoder| {
        encoder.and_imm(
            Gpr::w(9),
            Gpr::w(9),
            u64::from(!arinsal_term::pflags::F_HIBERNATE_SCHED),
        )?;
        encoder.str_uoff(Gpr::w(9), Gpr::x(21), PROCESS_FLAGS)?;
        encoder.mov_const(SUPER_TMP, tail.do_schedule as u64)?;
        encoder.br(SUPER_TMP)
    })?;
    code.bind(trap)?;
    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:695-702 (emit_bif_nif_epilogue):
    // BIF_TRAP sets c_p->i, c_p->arity and c_p->current; ARG3 receives c_p->i for the
    // simplified context switch.
    code.emit(|encoder| {
        encoder.ldr_uoff(ARG3, Gpr::x(21), PROCESS_I)?;
        encoder.mov_const(SUPER_TMP, tail.context_switch as u64)?;
        encoder.br(SUPER_TMP)
    })?;
    code.bind(error)?;
    // raise_exception_shared with bif_mfa = c_p->current (set by call_bif_shared or
    // beam_jit_call_nif); the
    // exception pc is the continuation on E (erts_printable_return_address), which the raise
    // fragment reads behind its host frame.
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(9), Gpr::x(20), 0)?;
        encoder.str_uoff(Gpr::x(9), Gpr::x(19), tmp_mem_offset(6))?;
        encoder.ldr_uoff(Gpr::x(30), Gpr::x(20), 0)?;
        encoder.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -32)?;
        encoder.mov_reg(Gpr::x(29), Gpr::sp())
    })?;
    code.b(raise_exception)?;

    Ok(())
}

// Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:257-334
// (emit_i_line_breakpoint_trampoline_shared), OTP-29.1.1.
fn emit_line_breakpoint_shared(
    code: &mut CodeBuffer,
    helpers: LineBreakpointHelpers,
) -> Result<arinsal_a64::buf::Label, BufferError> {
    let after_gc = code.new_label();
    let no_handler = code.new_label();
    let cleanup = code.new_label();
    let exit = code.new_label();
    let live_slot = tmp_mem_offset(0);
    let pc_slot = tmp_mem_offset(1);
    let stack_needed_slot = tmp_mem_offset(3);
    let native_error_pc_slot = tmp_mem_offset(6);

    code.emit(|encoder| {
        // This Erlang frame keeps the call site's native continuation on E while the
        // breakpoint handler runs or yields.
        encoder.str_pre(Gpr::x(30), Gpr::x(20), -8)?;
        encoder.str_uoff(Gpr::x(8), Gpr::x(19), live_slot)?;
        encoder.sub_imm(Gpr::x(0), Gpr::x(30), 8, false)?;
        encoder.str_uoff(Gpr::x(0), Gpr::x(19), pc_slot)?;
        encoder.str_uoff(Gpr::x(0), Gpr::x(19), native_error_pc_slot)?;
        encoder.lsl_imm(Gpr::x(9), Gpr::x(8), 3)?;
        encoder.str_uoff(Gpr::x(9), Gpr::x(19), stack_needed_slot)?;
        // ARG4 = live; ARG3 = stack-needed + S_RESERVED * sizeof(Eterm) + HTOP.
        encoder.mov_reg(Gpr::x(3), Gpr::x(8))?;
        encoder.add_imm(
            Gpr::x(2),
            Gpr::x(9),
            (arinsal_term::S_RESERVED * 8) as u16,
            false,
        )?;
        encoder.add_reg(Gpr::x(2), Gpr::x(2), Gpr::x(23), Shift::Lsl, 0)?;
        encoder.cmp_reg(Gpr::x(2), Gpr::x(20), Shift::Lsl, 0)
    })?;
    code.b_cond(Cond::Ls, after_gc)?;
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:288-292
    // (`aligned_call(labels[garbage_collect])`), OTP-29.1.1: the global fragment collects, and
    // a process the collection made exit leaves through `do_schedule` from inside it.
    code.emit(|encoder| {
        encoder.mov_const(Gpr::x(17), helpers.garbage_collect as u64)?;
        encoder.blr(Gpr::x(17))
    })?;

    code.bind(after_gc)?;
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(9), Gpr::x(19), stack_needed_slot)?;
        encoder.sub_reg(Gpr::x(20), Gpr::x(20), Gpr::x(9), Shift::Lsl, 0)
    })?;

    emit_enter_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        encoder.ldr_uoff(Gpr::x(1), Gpr::x(19), pc_slot)?;
        encoder.ldr_uoff(Gpr::x(2), Gpr::x(19), live_slot)?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(3))?;
        encoder.mov_reg(Gpr::x(4), Gpr::x(20))?;
        encoder.mov_const(Gpr::x(17), helpers.prepare_call as u64)?;
        encoder.blr(Gpr::x(17))
    })?;
    emit_leave_runtime(code, 6, RUNTIME_UPDATE)?;
    code.cbz(Gpr::x(0), no_handler)?;
    code.emit(|encoder| {
        encoder.ldr_regoff(Gpr::x(14), Gpr::x(0), Gpr::x(24), 3)?;
        encoder.blr(Gpr::x(14))
    })?;
    code.bind(cleanup)?;
    emit_enter_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(0))?;
        encoder.mov_reg(Gpr::x(1), Gpr::x(20))?;
        encoder.mov_const(Gpr::x(17), helpers.cleanup as u64)?;
        encoder.blr(Gpr::x(17))
    })?;
    emit_leave_runtime(code, 6, RUNTIME_UPDATE)?;
    code.emit(|encoder| {
        encoder.lsl_imm(Gpr::x(0), Gpr::x(0), 3)?;
        encoder.add_reg(Gpr::x(20), Gpr::x(20), Gpr::x(0), Shift::Lsl, 0)
    })?;
    code.b(exit)?;

    code.bind(no_handler)?;
    code.emit(|encoder| {
        encoder.ldr_uoff(Gpr::x(9), Gpr::x(19), stack_needed_slot)?;
        encoder.add_reg(Gpr::x(20), Gpr::x(20), Gpr::x(9), Shift::Lsl, 0)
    })?;
    code.bind(exit)?;
    code.emit(|encoder| {
        encoder.ldr_post(Gpr::x(30), Gpr::x(20), 8)?;
        encoder.ret(Gpr::x(30))
    })?;

    Ok(cleanup)
}

fn tmp_mem_offset(index: usize) -> u32 {
    crate::arm::beam_asm::tmp_mem_ref(index)
}

/// [`emit_restore_and_exit`] for a host frame of `frame_bytes`.
fn emit_restore_and_exit_frame(code: &mut CodeBuffer, frame_bytes: u16) -> Result<(), BufferError> {
    code.emit(|encoder| {
        encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), frame_bytes as i16)?;
        encoder.str_uoff(Gpr::x(0), Gpr::x(19), crate::arm::beam_asm::tmp_mem_ref(3))?;
        encoder.mov_const(Gpr::x(17), arinsal_enter_native_return as *const () as u64)?;
        encoder.br(Gpr::x(17))
    })?;
    Ok(())
}

/// The beam_run_process stub: `apply/3` on X0..X2 through `apply()`, then a tail branch
/// to `Export.dispatch.addresses[active_code_ix]` (`emit_variable_apply(true)` +
/// `emit_i_apply_only`, without leaving an Erlang frame: this stub is entered with the
/// exit continuation in x30).
// Port of erts/emulator/beam/jit/arm/instr_call.cpp:205-261 (emit_variable_apply,
// emit_i_apply_only), erts/emulator/beam/beam_emu.c:693-694 (beam_run_process), OTP-29.1.1.
fn emit_run_process_fragment(
    code: &mut CodeBuffer,
    apply: usize,
    raise_exception: arinsal_a64::buf::Label,
) -> Result<(), BufferError> {
    let entry = code.new_label();
    let dispatch = code.new_label();
    code.bind(entry)?;
    // Preserve LR across `apply()`: there is no Erlang frame to restore it from.
    code.emit(|encoder| {
        encoder.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -16)?;
        encoder.mov_reg(Gpr::x(29), Gpr::sp())
    })?;
    let update = Update::HEAP_ALLOC
        .union(Update::REDUCTIONS)
        .union(Update::X_REGS);
    emit_enter_runtime(code, 3, update)?;
    code.emit(|encoder| {
        encoder.mov_reg(Gpr::x(0), Gpr::x(21))?;
        crate::arm::beam_asm::load_x_reg_array(encoder, Gpr::x(1))
    })?;
    code.adr(Gpr::x(2), entry)?;
    code.emit(|encoder| {
        encoder.mov_const(Gpr::x(3), 0)?;
        encoder.mov_const(Gpr::x(17), apply as u64)?;
        encoder.blr(Gpr::x(17))
    })?;
    emit_leave_runtime(code, 6, update)?;
    code.emit(|encoder| encoder.ldp_post(Gpr::x(29), Gpr::x(30), Gpr::sp(), 16))?;
    // A failed apply raised (current = erlang:apply/3), with the caller's continuation as the
    // exception pc and the host frame the raise fragment pops, as the export trampoline does.
    code.cbnz(Gpr::x(0), dispatch)?;
    code.emit(|encoder| {
        encoder.str_pre(Gpr::x(30), Gpr::x(20), -8)?;
        encoder.stp_pre(Gpr::x(29), Gpr::x(30), Gpr::sp(), -32)?;
        encoder.mov_reg(Gpr::x(29), Gpr::sp())
    })?;
    code.b(raise_exception)?;
    code.bind(dispatch)?;
    code.emit(|encoder| {
        encoder.ldr_regoff(Gpr::x(14), Gpr::x(0), Gpr::x(24), 3)?;
        encoder.br(Gpr::x(14))
    })?;
    Ok(())
}
