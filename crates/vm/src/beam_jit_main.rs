//! Port of erts/emulator/beam/jit/beam_jit_main.cpp (the code pointers of beam_common.h and
//! `beamasm_init`), OTP-29.1.1: the arch-neutral addresses the emulator enters the JIT's
//! shared code through. `beamasm_init` of the target backend (jit/arm or jit/x86, chosen at
//! build time) fills them once, before `init_emulator` installs the BIF exports; the rest of
//! the VM reads them and never names a backend item.

use arinsal_term::ErtsCodePtr;
use arinsal_thr_progress::InitOnceStatic;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

/// `BEAMASM_PERF_DUMP`: `+JPperf dump`.
// Port of erts/emulator/beam/jit/beam_asm.h:41-50 (enum beamasm_perf_flags), OTP-29.1.1.
pub(crate) const BEAMASM_PERF_DUMP: u32 = 1 << 0;
/// `BEAMASM_PERF_MAP`: `+JPperf map`.
pub(crate) const BEAMASM_PERF_MAP: u32 = 1 << 1;
/// `BEAMASM_PERF_FP`: `+JPperf fp` (`ERTS_FRAME_LAYOUT_FP_RA` on Linux).
pub(crate) const BEAMASM_PERF_FP: u32 = 1 << 2;
/// `BEAMASM_PERF_ENABLED`: `+JPperf true`.
pub(crate) const BEAMASM_PERF_ENABLED: u32 = BEAMASM_PERF_DUMP | BEAMASM_PERF_MAP | BEAMASM_PERF_FP;

// Port of erts/emulator/beam/jit/beam_jit_main.cpp (erts_jit_perf_support, erts_jit_single_map,
// etrs_jit_perf_directory), OTP-29.1.1: set by erl_start's `-JP` and `-JM` switches.
pub(crate) static ERTS_JIT_PERF_SUPPORT: AtomicU32 = AtomicU32::new(0);
pub(crate) static ERTS_JIT_SINGLE_MAP: AtomicBool = AtomicBool::new(false);
pub(crate) const PERF_DIRECTORY_SIZE: usize = libc::PATH_MAX as usize;
pub(crate) const DEFAULT_PERF_DIRECTORY: [u8; PERF_DIRECTORY_SIZE] = {
    let mut path = [0; PERF_DIRECTORY_SIZE];
    path[0] = b'/';
    path[1] = b't';
    path[2] = b'm';
    path[3] = b'p';
    path
};
static ETRS_JIT_PERF_DIRECTORY: InitOnceStatic<[u8; PERF_DIRECTORY_SIZE]> =
    InitOnceStatic::with_value(DEFAULT_PERF_DIRECTORY);

/// Publish the directory chosen by `erl_start` before JIT metadata initialization.
pub(crate) fn set_etrs_jit_perf_directory(directory: [u8; PERF_DIRECTORY_SIZE]) {
    ETRS_JIT_PERF_DIRECTORY.init(directory);
}

/// `etrs_jit_perf_directory`, `/tmp` unless `+JPperfdirectory` set it.
pub(crate) fn etrs_jit_perf_directory() -> &'static OsStr {
    let directory = ETRS_JIT_PERF_DIRECTORY.get();
    let end = directory.iter().position(|byte| *byte == 0).unwrap();
    OsStr::from_bytes(&directory[..end])
}

