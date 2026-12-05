//! Link-time references to the BIF entries used by BeamAsm.
//! Port of erts/emulator/beam/erl_bif_table.h and export.h, OTP-29.1.1.

#[cfg(target_arch = "x86_64")]
use arinsal_beamasm::beam_asm_module::BeamModuleAssembler;
#[cfg(target_arch = "aarch64")]
use arinsal_beamasm::module::BeamModuleAssembler;

pub(crate) fn emit_with_file<R>(
    assembler: &mut BeamModuleAssembler,
    file: &arinsal_beamops::BeamFileLiterals,
    emit: impl FnOnce(&mut BeamModuleAssembler) -> R,
) -> R {
    // SAFETY: both emitters mutate the assembler in place while producing a single instruction.
    unsafe { assembler.with_beam_file(file, emit) }
}

mod bif {
    use arinsal_beamops::BifImport;
    use arinsal_spec::erl_bif_table::{BIF_SEND_2, BIF_SIZE, Bif, BifEntry};
    use arinsal_term::{Atom, ExportEntry, NativeAbi};
    use std::num::NonZeroUsize;
    use std::sync::OnceLock;

    // SAFETY: the VM defines these symbols with the same types and initializes the hidden
    // exports during erl_init, before a module can be prepared.
    unsafe extern "Rust" {
        safe fn erts_active_export_entry(mfa: (Atom, Atom, u32)) -> Option<&'static ExportEntry>;
        static bif_table: [BifEntry; BIF_SIZE];
        static bif_trap_exports__: [OnceLock<ExportEntry>; BIF_SIZE];
    }

    // SAFETY: the bif.c port defines send_2 with the same ABI. Emitters take its address.
    unsafe extern "C" {
        safe fn send_2(c_p: *mut NativeAbi, reg: *mut u64, i: u64) -> u64;
    }

    // Port of erts/emulator/beam/jit/x86/instr_bif.cpp:912-927 (emit_call_bif_mfa), OTP-29.1.1.
    pub(crate) fn bif_mfa(module: u32, function: u32, arity: u32) -> Result<usize, String> {
        active_bif_import((Atom(module), Atom(function), arity))
            .and_then(|bif| bif.function)
            .map(NonZeroUsize::get)
            .ok_or_else(|| format!("no body for BIF {module}:{function}/{arity}"))
    }

    // Port of erts/emulator/beam/jit/asm_load.c:168-193 (beam_load_prepare_emit), OTP-29.1.1.
    pub(crate) fn active_bif_import(mfa: (Atom, Atom, u32)) -> Option<BifImport> {
        let number = u16::try_from(erts_active_export_entry(mfa)?.bif_number()).ok()?;
        // SAFETY: the linker supplies the immutable BIF table whose indices are installed on exports.
        let table = unsafe { &bif_table };
        Some(BifImport {
            number,
            function: NonZeroUsize::new(table[usize::from(number)].f as usize),
        })
    }

    // Port of erts/emulator/beam/jit/x86/instr_bif.cpp:687-705 (emit_send), OTP-29.1.1.
    pub(crate) fn send_target() -> (usize, usize) {
        // SAFETY: the linker supplies the trap export array initialized before emission.
        let export = unsafe { &bif_trap_exports__[BIF_SEND_2] }
            .get()
            .expect("send trap export initialized before loading code");
        (std::ptr::from_ref(export) as usize, send_2 as Bif as usize)
    }
}

pub(crate) use bif::{active_bif_import, bif_mfa, send_target};

// Port of erts/emulator/beam/jit/arm/instr_common.cpp, OTP-29.1.1. The module
// assembler embeds the addresses of these runtime functions.
#[cfg(target_arch = "aarch64")]
unsafe extern "C" {
    pub(crate) fn erts_pd_hash_get(c_p: *mut arinsal_beamasm::ProcessHeader, key: u64) -> u64;
    pub(crate) fn raw_raise(
        trace: u64,
        class: u64,
        value: u64,
        c_p: *mut arinsal_beamasm::ProcessHeader,
    ) -> i32;
    pub(crate) fn build_stacktrace(c_p: *mut arinsal_beamasm::ProcessHeader, trace: u64) -> u64;
    pub(crate) fn big_to_double(term: u64, result: *mut f64) -> i32;
}
