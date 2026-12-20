//! `BeamModuleAssembler::beam`, the file it is currently emitting.
//! Port of erts/emulator/beam/jit/{arm,x86}/beam_asm_module.cpp, OTP-29.1.1.

use crate::common::types::ArgType;
#[cfg(all(test, target_arch = "x86_64"))]
use crate::x86::beam_asm_module::BeamModuleAssembler;
use arinsal_beam::{BeamFile, BeamFileLambdaEntry};

/// `BeamModuleAssembler::beam`: the file the module assembler emits, set once by its
/// constructor; null for the `erts_beamasm` module, which has no file.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BeamFileRef(usize);

impl BeamFileRef {
    /// `this->beam = file`.
    ///
    /// # Safety
    /// `file` stays at its address and alive for as long as an assembler holding the result
    /// emits: erts' `stp->beam`, inside the loader state's own block, which
    /// `beam_load_prepared_dtor` frees only after `beamasm_delete_assembler`.
    pub unsafe fn new(file: &BeamFile) -> Self {
        Self(std::ptr::from_ref(file).expose_provenance())
    }

    /// `this->beam = file` for a file that lives for the rest of the program.
    pub fn from_static(file: &'static BeamFile) -> Self {
        // SAFETY: a `'static` file is never moved or freed.
        unsafe { Self::new(file) }
    }

    /// A null `beam` (`nullptr`).
    pub fn is_null(self) -> bool {
        self.0 == 0
    }

    fn file(&self) -> &BeamFile {
        assert_ne!(self.0, 0, "emission requires a BEAM file");
        // SAFETY: `BeamFileRef::new`'s contract: the file outlives the assembler's emission.
        unsafe { &*std::ptr::with_exposed_provenance::<BeamFile>(self.0) }
    }

    pub(crate) fn literal(&self, index: i64) -> u64 {
        arinsal_beam::beamfile_get_literal(self.file(), index).tagged_word()
    }

    /// `beam->checksum`'s module: the module atom of the file being emitted.
    #[cfg(target_arch = "aarch64")]
    pub(crate) fn module_atom(&self) -> arinsal_term::Atom {
        self.file().module_atom()
    }

    /// `beam->exports` and `beam->locals` as `(label, "F/A")`: the label names of a listing.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:284-332 (BeamModuleAssembler::
    // BeamModuleAssembler, the named-label branch), OTP-29.1.1.
    pub(crate) fn named_labels(&self) -> Vec<(u32, String)> {
        let file = self.file();
        let atoms = arinsal_term::global_atoms();
        file.exports
            .entries()
            .iter()
            .chain(file.locals.entries())
            .filter_map(|entry| {
                let function = atoms.text(entry.function.as_atom()?);
                Some((entry.label as u32, format!("{function}/{}", entry.arity)))
            })
            .collect()
    }

    /// `beam->lambdas.entries`: the parsed table the constructor reads in order.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:355-366 (BeamModuleAssembler::
    // BeamModuleAssembler, the trampoline labels), OTP-29.1.1.
    pub(crate) fn lambdas(&self) -> &[BeamFileLambdaEntry] {
        self.file().lambdas.entries()
    }

    /// The imported MFA of an import: annotated by the x86 assembler when dumping an import
    /// call, and resolved to its BIF by an owned `maps:put/3` of a linear fun (beyond erts).
    // Port of erts/emulator/beam/jit/x86/instr_bif.cpp:684-687, OTP-29.1.1.
    pub(crate) fn import_entry(
        &self,
        import: super::args::ArgExport,
    ) -> arinsal_beam::BeamFileImportEntry {
        self.file().imports.entries()[import.get() as usize]
    }

    /// Whether the loader installed the default type table.
    // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:414, OTP-29.1.1.
    pub(crate) fn types_fallback(&self) -> bool {
        self.file().types.fallback != 0
    }

    /// `getTypeEntry`'s `beam->types.entries[typeIndex]`.
    // Port of erts/emulator/beam/jit/beam_jit_common.hpp (BeamModuleAssemblerCommon::
    // getTypeEntry), OTP-29.1.1.
    pub(crate) fn type_entry(&self, index: u32) -> ArgType {
        // `ASSERT(typeIndex < beam->types.count)`: the loader only packs indices of the table.
        ArgType::from_beam_type(&self.file().types()[index as usize])
    }
}

// Port of erts/emulator/beam/bif.c (send_2), OTP-29.1.1.
unsafe extern "C" {
    /// `send_2`, the BIF `emit_send` calls through its trap export.
    safe fn send_2(
        c_p: *mut crate::ProcessHeader,
        reg: *mut arinsal_term::Term,
        i: arinsal_term::ErtsCodePtr,
    ) -> arinsal_term::Term;
}
const _: crate::common::beam_jit_common_hpp::Send2Fn = send_2;

/// `(BIF_TRAP_EXPORT(BIF_send_2), send_2)`: the export and BIF `emit_send` embeds.
// Port of erts/emulator/beam/jit/{x86,arm}/instr_bif.cpp (emit_send), OTP-29.1.1.
pub(crate) fn send_2_trap() -> (usize, usize) {
    let export = arinsal_spec::erl_bif_table::bif_trap_exports__
        [arinsal_spec::erl_bif_table::BIF_SEND_2]
        .get();
    (
        std::ptr::from_ref(export) as usize,
        send_2 as *const () as usize,
    )
}

/// Test support: points `beam` at `file` for the rest of the assembler's life.
#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) fn set_test_beam_file(assembler: &mut BeamModuleAssembler, file: &BeamFile) {
    // SAFETY: the tests keep `file` alive and in place while they emit with `assembler`.
    assembler.beam_file = unsafe { BeamFileRef::new(file) };
}

/// Test support: the file a test assembler emits against when a test does not supply one,
/// starting with `init_fallback_type_table`'s single "any" entry; `push_type` appends the
/// types a test packs into its registers.
#[cfg(test)]
pub(crate) struct TestBeamFile(Box<BeamFile>);

#[cfg(test)]
impl std::fmt::Debug for TestBeamFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TestBeamFile")
            .field(&self.0.types())
            .finish()
    }
}

#[cfg(test)]
impl TestBeamFile {
    pub(crate) fn new() -> Self {
        // The type table is an `erts_alloc(ERTS_ALC_T_PREPARED_CODE)` block.
        crate::init_test_runtime();
        let mut file = Box::<BeamFile>::default();
        file.types.alloc(1, ArgType::ANY.to_beam_type());
        file.types.fallback = 1;
        Self(file)
    }

    /// Places a populated test file at a stable address.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn from_file(file: BeamFile) -> Self {
        Self(Box::new(file))
    }

    /// The `beam` pointer of an assembler using this file.
    pub(crate) fn beam_file_ref(&self) -> BeamFileRef {
        // SAFETY: the box keeps the file in place, and the test keeps it alive during emission.
        unsafe { BeamFileRef::new(&self.0) }
    }

    /// Appends `ty` to the type table and returns its index.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn push_type(&mut self, ty: ArgType) -> u32 {
        let mut entries = self.0.types.entries().to_vec();
        entries.push(ty.to_beam_type());
        self.0
            .types
            .alloc(entries.len(), arinsal_beam::BeamType::ZERO);
        self.0.types.entries_mut().copy_from_slice(&entries);
        self.0.types.fallback = 0;
        (entries.len() - 1) as u32
    }
}
