//! Loading and registration for the incremental BeamAsm compiler: the export entries and
//! dispatch targets every backend shares. The backend's own module environment lives in
//! `arm` (jit/arm); the code pointers of the global code in [`crate::beam_jit_main`].
//! Port of erts/emulator/beam/jit/asm_load.c, OTP-29.1.1.

// Port of erts/emulator/beam/export.c:59-72 (export_hash, export_cmp), OTP-29.1.1: exports
// are keyed by their module and function atoms.
type Mfa = (arinsal_term::Atom, arinsal_term::Atom, u32);

#[cfg(test)]
mod export_entry_tests {
    use arinsal_term::global_atoms;

    #[test]
    fn export_object_has_its_shared_lambda_before_publication() {
        arinsal_difftest::start_test_allocators();
        crate::beam_jit_main::beamasm_init();
        let module = global_atoms()
            .intern("export_lambda_creation_test")
            .unwrap();
        let function = global_atoms().intern("target").unwrap();
        let export = crate::export::erts_export_get_or_make_stub(module, function, 1);

        let lambda = export.lambda.load(std::sync::atomic::Ordering::Acquire);
        assert!(lambda != 0);
    }
}

/// Export descriptor returned by the native line-breakpoint prepare helper.
// Port of erts/emulator/beam/beam_bp.c:1828-1830
// (erts_line_breakpoint_hit__prepare_call), OTP-29.1.1.
pub(crate) fn line_breakpoint_export() -> Option<&'static arinsal_term::ExportEntry> {
    let mfa = crate::export::export_template((
        arinsal_term::atoms::ERTS_INTERNAL,
        arinsal_term::atoms::BREAKPOINT,
        4,
    ));
    crate::export::find_function(&mfa, crate::code_ix::erts_active_code_ix())
}

/// `stp->bif_imports[i]->f` of every import of the module being prepared: the BIF function of
/// the import's export in the active export table, zero when it has no BIF number. The
/// prepare only reads the table; the imports' exports are made by the finalize
/// (`erts_export_put` of [`publish_module`]).
// Port of erts/emulator/beam/jit/asm_load.c:168-193 (beam_load_prepare_emit: `bif_imports`
// from `erts_active_export_entry(...)->bif_number`), OTP-29.1.1.
fn bif_imports(module: &arinsal_loader::Module) -> Vec<usize> {
    module
        .imports
        .iter()
        .map(|import| {
            let mfa = (
                import.module_atom,
                import.function_atom,
                u32::from(import.arity),
            );
            crate::export::active_export_entry(mfa)
                .map_or(0, |export| crate::bif_table::function(export.bif_number()))
        })
        .collect()
}

/// `bif_table[bif_number].f`; the index is the number installed on the export for this BIF.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:820-838 and
// erts/emulator/beam/jit/x86/instr_bif.cpp:912, OTP-29.1.1.
pub(crate) fn bif_function(bif_number: i32) -> Result<u64, String> {
    let function = crate::bif_table::function(bif_number);
    (function != 0)
        .then_some(function as u64)
        .ok_or_else(|| format!("no BIF function at index {bif_number}"))
}

/// `Export.bif_number` from the active export for the MFA used by `call_bif_mfa`.
// Port of erts/emulator/beam/jit/arm/instr_bif.cpp:820-838 and
// erts/emulator/beam/jit/x86/instr_bif.cpp:912-927 (`emit_call_bif_mfa`), OTP-29.1.1.
pub(crate) fn bif_export_number(module: u32, function: u32, arity: u32) -> Result<i32, String> {
    let mfa = (
        arinsal_term::Atom(module),
        arinsal_term::Atom(function),
        arity,
    );
    let export = crate::export::active_export_entry(mfa)
        .ok_or_else(|| format!("no active export for {module}:{function}/{arity}"))?;
    let bif_number = export.bif_number();
    if bif_number == -1 {
        return Err(format!(
            "active export for {module}:{function}/{arity} has no BIF number"
        ));
    }
    Ok(bif_number)
}

// Port of erts/emulator/beam/erl_fun.c:270-296 (erts_fun_entry_put), OTP-29.1.1.
fn put_lambda(
    module: arinsal_term::Atom,
    uniq: [u8; 16],
    index: u32,
    lambda: &arinsal_beam::Lambda,
) -> &'static arinsal_term::FunEntry {
    crate::erl_fun::table().upsert(&arinsal_term::FunEntry {
        dispatch_target: Default::default(),
        pend_purge_address: Default::default(),
        module,
        arity: (lambda.arity - lambda.num_free) as u8,
        index: lambda.index,
        uniq,
        old_uniq: lambda.old_uniq,
        old_index: index,
        pid: arinsal_term::Term::pid(0, 0).expect("initial process pid fits"),
        dispatch: Default::default(),
        dispatch_epoch: Default::default(),
    })
}

// Port of erts/emulator/beam/generators.tab (MakeLiteralFun), OTP-29.1.1.
fn lambda_literal<'a>(
    literals: &'a mut [Option<u64>],
    beam: &arinsal_beam::BeamFile,
    index: u32,
) -> Result<(&'a mut Option<u64>, u8), String> {
    let index = index as usize;
    let lambda = beam
        .lambdas
        .get(index)
        .filter(|lambda| lambda.num_free == 0)
        .ok_or_else(|| format!("lambda {index} has no fun without free variables"))?;
    let arity = u8::try_from(lambda.arity).map_err(|_| format!("lambda {index} arity"))?;
    Ok((&mut literals[index], arity))
}

mod raw;

#[cfg(target_arch = "x86_64")]
mod x86;
#[cfg(target_arch = "x86_64")]
pub(crate) use x86::*;

#[cfg(target_arch = "aarch64")]
mod arm;
#[cfg(target_arch = "aarch64")]
pub(crate) use arm::*;
