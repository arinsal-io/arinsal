//! Prepared literals. Port of erts/emulator/beam/beam_file.c, OTP-29.1.1.

use arinsal_beam::BeamFile;
use arinsal_term::{
    Atom, AtomError, LiteralAreaOwner, Term, TermBuilder, TermError, VecHeap, exact_eq, from_owned,
    global_atoms,
};

/// Interns the file's atom chunk before decoding its external terms.
// Port of erts/emulator/beam/beam_file.c (parse_atom_chunk), OTP-29.1.1.
pub fn file_atoms(beam: &BeamFile) -> Result<&[u32], (usize, AtomError)> {
    beam.resolved_atoms(|names| {
        global_atoms()
            .intern_all(names.iter())
            .map(|atoms| atoms.into_iter().map(|atom| atom.0).collect())
    })
}

/// The static and dynamic literal entries owned by the loader's `BeamFile`.
#[derive(Default)]
pub struct BeamFileLiterals {
    heap: VecHeap,
    static_literals: Vec<Term>,
    dynamic_literals: Vec<Term>,
    line_names: Vec<i64>,
    record_defs: Vec<i64>,
}

impl BeamFileLiterals {
    /// Decodes the static literal chunk in file order.
    // Port of erts/emulator/beam/beam_file.c (parse_decompressed_literals), OTP-29.1.1.
    pub fn read(beam: &BeamFile) -> Result<Self, usize> {
        let mut heap = VecHeap::new();
        let static_literals = beam
            .literals
            .iter()
            .enumerate()
            .map(|(index, bytes)| arinsal_term::decode_literal(&bytes.0, &mut heap).ok_or(index))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            heap,
            static_literals,
            dynamic_literals: Vec::new(),
            line_names: Vec::new(),
            record_defs: Vec::new(),
        })
    }

    /// Reads the literal file names from the line table, including the implicit module name.
    // Port of erts/emulator/beam/beam_file.c (parse_line_chunk), OTP-29.1.1.
    pub fn read_lines(&mut self, beam: &BeamFile) -> Result<(), TermError> {
        if let Some(lines) = &beam.lines {
            let mut temporary = VecHeap::new();
            let term = TermBuilder::new(&mut temporary)
                .string_to_list_with_tail(&beam.module, arinsal_term::global_erl_file_suffix())?;
            let default = self.add_deduplicated(term)?;
            self.line_names.push(default);
            for name in &lines.names {
                let index = if name.is_empty() {
                    default
                } else {
                    let mut temporary = VecHeap::new();
                    let term = TermBuilder::new(&mut temporary).string_to_list(name)?;
                    self.add_deduplicated(term)?
                };
                self.line_names.push(index);
            }
        }
        Ok(())
    }

    /// Adds the definition of each native record to the dynamic literals.
    // Port of erts/emulator/beam/beam_file.c (parse_record_chunk_data), OTP-29.1.1.
    pub fn read_records(&mut self, beam: &BeamFile, module: Atom) -> Result<(), TermError> {
        for record in &beam.records {
            let name = global_atoms()
                .intern(&record.name)
                .map_err(|_| TermError::SystemLimit)?;
            let mut fields = Vec::with_capacity(record.fields.len());
            for (field, default) in &record.fields {
                let field = global_atoms()
                    .intern(field)
                    .map_err(|_| TermError::SystemLimit)?;
                let default = default
                    .as_ref()
                    .map(|default| from_owned(default, &mut self.heap))
                    .transpose()?;
                fields.push((field, default));
            }
            let term = TermBuilder::new(&mut self.heap).native_record_literal(
                module,
                name,
                record.is_exported,
                &fields,
            )?;
            let index = self.push(term);
            self.record_defs.push(index);
        }
        Ok(())
    }

    /// Returns the literal index of a definition in the record chunk.
    pub fn record_def(&self, index: usize) -> i64 {
        self.record_defs[index]
    }

    /// Returns the filename literal for a source-file index from the line table.
    pub fn line_name(&self, index: usize) -> Term {
        self.get(self.line_names[index])
            .expect("loaded filename literal")
    }

    /// `beamfile_get_literal`: dynamic indices are the complement of the entry number.
    pub fn get(&self, index: i64) -> Option<Term> {
        if index < 0 {
            self.dynamic_literals.get((!index) as usize).copied()
        } else {
            self.static_literals.get(index as usize).copied()
        }
    }

    /// Adds a term that was built in the prepared literal fragments.
    // Port of erts/emulator/beam/beam_file.c (beamfile_add_literal), OTP-29.1.1.
    pub fn push(&mut self, term: Term) -> i64 {
        let index = !(self.dynamic_literals.len() as i64);
        self.dynamic_literals.push(term);
        index
    }

    /// Adds a temporary term, reusing the latest matching dynamic literal when present.
    // Port of erts/emulator/beam/beam_file.c (beamfile_add_literal), OTP-29.1.1.
    pub fn add_deduplicated(&mut self, term: Term) -> Result<i64, TermError> {
        if let Some(at) = self
            .dynamic_literals
            .iter()
            .rposition(|&old| exact_eq(term, old))
        {
            return Ok(!(at as i64));
        }
        let term = arinsal_term::copy_term(term, &mut self.heap)?;
        Ok(self.push(term))
    }

    /// The heap of the prepared literal fragments.
    pub fn fragments(&mut self) -> &mut VecHeap {
        &mut self.heap
    }

    /// Entries to patch after moving the literal fragments to their final area.
    pub fn entries(&self) -> impl Iterator<Item = (i64, Term)> + '_ {
        self.static_literals
            .iter()
            .copied()
            .enumerate()
            .map(|(index, term)| (index as i64, term))
            .chain(
                self.dynamic_literals
                    .iter()
                    .copied()
                    .enumerate()
                    .map(|(index, term)| (!(index as i64), term)),
            )
    }

    /// Moves both tables into the literal area and updates their term roots.
    // Port of erts/emulator/beam/beam_file.c (beamfile_move_literals), OTP-29.1.1.
    pub fn move_literals(&mut self) -> LiteralAreaOwner {
        std::mem::take(&mut self.heap).move_literals(
            self.static_literals
                .iter_mut()
                .chain(&mut self.dynamic_literals),
        )
    }
}
