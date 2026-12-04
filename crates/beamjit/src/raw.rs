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

#[cfg(target_arch = "x86_64")]
mod bif {
    use arinsal_term::{Atom, ExportEntry, NativeAbi};
    use std::sync::OnceLock;

    const BIF_SIZE: usize = arinsal_spec::BIFS.len();
    type Bif = extern "C" fn(*mut NativeAbi, *mut u64, u64) -> u64;

    // SAFETY: the VM defines these symbols with the same types and initializes the hidden
    // exports during erl_init, before a module can be prepared.
    unsafe extern "Rust" {
        safe fn erts_active_export_entry(mfa: (Atom, Atom, u32)) -> Option<&'static ExportEntry>;
        static bif_table: [Option<Bif>; BIF_SIZE];
        static bif_trap_exports__: [OnceLock<ExportEntry>; BIF_SIZE];
    }

    // SAFETY: the bif.c port defines send_2 with the same ABI. Emitters take its address.
    unsafe extern "C" {
        safe fn send_2(c_p: *mut NativeAbi, reg: *mut u64, i: u64) -> u64;
    }

    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:819-837 (emit_call_bif_mfa), OTP-29.1.1.
    pub(crate) fn bif_mfa(module: u32, function: u32, arity: u32) -> Result<usize, String> {
        let mfa = (Atom(module), Atom(function), arity);
        let bif_number = erts_active_export_entry(mfa)
            .and_then(|export| usize::try_from(export.bif_number()).ok())
            .ok_or_else(|| format!("no active BIF for {module}:{function}/{arity}"))?;
        // SAFETY: the linker supplies the immutable BIF table whose indices are installed on exports.
        let table = unsafe { &bif_table };
        table[bif_number]
            .map(|bif| bif as usize)
            .ok_or_else(|| format!("no body for BIF {module}:{function}/{arity}"))
    }

    // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:612-624 (emit_send), OTP-29.1.1.
    pub(crate) fn send_target() -> (usize, usize) {
        const BIF_SEND_2: usize = 235;
        // SAFETY: the linker supplies the trap export array initialized before emission.
        let export = unsafe { &bif_trap_exports__[BIF_SEND_2] }
            .get()
            .expect("send trap export initialized before loading code");
        (std::ptr::from_ref(export) as usize, send_2 as Bif as usize)
    }
}

#[cfg(target_arch = "x86_64")]
pub(crate) use bif::{bif_mfa, send_target};
