//! The part of `LoaderState` (erts/emulator/beam/beam_load.h, jit/asm_load.c) that the transform
//! engine and its predicates and generators use, and the generated engine itself.

use crate::beam_op::*;
use crate::{BeamFileLiterals, LoadCodeError};
use arinsal_beam::BeamFile;
use arinsal_term::{Atom, Term};
use std::num::NonZeroUsize;

/// `TE_OK`, `TE_FAIL` and `TE_SHORT_WINDOW`: what `erts_transform_engine` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TeResult {
    /// The window was rewritten.
    Ok,
    /// No rule applies to the first instruction.
    Fail,
    /// A rule needs more instructions than the window holds.
    ShortWindow,
}

/// The `rest_args` pointer of the engine: operands `start..start + len` of `op`, read through
/// the allocator when needed. Operations are not freed before the transformation ends, so the
/// view stays valid as the pointer into `op->a` does in C.
#[derive(Clone, Copy, Debug)]
pub(crate) struct RestArgs {
    pub op: OpId,
    pub start: usize,
    pub len: usize,
}

impl RestArgs {
    /// `Rest[k]`.
    pub(crate) fn get(&self, st: &LoaderState, k: usize) -> BeamOpArg {
        debug_assert!(k < self.len);
        st.ops.op(self.op).a(self.start + k)
    }
}

/// `BeamFile_ImportEntry`, with the atoms as global atom indexes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ImportEntry {
    pub module: u64,
    pub function: u64,
    pub arity: u32,
}

/// A resolved `bif_table` entry in `LoaderState::bif_imports`.
// Port of erts/emulator/beam/jit/asm_load.c (beam_load_prepare_emit), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub struct BifImport {
    /// Number installed on the active export.
    pub number: u16,
    /// BIF entry point used by `beam_load_emit_op`, present when loading in a node.
    pub function: Option<NonZeroUsize>,
}

/// `Label`: what the loader remembers per label.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Label {
    /// `value`: the label has been defined by an emitted `label` instruction.
    pub defined: bool,
    pub looprec_targeted: bool,
    /// `lambda_index`, `None` for `INVALID_LAMBDA_INDEX`.
    pub lambda_index: Option<usize>,
}

/// File, imports and transient state shared by the transform and module assembler.
pub struct LoaderState<'a> {
    /// `genop`: the head of the generic instruction chain.
    pub(crate) genop: Option<OpId>,
    /// `op_allocator`.
    pub(crate) ops: BeamOpAllocator,
    /// `beam`.
    pub(crate) beam: &'a BeamFile,
    /// `beam.imports`.
    pub(crate) imports: Vec<ImportEntry>,
    /// `bif_imports`: the resolved `bif_table` entry of an imported BIF.
    pub(crate) bif_imports: Vec<Option<BifImport>>,
    /// `labels`.
    pub(crate) labels: Vec<Label>,
    /// `lambda_literals`.
    pub(crate) lambda_literals: Vec<Option<u64>>,
    /// `beam.literals` and what generators add.
    pub literals: BeamFileLiterals,
    /// `may_load_nif`.
    pub(crate) may_load_nif: bool,
    /// `load_hdr->are_nifs`.
    pub(crate) are_nifs: Option<Vec<bool>>,
    /// `function_number`.
    pub(crate) function_number: usize,
    /// `load_hdr->debugger_flags`.
    pub(crate) debugger_flags: u64,
    /// `beam.atoms`: the global atom of each atom table entry.
    pub(crate) atoms: Vec<Atom>,
}

/// `ERTS_DEBUGGER_ENABLED` and `ERTS_DEBUGGER_LINE_BREAKPOINTS` (erl_debugger.h).
const ERTS_DEBUGGER_ENABLED: u64 = 1;
const ERTS_DEBUGGER_LINE_BREAKPOINTS: u64 = 1 << 1;

impl<'a> LoaderState<'a> {
    /// Allocates loader tables before the first generic instruction is read.
    // Port of erts/emulator/beam/jit/asm_load.c (beam_load_prepare_emit), OTP-29.1.1.
    pub fn prepare_emit(
        beam: &'a BeamFile,
        literals: BeamFileLiterals,
        bif_imports: Vec<Option<BifImport>>,
        line_breakpoints: bool,
    ) -> Result<Self, LoadCodeError> {
        let debugger_flags = if line_breakpoints {
            ERTS_DEBUGGER_ENABLED | ERTS_DEBUGGER_LINE_BREAKPOINTS
        } else {
            0
        };
        Self::new(
            beam,
            literals,
            BeamOpAllocator::default(),
            None,
            debugger_flags,
            bif_imports,
        )
        .ok_or_else(|| LoadCodeError("the module's tables cannot be loaded".into()))
    }