// Port of erts/emulator/beam/jit/beam_jit_main.cpp:56-65 (the `ErtsCodePtr` globals declared
// in beam_common.h:280-289), OTP-29.1.1. Written once by `beamasm_init` before any code index
// exists; every reader reaches them through the code indexes created after it.
static BEAM_RUN_PROCESS: AtomicUsize = AtomicUsize::new(0);
static BEAM_NORMAL_EXIT: AtomicUsize = AtomicUsize::new(0);
static BEAM_EXPORT_TRAMPOLINE: AtomicUsize = AtomicUsize::new(0);
static BEAM_SAVE_CALLS_EXPORT: AtomicUsize = AtomicUsize::new(0);
static BEAM_SAVE_CALLS_FUN: AtomicUsize = AtomicUsize::new(0);
static BEAM_UNLOADED_FUN: AtomicUsize = AtomicUsize::new(0);
static BEAM_I_LINE_BREAKPOINT_CLEANUP: AtomicUsize = AtomicUsize::new(0);
static BEAM_EXIT: AtomicUsize = AtomicUsize::new(0);
static BEAM_BIF_EXPORT_TRAP: AtomicUsize = AtomicUsize::new(0);
static BEAM_EXCEPTION_TRACE: AtomicUsize = AtomicUsize::new(0);
static BEAM_RETURN_TRACE: AtomicUsize = AtomicUsize::new(0);
static BEAM_RETURN_TO_TRACE: AtomicUsize = AtomicUsize::new(0);
static BEAM_CALL_TRACE_RETURN: AtomicUsize = AtomicUsize::new(0);
static BEAM_CONTINUE_EXIT: AtomicUsize = AtomicUsize::new(0);

/// The code pointers `beamasm_init` of a backend publishes (beam_jit_main.cpp:373-397).
pub(crate) struct BeamCodePtrs {
    /// `beam_run_process`.
    pub(crate) run_process: usize,
    /// `beam_normal_exit`.
    pub(crate) normal_exit: usize,
    /// `beam_continue_exit`.
    pub(crate) continue_exit: usize,
    /// `beam_export_trampoline`.
    pub(crate) export_trampoline: usize,
    /// `beam_save_calls_export`.
    pub(crate) save_calls_export: usize,
    /// `beam_save_calls_fun`.
    pub(crate) save_calls_fun: usize,
    /// `beam_unloaded_fun`.
    pub(crate) unloaded_fun: usize,
    /// `beam_i_line_breakpoint_cleanup`.
    pub(crate) i_line_breakpoint_cleanup: usize,
    /// `beam_exit`.
    pub(crate) exit: usize,
    /// `beam_bif_export_trap`.
    pub(crate) bif_export_trap: usize,
    /// `beam_exception_trace`.
    pub(crate) exception_trace: usize,
    /// `beam_return_trace`.
    pub(crate) return_trace: usize,
    /// `beam_return_to_trace`.
    pub(crate) return_to_trace: usize,
    /// `beam_call_trace_return`.
    pub(crate) call_trace_return: usize,
}

/// Stores the code pointers of the backend's global code.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:373-397 (beamasm_init: the
// `beam_* = bga->get_*()` assignments), OTP-29.1.1.
pub(crate) fn publish(ptrs: &BeamCodePtrs) {
    BEAM_RUN_PROCESS.store(ptrs.run_process, Ordering::Relaxed);
    // erl_create_process puts `make_cp(beam_normal_exit)` at every stack bottom.
    assert_ne!(ptrs.normal_exit, 0, "beamasm_init: beam_normal_exit");
    BEAM_NORMAL_EXIT.store(ptrs.normal_exit, Ordering::Relaxed);
    assert_ne!(ptrs.continue_exit, 0, "beamasm_init: beam_continue_exit");
    BEAM_CONTINUE_EXIT.store(ptrs.continue_exit, Ordering::Relaxed);
    BEAM_EXPORT_TRAMPOLINE.store(ptrs.export_trampoline, Ordering::Relaxed);
    BEAM_SAVE_CALLS_EXPORT.store(ptrs.save_calls_export, Ordering::Relaxed);
    BEAM_SAVE_CALLS_FUN.store(ptrs.save_calls_fun, Ordering::Relaxed);
    BEAM_UNLOADED_FUN.store(ptrs.unloaded_fun, Ordering::Relaxed);
    BEAM_I_LINE_BREAKPOINT_CLEANUP.store(ptrs.i_line_breakpoint_cleanup, Ordering::Relaxed);
    // `c_p->i == beam_exit` identifies an exiting process: never the null `i`.
    assert_ne!(ptrs.exit, 0, "beamasm_init: beam_exit");
    BEAM_EXIT.store(ptrs.exit, Ordering::Relaxed);
    // `ERTS_BIF_PREP_TRAP` points `c_p->i` here: never the null `i`.
    assert_ne!(
        ptrs.bif_export_trap, 0,
        "beamasm_init: beam_bif_export_trap"
    );
    BEAM_BIF_EXPORT_TRAP.store(ptrs.bif_export_trap, Ordering::Relaxed);
    assert_ne!(
        ptrs.exception_trace, 0,
        "beamasm_init: beam_exception_trace"
    );
    assert_ne!(ptrs.return_trace, 0, "beamasm_init: beam_return_trace");
    assert_ne!(
        ptrs.return_to_trace, 0,
        "beamasm_init: beam_return_to_trace"
    );
    assert_ne!(
        ptrs.call_trace_return, 0,
        "beamasm_init: beam_call_trace_return"
    );
    BEAM_EXCEPTION_TRACE.store(ptrs.exception_trace, Ordering::Relaxed);
    BEAM_RETURN_TRACE.store(ptrs.return_trace, Ordering::Relaxed);
    BEAM_RETURN_TO_TRACE.store(ptrs.return_to_trace, Ordering::Relaxed);
    BEAM_CALL_TRACE_RETURN.store(ptrs.call_trace_return, Ordering::Relaxed);
    arinsal_term::set_fun_dispatch_fragments(ptrs.unloaded_fun, ptrs.save_calls_fun);
}

