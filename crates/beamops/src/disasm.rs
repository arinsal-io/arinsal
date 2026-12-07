//! A BEAM file read for inspection, as OTP's `beam_disasm` reads one: the [`BeamFile`]
//! `beamfile_read` builds, the bytes it was read from and the generic instructions of its code.
//! The disassembler (`arinsal disasm`, `beam-info`) and the tests that look at a module's
//! instructions use it; loading reads the code with `beamcodereader_next`.

use crate::beamfile_read;
use arinsal_beam::{BeamFile, Instr, beamfile_get_literal};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Atom, global_atoms};

/// A read BEAM file with its decoded instructions.
pub struct Disassembly {
    /// The bytes the file was read from; `beam`'s code and data-only chunks point into them.
    bytes: Box<[u8]>,
    /// The read file.
    pub beam: BeamFile,
    /// The generic instructions of the code chunk.
    pub code: Vec<Instr>,
}

/// Reads `bytes` with `beamfile_read` and decodes the instructions of its code.
pub fn read(bytes: &[u8]) -> Result<Disassembly, String> {
    let bytes: Box<[u8]> = bytes.into();
    let mut beam = BeamFile::default();
    beamfile_read(&bytes, &mut beam).map_err(|error| format!("{error:?}"))?;
    let code = arinsal_beam::disasm::decode(&beam, &bytes).map_err(|error| error.to_string())?;
    Ok(Disassembly { bytes, beam, code })
}

impl Disassembly {
    /// The bytes the file was read from.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The file, to load or transform, and the bytes it was read from.
    pub fn split_mut(&mut self) -> (&mut BeamFile, &[u8]) {
        (&mut self.beam, &self.bytes)
    }

    /// [`crate::transform_module_with_line_breakpoints`] of the file.
    pub fn transform(
        &self,
        instrument_line_breakpoints: bool,
    ) -> Result<Vec<Vec<crate::SpecificOp>>, crate::LoadCodeError> {
        crate::transform_module_with_line_breakpoints(&self.bytes, instrument_line_breakpoints)
    }

    /// The module name.
    pub fn module(&self) -> &'static str {
        global_atoms()
            .text(self.beam.module_atom())
            .expect("module atom text")
    }

    /// The atom of atom table entry `index` (one-based).
    pub fn atom_term(&self, index: u32) -> Option<Atom> {
        self.beam.atom(index as usize)
    }

    /// The text of atom table entry `index` (one-based).
    pub fn atom(&self, index: u32) -> Option<&'static str> {
        global_atoms().text(self.atom_term(index)?)
    }

    /// The text of an atom term of a table entry (an import, export or lambda).
    pub fn atom_text(&self, term: arinsal_term::Term) -> Option<&'static str> {
        global_atoms().text(term.as_atom()?)
    }

    /// Static literal `index` as an owned term.
    pub fn literal(&self, index: u32) -> Option<OwnedTerm> {
        if index as usize >= self.beam.static_literals.count() {
            return None;
        }
        arinsal_term::to_owned(beamfile_get_literal(&self.beam, i64::from(index))).ok()
    }

    /// The string table.
    pub fn strings(&self) -> &[u8] {
        self.beam.strings.slice(&self.bytes)
    }

    /// The `Attr` chunk, `None` when the file has none.
    pub fn attributes(&self) -> Option<&[u8]> {
        (!self.beam.attributes.data.is_null()).then(|| self.beam.attributes.slice(&self.bytes))
    }

    /// The `CInf` chunk, `None` when the file has none.
    pub fn compile_info(&self) -> Option<&[u8]> {
        (!self.beam.compile_info.data.is_null()).then(|| self.beam.compile_info.slice(&self.bytes))
    }

    /// The file name of line table name `index` (0 is the module's own `.erl`).
    pub fn line_file(&self, index: usize) -> Option<String> {
        let literal = *self.beam.lines.names().get(index)?;
        match &arinsal_term::to_owned(beamfile_get_literal(&self.beam, literal)).ok()? {
            OwnedTerm::List { elems, .. } => elems
                .iter()
                .map(|elem| match elem {
                    OwnedTerm::Int(c) => char::from_u32(*c as u32),
                    _ => None,
                })
                .collect(),
            _ => None,
        }
    }
}
