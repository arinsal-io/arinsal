//! The part of `LoaderState` (erts/emulator/beam/beam_load.h, jit/asm_load.c) that the transform
//! engine and its predicates and generators use, and the generated engine itself.

use crate::LoadCodeError;
use crate::beam_op::*;
use arinsal_beam::{BeamFile, beamfile_add_literal};
use arinsal_term::{Atom, Term};
use std::num::NonZeroUsize;

/// `TE_OK`, `TE_FAIL` and `TE_SHORT_WINDOW`: what `erts_transform_engine` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TeResult {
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

#[allow(unsafe_code)]
mod raw;
pub(crate) use raw::alloc_new;
pub(crate) use raw::{INVALID_LAMBDA_INDEX, NO_LAMBDA_LITERAL};
pub use raw::{LineInstr, LoaderState, beam_load_purge_aux};

/// `ERTS_DEBUGGER_ENABLED` (erl_debugger.h).
pub const ERTS_DEBUGGER_ENABLED: u64 = 1;
/// `ERTS_DEBUGGER_LINE_BREAKPOINTS` (erl_debugger.h).
pub const ERTS_DEBUGGER_LINE_BREAKPOINTS: u64 = 1 << 1;

impl LoaderState {
    /// The code header, coverage tables, labels, lambda literals, line tables and the empty
    /// `bif_imports` of `beam_load_prepare_emit`, after `beamfile_read` filled `beam`; the
    /// caller resolves each import with [`Self::set_bif_import`]. `line_breakpoints` is
    /// `erts_debugger_flags`, and `erts_coverage_mode` the coverage the module's code counts
    /// into.
    // Port of erts/emulator/beam/jit/asm_load.c:54-195 (beam_load_prepare_emit), OTP-29.1.1.
    pub fn prepare_code_tables(
        &mut self,
        line_breakpoints: bool,
        erts_coverage_mode: crate::CoverageMode,
    ) -> Result<(), LoadCodeError> {
        let debugger_flags = if line_breakpoints {
            ERTS_DEBUGGER_ENABLED | ERTS_DEBUGGER_LINE_BREAKPOINTS
        } else {
            0
        };
        if self.prepare_tables(debugger_flags, erts_coverage_mode) {
            Ok(())
        } else {
            Err(LoadCodeError("the module's tables cannot be loaded".into()))
        }
    }

    /// `stp->beam`.
    pub fn beam(&self) -> &BeamFile {
        &self.beam
    }

    /// `stp->beam`, for the loader to add literals and debug locations.
    pub fn beam_mut(&mut self) -> &mut BeamFile {
        &mut self.beam
    }