/// `beam_run_process`: where a process scheduled in for the first time enters `apply/3`.
pub(crate) fn beam_run_process() -> ErtsCodePtr {
    ErtsCodePtr::from_addr(BEAM_RUN_PROCESS.load(Ordering::Relaxed))
}

/// `beam_continue_exit`: where a process whose exit yielded (`p->u.terminate`) resumes; it
/// calls `erts_continue_exit_process` and goes to `do_schedule`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:59 (beam_continue_exit), OTP-29.1.1.
pub(crate) fn beam_continue_exit() -> ErtsCodePtr {
    ErtsCodePtr::from_addr(BEAM_CONTINUE_EXIT.load(Ordering::Relaxed))
}

/// `beam_normal_exit`: the continuation pointer at the bottom of every process stack
/// (erl_create_process, erts_hibernate); returning to it exits the process with `normal`.
pub(crate) fn beam_normal_exit() -> ErtsCodePtr {
    ErtsCodePtr::from_addr(BEAM_NORMAL_EXIT.load(Ordering::Relaxed))
}

/// `beam_export_trampoline`: the address of an export without code.
pub(crate) fn beam_export_trampoline() -> usize {
    BEAM_EXPORT_TRAMPOLINE.load(Ordering::Relaxed)
}

/// `beam_save_calls_export`: the address of every export in the save-calls code index.
pub(crate) fn beam_save_calls_export() -> usize {
    BEAM_SAVE_CALLS_EXPORT.load(Ordering::Relaxed)
}

/// `beam_i_line_breakpoint_cleanup`: the return address of a line breakpoint hit.
pub(crate) fn beam_i_line_breakpoint_cleanup() -> ErtsCodePtr {
    ErtsCodePtr::from_addr(BEAM_I_LINE_BREAKPOINT_CLEANUP.load(Ordering::Relaxed))
}

/// `beam_exit`: where a process that `erts_set_self_exiting` made exiting continues; it
/// terminates through `handle_error` with its catches killed.
pub(crate) fn beam_exit() -> ErtsCodePtr {
    ErtsCodePtr::from_addr(BEAM_EXIT.load(Ordering::Relaxed))
}

/// `beam_bif_export_trap`: where `ERTS_BIF_PREP_TRAP` leaves a trapping process; on
/// schedule-in it calls the trap export named by `c_p->current`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:60,393 (beam_bif_export_trap), OTP-29.1.1.
pub(crate) fn beam_bif_export_trap() -> ErtsCodePtr {
    ErtsCodePtr::from_addr(BEAM_BIF_EXPORT_TRAP.load(Ordering::Relaxed))
}