    /// The module's parsed BEAM file.
    pub fn beam(&self) -> &'a BeamFile {
        self.beam
    }

    /// Number of functions accepted by the loader so far.
    // Port of erts/emulator/beam/jit/asm_load.c (beam_load_emit_op), OTP-29.1.1.
    #[inline(always)]
    pub fn function_number(&self) -> usize {
        self.function_number
    }

    /// Marks a label as defined (`stp->labels[label].value = 1`) in `beam_load_emit_op`.
    // Port of erts/emulator/beam/jit/asm_load.c:511-531 (beam_load_emit_op, case 'L'), OTP-29.1.1.
    #[inline(always)]
    pub fn define_label(&mut self, label: u64) -> Result<u32, Box<str>> {
        let count = u64::from(self.beam.code.label_count);
        if label >= count {
            return Err(err_invalid_label(label, count));
        }
        if std::mem::replace(&mut self.labels[label as usize].defined, true) {
            return Err(err_duplicate_label(label));
        }
        Ok(label as u32)
    }

    /// Records the next `i_func_info` (`stp->function_number++`) in `beam_load_emit_op`.
    // Port of erts/emulator/beam/jit/asm_load.c:624-631 (beam_load_emit_op, op_i_func_info_IaaI),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn enter_function(&mut self) -> Result<usize, Box<str>> {
        let count = self.beam.code.function_count as usize;
        if self.function_number >= count {
            return Err(err_too_many_functions(count));
        }
        self.function_number += 1;
        Ok(self.function_number)
    }

    /// `op_nif_start` in `beam_load_emit_op`: marks the current function a NIF. The first one
    /// allocates `are_nifs`; until then every function counts as one (`i_nif_padding`).
    // Port of erts/emulator/beam/jit/asm_load.c:650-660 (beam_load_emit_op, op_nif_start),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn nif_start(&mut self) -> Result<(), Box<str>> {
        let count = self.beam.code.function_count as usize;
        let Some(index) = self.function_number.checked_sub(1).filter(|&i| i < count) else {
            return Err("nif_start outside a function".into());
        };
        self.are_nifs.get_or_insert_with(|| vec![false; count])[index] = true;
        Ok(())
    }

    /// Verifies that all header-declared functions were emitted (`op_int_code_end`).
    // Port of erts/emulator/beam/jit/asm_load.c:739-746 (beam_load_emit_op, op_int_code_end),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn check_function_count(&self) -> Result<(), Box<str>> {
        let count = self.beam.code.function_count as usize;
        if self.function_number != count {
            return Err(err_too_few_functions(self.function_number, count));
        }
        Ok(())
    }

    /// Module atom resolved from the file's atom table.
    pub fn module_atom(&self) -> Atom {
        self.atoms[0]
    }

    /// `stp->bif_imports[index]->f` for a specific instruction's BIF operand.
    // Port of erts/emulator/beam/jit/asm_load.c:539-549 (beam_load_emit_op, case 'b'), OTP-29.1.1.
    #[inline(always)]
    pub fn bif_function(&self, index: usize) -> Result<usize, Box<str>> {
        self.bif_imports
            .get(index)
            .and_then(|bif| (*bif)?.function)
            .map(NonZeroUsize::get)
            .ok_or_else(|| err_not_a_bif(index))
    }

    /// Port of erts/emulator/beam/jit/asm_load.c (beam_load_prepare_emit, the label, lambda and
    /// `bif_imports` setup), OTP-29.1.1. `None` when a lambda label is defined twice (erts
    /// reports a load error) or a literal cannot be built.
    pub(crate) fn new(
        beam: &'a BeamFile,
        literals: BeamFileLiterals,
        ops: BeamOpAllocator,
        are_nifs: Option<Vec<bool>>,
        debugger_flags: u64,
        bif_imports: Vec<Option<BifImport>>,
    ) -> Option<Self> {
        let atoms: Vec<Atom> = crate::file_atoms(beam)
            .ok()?
            .iter()
            .map(|&index| Atom(index))
            .collect();
        let mut labels = vec![
            Label {
                defined: false,
                looprec_targeted: false,
                lambda_index: None,
            };
            beam.code.label_count as usize
        ];
        let mut lambda_literals = Vec::with_capacity(beam.lambdas.len());
        for (index, lambda) in beam.lambdas.iter().enumerate() {
            let label = labels.get_mut(lambda.label as usize)?;
            if label.lambda_index.is_some() {
                return None;
            }
            label.lambda_index = Some(index);
            lambda_literals.push(None);
        }
        let mut imports = Vec::with_capacity(beam.imports.len());
        for import in &beam.imports {
            imports.push(ImportEntry {
                module: u64::from(atoms.get(import.module_atom.checked_sub(1)? as usize)?.0),
                function: u64::from(atoms.get(import.function_atom.checked_sub(1)? as usize)?.0),
                arity: import.arity,
            });
        }
        let may_load_nif = bif_imports
            .iter()
            .flatten()
            .any(|bif| bif.number == bif_id("load_nif_2"));
        Some(Self {
            genop: None,
            ops,
            beam,
            imports,
            bif_imports,
            labels,
            lambda_literals,
            literals,
            may_load_nif,
            are_nifs,
            function_number: 0,
            debugger_flags,
            atoms,
        })
    }

    /// `ERTS_DEBUGGER_IS_ENABLED_IN(load_hdr->debugger_flags, ERTS_DEBUGGER_LINE_BREAKPOINTS)`.
    pub(crate) fn line_breakpoints_enabled(&self) -> bool {
        let wanted = ERTS_DEBUGGER_LINE_BREAKPOINTS | ERTS_DEBUGGER_ENABLED;
        self.debugger_flags & wanted == wanted
    }

    /// `beam_load_get_term`: the term of a literal-like operand, `None` for a non-value.
    pub(crate) fn get_term(&mut self, key: BeamOpArg) -> Option<Term> {
        match key.ty {
            TAG_A => Some(Term::atom(Atom(key.val as u32))),
            TAG_I => Term::small(key.val as i64),
            TAG_N => Some(Term::NIL),
            TAG_Q => self.literals.get(key.val as i64),
            _ => None,
        }
    }

    /// The relocated zero-capture fun of each lambda allocated during the transform.
    pub fn lambda_literals(&self) -> impl Iterator<Item = Option<Term>> + '_ {
        self.lambda_literals.iter().map(|index| {
            index.map(|index| self.literals.get(index as i64).expect("lambda literal"))
        })
    }

    /// `new_op` with `next = NULL`, as the generators write it.
    pub(crate) fn new_op(&mut self, op: i32, arity: usize) -> OpId {
        let id = self.ops.new_op();
        let o = self.ops.op_mut(id);
        o.next = None;
        o.op = op;
        o.arity = arity;
        id
    }
}