    /// The string table (`beam.strings`) in `input`, the bytes the file was read from.
    pub fn strings<'a>(&self, input: &'a [u8]) -> &'a [u8] {
        self.beam.strings.slice(input)
    }

    /// `beamfile_get_literal`, `None` for an index outside the tables.
    pub fn get_literal(&self, index: i64) -> Option<Term> {
        let (literals, index) = if index >= 0 {
            (&self.beam.static_literals, index as usize)
        } else {
            (&self.beam.dynamic_literals, (!index) as usize)
        };
        literals.entries().get(index).map(|entry| entry.value)
    }

    /// `beamfile_add_literal(&stp->beam, term, deduplicate)`.
    pub fn add_literal(&mut self, term: Term, deduplicate: bool) -> i64 {
        beamfile_add_literal(&mut self.beam, term, deduplicate)
    }

    /// Number of functions accepted by the loader so far.
    // Port of erts/emulator/beam/jit/asm_load.c (beam_load_emit_op), OTP-29.1.1.
    #[inline(always)]
    pub fn function_number(&self) -> usize {
        self.function_number as usize
    }

    /// Marks a label as defined (`stp->labels[label].value = 1`) in `beam_load_emit_op`.
    // Port of erts/emulator/beam/jit/asm_load.c:511-531 (beam_load_emit_op, case 'L'), OTP-29.1.1.
    #[inline(always)]
    pub fn define_label(&mut self, label: u64) -> Result<u32, Box<str>> {
        let count = self.beam.code.label_count as u64;
        if label >= count {
            return Err(err_invalid_label(label, count));
        }
        if std::mem::replace(&mut self.labels_mut()[label as usize].value, 1) != 0 {
            return Err(err_duplicate_label(label));
        }
        Ok(label as u32)
    }

    /// The `op_i_func_info_IaaI` case of `beam_load_emit_op` for `tmp_op` (`operands`): the
    /// next function (`stp->function_number++`), and its name and arity kept in
    /// `stp->function` / `stp->arity` as the context of error messages.
    // Port of erts/emulator/beam/jit/asm_load.c:624-640 (beam_load_emit_op, op_i_func_info_IaaI),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn enter_function(&mut self, operands: &[BeamOpArg]) -> Result<usize, Box<str>> {
        let count = self.beam.code.function_count as usize;
        if self.function_number() >= count {
            return Err(err_too_many_functions(count));
        }
        self.function_number += 1;
        // Save context for error messages.
        self.function = Term::atom(Atom(operands[2].val as u32)).word();
        self.arity = operands[3].val as u32;
        if u64::from(self.arity) > MAX_ARG {
            return Err(err_too_many_arguments(self.arity));
        }
        Ok(self.function_number())
    }

    /// Records `op_nif_start` for the current function (`stp->load_hdr->are_nifs[stp->function_number - 1] = 1`).
    // Port of erts/emulator/beam/jit/asm_load.c:651-661 (beam_load_emit_op, op_nif_start),
    // OTP-29.1.1.
    #[inline(always)]
    pub fn mark_nif(&mut self) -> Result<(), Box<str>> {
        let n = self.function_number();
        let count = self.beam.code.function_count as usize;
        if n == 0 || n > count {
            return Err(err_nif_start_outside_function());
        }
        self.set_are_nif(n - 1);
        Ok(())
    }

    /// The `op_int_code_end` case of `beam_load_emit_op`: every function the header declared
    /// was emitted; the context and the chain are cleared, `specific_op = -1` ends `load_code`,
    /// and a line coverage table covers the line instructions recorded.
    // Port of erts/emulator/beam/jit/asm_load.c:738-754 (beam_load_emit_op, op_int_code_end),
    // OTP-29.1.1.
    pub fn beam_load_code_end(&mut self) -> Result<(), Box<str>> {
        let count = self.beam.code.function_count as usize;
        if self.function_number() != count {
            return Err(err_too_few_functions(self.function_number(), count));
        }
        self.function = Term::NON_VALUE.word();
        self.genop = None;
        self.specific_op = -1;
        let current_li = self.current_li;
        if let Some(hdr) = self.load_hdr_mut()
            && (hdr.coverage_mode == crate::CoverageMode::Line as u64
                || hdr.coverage_mode == crate::CoverageMode::LineCounters as u64)
        {
            hdr.line_coverage_len = u64::from(current_li);
        }
        Ok(())
    }

    /// `add_line_entry(stp, item, insert_duplicates)` with `pos`, the code offset of the
    /// instruction (`beamasm_get_offset(stp->ba)`): records the line instruction, skipping a
    /// repeat of the previous location unless asked not to.
    // Port of erts/emulator/beam/jit/asm_load.c:318-355 (add_line_entry), OTP-29.1.1.
    pub fn add_line_entry(
        &mut self,
        pos: usize,
        item: u64,
        insert_duplicates: bool,
    ) -> Result<(), Box<str>> {
        let item_count = self.beam.lines.items().len() as u64;
        if item_count == 0 {
            return Ok(());
        }
        if item >= item_count {
            return Err(err_line_index_overflow(item, item_count));
        }
        let li = self.current_li as usize;
        let instruction_count = self.beam.lines.instruction_count as usize;
        if li >= instruction_count {
            return Err(err_line_table_overflow(li, instruction_count));
        }
        let line_instr = self.line_instr_slots_mut();
        let is_duplicate = li > 0 && line_instr[li - 1].loc as u64 == item;
        if insert_duplicates || !is_duplicate {
            line_instr[li] = LineInstr {
                pos: pos as i32,
                loc: item as i32,
            };
            self.current_li += 1;
        }
        Ok(())
    }

    /// `stp->func_line[stp->function_number] = stp->current_li` for `func_line` and
    /// `empty_func_line`, the first line instruction of the next function.
    // Port of erts/emulator/beam/jit/asm_load.c:633-641 (beam_load_emit_op, op_func_line_I,
    // op_empty_func_line), OTP-29.1.1.
    pub fn set_func_line(&mut self) {
        let (n, li) = (self.function_number(), self.current_li);
        if let Some(slot) = self.func_line_mut().get_mut(n) {
            *slot = li;
        }
    }

    /// Module atom resolved from the file's atom table.
    pub fn module_atom(&self) -> Atom {
        self.beam.module_atom()
    }

    /// `stp->bif_imports[index]->f` for a specific instruction's BIF operand.
    // Port of erts/emulator/beam/jit/asm_load.c:539-549 (beam_load_emit_op, case 'b'), OTP-29.1.1.
    #[inline(always)]
    pub fn bif_function(&self, index: usize) -> Result<usize, Box<str>> {
        self.bif_imports()
            .get(index)
            .and_then(|bif| (*bif)?.function)
            .map(NonZeroUsize::get)
            .ok_or_else(|| err_not_a_bif(index))
    }

    /// `stp->beam.imports.entries[index]`, with the atoms as global atom indexes.
    pub(crate) fn import(&self, index: usize) -> ImportEntry {
        let import = &self.beam.imports.entries()[index];
        let atom = |term: Term| u64::from(term.as_atom().expect("import atom").0);
        ImportEntry {
            module: atom(import.module),
            function: atom(import.function),
            arity: import.arity as u32,
        }
    }

    /// `ERTS_DEBUGGER_IS_ENABLED_IN(load_hdr->debugger_flags, ERTS_DEBUGGER_LINE_BREAKPOINTS)`.
    pub(crate) fn line_breakpoints_enabled(&self) -> bool {
        let wanted = ERTS_DEBUGGER_LINE_BREAKPOINTS | ERTS_DEBUGGER_ENABLED;
        self.load_hdr()
            .is_some_and(|hdr| hdr.debugger_flags & wanted == wanted)
    }

    /// `beam_load_get_term`: the term of a literal-like operand, `None` for a non-value.
    pub(crate) fn get_term(&mut self, key: BeamOpArg) -> Option<Term> {
        match key.ty {
            TAG_A => Some(Term::atom(Atom(key.val as u32))),
            TAG_I => Term::small(key.val as i64),
            TAG_N => Some(Term::NIL),
            TAG_Q => self.get_literal(key.val as i64),
            _ => None,
        }
    }

    /// `lambda_literals`: the literal index of the zero-capture fun of each lambda made during
    /// the transform.
    pub fn lambda_literals(&self) -> impl Iterator<Item = Option<i64>> + '_ {
        self.lambda_literal_slots()
            .iter()
            .map(|&index| (index != NO_LAMBDA_LITERAL).then_some(index))
    }

    /// `new_op` with `next = NULL`, as the generators write it.
    pub(crate) fn new_op(&mut self, op: i32, arity: usize) -> OpId {
        let id = self.ops.new_op();
        let o = self.ops.op_mut(id);
        o.next = None;
        o.op = op;
        o.set_arity(arity);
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

/// `MAX_ARG`.
// Port of erts/emulator/beam/beam_load.h (MAX_ARG), OTP-29.1.1.
const MAX_ARG: u64 = 255;

#[cold]
#[inline(never)]
fn err_too_many_arguments(arity: u32) -> Box<str> {
    format!("too many arguments: {arity}").into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_too_few_functions(seen: usize, count: usize) -> Box<str> {
    format!("too few functions ({seen}) in module (header said {count})").into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_nif_start_outside_function() -> Box<str> {
    "nif_start outside a function".into()
}

#[cold]
#[inline(never)]
fn err_line_index_overflow(item: u64, count: u64) -> Box<str> {
    format!("line instruction index overflow ({item}/{count})").into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_line_table_overflow(li: usize, count: usize) -> Box<str> {
    format!("line instruction table overflow ({li}/{count})").into_boxed_str()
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
pub(crate) fn erts_transform_engine(st: &mut LoaderState, input: &[u8]) -> TeResult {
    erts_transform_engine_body(st, input)
}