/// `beam_exception_trace`: the CP of an exception_trace frame (`op_return_trace`).
pub(crate) fn beam_exception_trace() -> ErtsCodePtr {
    ErtsCodePtr::from_addr(BEAM_EXCEPTION_TRACE.load(Ordering::Relaxed))
}

/// `beam_return_trace`: the CP of a return_trace frame (`op_return_trace`).
pub(crate) fn beam_return_trace() -> ErtsCodePtr {
    ErtsCodePtr::from_addr(BEAM_RETURN_TRACE.load(Ordering::Relaxed))
}

/// `beam_return_to_trace`: the CP of a return_to frame (`op_i_return_to_trace`).
pub(crate) fn beam_return_to_trace() -> ErtsCodePtr {
    ErtsCodePtr::from_addr(BEAM_RETURN_TO_TRACE.load(Ordering::Relaxed))
}

/// `beam_call_trace_return`: the CP of a call time/memory frame (`op_i_call_trace_return`).
pub(crate) fn beam_call_trace_return() -> ErtsCodePtr {
    ErtsCodePtr::from_addr(BEAM_CALL_TRACE_RETURN.load(Ordering::Relaxed))
}

/// `beamasm_init()`: the global code of the backend, generated once per OS process.
///
/// erts runs `beamasm_init` (erl_init.c:292) before `init_emulator` installs the BIF exports
/// (erl_init.c:296): every export entry starts at the trampoline. A node's code indexes are
/// created only after this returns.
// Port of erts/emulator/beam/erl_init.c:292-296 (erl_init: beamasm_init before
// init_emulator) and jit/beam_jit_main.cpp:243-397 (beamasm_init), OTP-29.1.1.
pub(crate) fn beamasm_init() {
    crate::beam_jit_metadata::beamasm_metadata_early_init();
    #[cfg(target_arch = "aarch64")]
    arinsal_a64::exec::init_cache_info();
    arinsal_asmjit::init_allocator(pick_allocator());
    #[cfg(target_arch = "aarch64")]
    crate::beamasm_integration::beamasm_init();
    #[cfg(target_arch = "x86_64")]
    x86::beamasm_init();
}

// Port of erts/emulator/beam/jit/beam_jit_main.cpp (create_allocator), OTP-29.1.1.
fn create_allocator(dual_mapping: bool) -> (Option<arinsal_asmjit::JitAllocator>, bool) {
    let Ok(allocator) = arinsal_asmjit::JitAllocator::new(dual_mapping) else {
        return (None, false);
    };
    let Ok(span) = allocator.alloc(1) else {
        return (None, false);
    };
    let single_mapped = span.rx() == span.rw();
    drop(span);
    (Some(allocator), single_mapped)
}

// Port of erts/emulator/beam/jit/beam_jit_main.cpp (pick_allocator), OTP-29.1.1.
fn pick_allocator() -> arinsal_asmjit::JitAllocator {
    use arinsal_term::{ExitMode, erts_exit};

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    ERTS_JIT_SINGLE_MAP.store(true, Ordering::Relaxed);
    #[cfg(target_os = "linux")]
    if ERTS_JIT_PERF_SUPPORT.load(Ordering::Relaxed) & BEAMASM_PERF_ENABLED != 0 {
        ERTS_JIT_SINGLE_MAP.store(true, Ordering::Relaxed);
    }
    let single_map = ERTS_JIT_SINGLE_MAP.load(Ordering::Relaxed);
    let (mut allocator, mut single_mapped) = (None, false);
    if !single_map {
        (allocator, single_mapped) = create_allocator(true);
    }
    if allocator.is_none() {
        (allocator, single_mapped) = create_allocator(false);
    }
    if single_map && !single_mapped {
        erts_exit(
            ExitMode::Abort,
            "beam/jit/beam_jit_main.cpp:232:pick_allocator(): Internal error: jit: Failed to allocate executable+writable memory. Either allow this or disable both the '+JPperf' and '+JMsingle' options.",
        );
    }
    allocator.unwrap_or_else(|| {
        erts_exit(
            ExitMode::Abort,
            "beam/jit/beam_jit_main.cpp:238:pick_allocator(): Internal error: jit: Cannot allocate executable memory. Use the interpreter instead.",
        )
    })
}