#[cold]
#[inline(never)]
fn err_invalid_label(label: u64, count: u64) -> Box<str> {
    format!("invalid label num {label} (0 < label < {count})").into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_duplicate_label(label: u64) -> Box<str> {
    format!("label {label} defined more than once").into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_too_many_functions(count: usize) -> Box<str> {
    format!("too many functions in module (header said {count})").into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_too_few_functions(seen: usize, count: usize) -> Box<str> {
    format!("too few functions ({seen}) in module (header said {count})").into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_not_a_bif(index: usize) -> Box<str> {
    format!("import {index} not a BIF").into_boxed_str()
}

/// The index of an atom of `atom.names` or the `bif.tab` atoms, as the `am_*` constants of erts.
pub(crate) const fn am(name: &str) -> u64 {
    let wanted = name.as_bytes();
    let table = arinsal_term::atoms::PREDEFINED;
    let mut index = 0;
    while index < table.len() {
        let candidate = table[index].as_bytes();
        if candidate.len() == wanted.len() {
            let mut at = 0;
            while at < wanted.len() && candidate[at] == wanted[at] {
                at += 1;
            }
            if at == wanted.len() {
                return index as u64;
            }
        }
        index += 1;
    }
    panic!("atom is not predefined")
}

/// `BIF_<id>` of erts: the index of the BIF named `id` (`<name>_<arity>`, or the explicit name
/// of `bif.tab`) in `bif_table`.
pub(crate) const fn bif_id(id: &str) -> u16 {
    let wanted = id.as_bytes();
    let table = &arinsal_spec::BIFS;
    let mut index = 0;
    while index < table.len() {
        let bif = &table[index];
        let matches = match bif.c_name {
            Some(c_name) => bytes_eq(c_name.as_bytes(), wanted),
            None => name_arity_eq(bif.name.as_bytes(), bif.arity, wanted),
        };
        if matches {
            return bif.index;
        }
        index += 1;
    }
    panic!("unknown BIF id")
}

const fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut at = 0;
    while at < a.len() {
        if a[at] != b[at] {
            return false;
        }
        at += 1;
    }
    true
}

/// Whether `id` is `<name>_<arity>`.
const fn name_arity_eq(name: &[u8], arity: u8, id: &[u8]) -> bool {
    let digits = if arity >= 100 {
        3
    } else if arity >= 10 {
        2
    } else {
        1
    };
    if id.len() != name.len() + 1 + digits || id[name.len()] != b'_' {
        return false;
    }
    let mut at = 0;
    while at < name.len() {
        if id[at] != name[at] {
            return false;
        }
        at += 1;
    }
    let mut rest = arity;
    let mut position = id.len();
    let mut written = 0;
    while written < digits {
        position -= 1;
        if id[position] != b'0' + rest % 10 {
            return false;
        }
        rest /= 10;
        written += 1;
    }
    true
}

use crate::transform_helpers::{generators, predicates};

include!(concat!(env!("OUT_DIR"), "/erts_transform_engine.rs"));

/// `erts_transform_engine`.
pub(crate) fn erts_transform_engine(st: &mut LoaderState) -> TeResult {
    erts_transform_engine_body(st)
}