/// `init_emulator`: installs the BIF exports and their hidden trap exports after `beamasm_init`.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:117-153, 409-411 (install_bifs, init_emulator),
// OTP-29.1.1.
pub(crate) fn init_emulator() {
    install_bifs();
}

// Port of erts/emulator/beam/jit/beam_jit_main.cpp:117-153 (install_bifs), OTP-29.1.1.
fn install_bifs() {
    debug_assert_ne!(beam_export_trampoline(), 0);
    debug_assert_ne!(beam_save_calls_export(), 0);
    for (number, bif) in crate::bif_table::BIF_TABLE.iter().enumerate() {
        let ep = crate::export::erts_export_put(bif.mfa());
        ep.set_bif_number(number as i32);
        for ix in 0..crate::code_ix::ERTS_NUM_CODE_IX {
            crate::export::activate_export_trampoline(ep, ix);
        }
        crate::bif_table::init_trap_export(number, bif);
    }
}

/// Emits the `ErtsCodeInfo`, breakpoint trampoline and `call_nif normal_fptr lib dirty_fptr`
/// of a NIF stub for the function of `info` into `buff` (`ErtsNifBeamStub.info` followed by
/// `.code`).
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:542-574 (beamasm_emit_call_nif),
// OTP-29.1.1.
pub(crate) fn beamasm_emit_call_nif(
    info: &arinsal_beamasm::common::beam_asm_h::ErtsCodeInfo,
    (normal_fptr, lib, dirty_fptr): (usize, usize, usize),
    buff: &mut [u8; arinsal_beamasm::common::beam_asm_h::FUNC_INFO_BYTES
             + arinsal_beamasm::common::beam_asm_h::NIF_STUB_CODE_BYTES],
) {
    #[cfg(target_arch = "aarch64")]
    {
        let bga = crate::beamasm_integration::bga();
        arinsal_beamasm::module::beamasm_emit_call_nif(
            info,
            normal_fptr as u64,
            lib as u64,
            dirty_fptr as u64,
            bga,
            buff,
        );
    }
    #[cfg(target_arch = "x86_64")]
    {
        bga()
            .bga
            .beamasm_emit_call_nif(info, normal_fptr, lib, dirty_fptr, buff);
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) use x86::bga;

/// `bga` of the running node, for the tier-2 compiler and the tests that drive the real
/// `load_code` of a module (`tests/beamasm/x86_module_dump.rs`).
#[doc(hidden)]
pub fn erts_bga() -> &'static arinsal_beamjit::BeamJit {
    #[cfg(target_arch = "x86_64")]
    {
        bga()
    }
    #[cfg(target_arch = "aarch64")]
    {
        crate::beamasm_integration::bga()
    }
}
#[cfg(target_arch = "x86_64")]
pub(crate) use x86::process_main_ptr;

/// `bga->get_process_main()` on the AArch64 backend.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:413-418 (process_main), OTP-29.1.1.
#[cfg(target_arch = "aarch64")]
pub(crate) fn process_main_ptr() -> usize {
    crate::beamasm_integration::process_main_ptr()
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use arinsal_beamasm::beam_asm_global::{GlobalLabels, ProcessOffsets};
    use arinsal_thr_progress::InitOnceStatic;

    /// `static BeamGlobalAssembler *bga` of beam_jit_main.cpp:49, with the executable memory
    /// of its code.
    static BGA: InitOnceStatic<arinsal_beamjit::BeamAsm> = InitOnceStatic::new();

    /// `bga` once `beamasm_init` has run: every module assembler resolves its fragment calls
    /// against it.
    pub(crate) fn bga() -> &'static arinsal_beamjit::BeamAsm {
        BGA.get()
    }

    // Port of erts/emulator/beam/jit/beam_jit_main.cpp:243-397 (beamasm_init), OTP-29.1.1.
    pub(super) fn beamasm_init() {
        let jit = {
            use std::sync::atomic::Ordering;
            #[cfg(target_os = "linux")]
            let frame_layout = if (super::ERTS_JIT_PERF_SUPPORT.load(Ordering::Relaxed)
                & super::BEAMASM_PERF_FP)
                != 0
            {
                arinsal_beamasm::beam_asm::FrameLayout::FpRa
            } else {
                arinsal_beamasm::beam_asm::FrameLayout::Ra
            };
            #[cfg(not(target_os = "linux"))]
            let frame_layout = arinsal_beamasm::beam_asm::FrameLayout::Ra;
            let jit = arinsal_beamjit::beamasm_init(
                ProcessOffsets {
                    state: crate::PROCESS_STATE_OFFSET as u32,
                    sig_qs_save: crate::PROCESS_SIGQ_SAVE_OFFSET as u32,
                    message_term: crate::ERTS_MESSAGE_TERM_OFFSET as u32,
                    def_arg_reg5: crate::PROCESS_DEF_ARG_REG5_OFFSET as u32,
                },
                arinsal_beamops::ERTS_JIT_ASM_DUMP.load(std::sync::atomic::Ordering::Relaxed),
                frame_layout,
            );
            // Port of erts/emulator/beam/jit/x86/beam_asm_global.cpp:86
            // (beamasm_metadata_insert("global", ...)) and beam_jit_main.cpp:374
            // (bma->register_metadata(code_hdr_ro)), OTP-29.1.1.
            let global_ranges = jit.bga.metadata_ranges();
            crate::beam_jit_metadata::beamasm_metadata_insert_global(&global_ranges);
            crate::beam_jit_metadata::beamasm_register_metadata(
                jit.stub_module,
                jit.stub_hdr,
                jit.stub_size,
                || jit.stub_end,
            );
            BGA.init(jit);
            BGA.get()
        };
        let get = |label| jit.bga.get_ptr(label).unwrap_or(0);
        super::publish(&super::BeamCodePtrs {
            // `beam_run_process` is code of the `erts_beamasm` stub module, which
            // beamasm_init emits after `bga` (beam_jit_main.cpp:327-381).
            run_process: jit.stubs.run_process,
            normal_exit: jit.stubs.normal_exit,
            // `beam_continue_exit` is the `continue_exit/0` stub of `erts_beamasm`
            // (beam_jit_main.cpp:327-381).
            continue_exit: jit.stubs.continue_exit,
            export_trampoline: get(GlobalLabels::ExportTrampoline),
            save_calls_export: get(GlobalLabels::DispatchSaveCallsExport),
            save_calls_fun: get(GlobalLabels::DispatchSaveCallsFun),
            unloaded_fun: get(GlobalLabels::UnloadedFun),
            i_line_breakpoint_cleanup: get(GlobalLabels::ILineBreakpointCleanup),
            // `beam_exit = (ErtsCodePtr)bga->get_process_exit()` (beam_jit_main.cpp:395).
            exit: get(GlobalLabels::ProcessExit),
            // `beam_bif_export_trap = (ErtsCodePtr)bga->get_bif_export_trap()`
            // (beam_jit_main.cpp:393).
            bif_export_trap: get(GlobalLabels::BifExportTrap),
            // Port of beam_jit_main.cpp:377-381 (`*op.target = bma->getCode(op.operand)`).
            exception_trace: jit.stubs.exception_trace,
            return_trace: jit.stubs.return_trace,
            return_to_trace: jit.stubs.return_to_trace,
            call_trace_return: jit.stubs.call_trace_return,
        });
    }

    /// `bga->get_process_main()`: the generated scheduler loop `void
    /// process_main(ErtsSchedulerData *esdp)` (called with `&esdp->registers`).
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp:413-418 (process_main), OTP-29.1.1.
    pub(crate) fn process_main_ptr() -> usize {
        bga()
            .bga
            .get_ptr(GlobalLabels::ProcessMain)
            .expect("beamasm_init emits process_main")
    }
}
