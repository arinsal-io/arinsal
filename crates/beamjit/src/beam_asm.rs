//! The target-independent loader side of BeamAsm: the operand massaging of
//! erts/emulator/beam/jit/asm_load.c (`beam_load_emit_op`) that turns the operands of a
//! specific instruction into the `ArgVal`s `beamasm_emit` hands the module assembler, the
//! literals the load adds (`beamfile_add_literal`), and the coverage and error types of
//! erts/emulator/beam/jit/beam_jit_main.cpp, OTP-29.1.1. The module assembler driver itself is
//! per target (`arm`, `x86`), as erts builds jit/ with exactly one of jit/arm or jit/x86.

use arinsal_beam::BeamFile;
use arinsal_beamasm::common::args::{ArgVal, REG_MASK};
pub use arinsal_beamops::{BeamFileLiterals, BifImport, LoaderState};
use arinsal_beamops::{SpecificOperand, TransformArena};
use arinsal_term::{Atom, Term};
use std::cell::RefCell;

thread_local! {
    static TRANSFORM_ARENA: RefCell<TransformArena> = RefCell::new(TransformArena::new());
}

/// Runs `load` with this thread's transform arena, reused across the modules it loads.
pub(crate) fn with_transform_arena<T>(load: impl FnOnce(&mut TransformArena) -> T) -> T {
    TRANSFORM_ARENA.with(|arena| load(&mut arena.borrow_mut()))
}

/// Resolves each import's BIF entry from the active export table before emission.
// Port of erts/emulator/beam/jit/asm_load.c:168-193 (beam_load_prepare_emit), OTP-29.1.1.
pub fn bif_imports(beam: &BeamFile) -> Vec<Option<BifImport>> {
    let atoms = arinsal_beamops::file_atoms(beam).expect("parsed BEAM atom table");
    beam.imports
        .iter()
        .map(|import| {
            crate::raw::active_bif_import((
                Atom(*atoms.get(import.module_atom.checked_sub(1)? as usize)?),
                Atom(*atoms.get(import.function_atom.checked_sub(1)? as usize)?),
                import.arity,
            ))
        })
        .collect()
}

/// Error returned for invalid input files or module-wide emission failures.
#[derive(Debug, thiserror::Error)]
pub enum CompileError {
    /// BEAM parser error.
    #[error("BEAM parse failed: {0}")]
    Parse(String),
    /// Module assembler failed while finalizing code.
    #[error("module assembly failed: {0}")]
    Assemble(String),
    /// Coverage traversal or file loading failed.
    #[error("I/O at {0}: {1}")]
    Io(String, String),
}

/// `NIL`.
const NIL: u64 = 0x3b;

/// `make_small(value)`.
fn make_small(value: i64) -> u64 {
    ((value as u64) << 4) | 0xf
}

/// `make_arityval(arity)` (`make_arityval_zero()` for zero).
fn make_arityval(arity: u64) -> u64 {
    arity << 6
}

/// A word operand (`TAG_u`, `BeamLoadVerifyTag(stp, tag, TAG_u)`).
fn word(operand: &SpecificOperand, sign: char) -> Result<u64, String> {
    match operand {
        SpecificOperand::Unsigned(value) => Ok(*value),
        other => Err(format!("bad tag {other:?} for '{sign}'; expected u")),
    }
}

/// A `TAG_x` / `TAG_y` operand as `ArgVal`: the register number with the type index of a
/// typed register (`{tr, Reg, Type}`) packed above `REG_MASK`, as the reader of the code
/// chunk does; without a type table (stripped after compilation) a typed register is an
/// ordinary one.
// Port of erts/emulator/beam/beam_file.c:2415-2438 (read_code, register with type hint),
// OTP-29.1.1.
fn register(beam: &BeamFile, operand: &SpecificOperand) -> Result<ArgVal, String> {
    let (index, type_index) = match *operand {
        SpecificOperand::X(index) | SpecificOperand::Y(index) => (index, 0),
        SpecificOperand::TypedX { index, type_index }
        | SpecificOperand::TypedY { index, type_index } => {
            let type_index = match beam.types.as_ref() {
                Some(types) if (type_index as usize) < types.entries.len() => type_index,
                Some(types) => {
                    return Err(format!(
                        "type index {type_index} out of range ({} entries)",
                        types.entries.len()
                    ));
                }
                None => 0,
            };
            (index, type_index)
        }
        _ => return Err(format!("{operand:?} is not a register")),
    };
    if index > REG_MASK {
        return Err(format!("register {index} out of range"));
    }
    Ok(match operand {
        SpecificOperand::X(_) | SpecificOperand::TypedX { .. } => {
            ArgVal::typed_x(index, type_index)
        }
        _ => ArgVal::typed_y(index, type_index),
    })
}

/// The operands of the specific instruction `specific` as `beamasm_emit` hands them to the
/// module assembler: each operand verified and massaged according to the instruction's
/// signature (`opc[specific_op].sign`), then the variable argument list by its primitive
/// tags. `args` is cleared first.
// Port of erts/emulator/beam/jit/asm_load.c:357-640 (beam_load_emit_op), OTP-29.1.1.
pub fn beam_load_emit_op(
    state: &LoaderState<'_>,
    sign: &str,
    operands: &[SpecificOperand],
    args: &mut Vec<ArgVal>,
) -> Result<(), String> {
    let beam = state.beam();
    args.clear();
    let mut rest = operands.iter();
    for letter in sign.chars() {
        let curr = rest
            .next()
            .ok_or_else(|| format!("operand '{letter}' missing"))?;
        let arg = match (letter, curr) {
            ('n', SpecificOperand::Nil) => ArgVal::Immediate(NIL),
            ('x' | 'd' | 'S' | 's', SpecificOperand::X(_) | SpecificOperand::TypedX { .. })
            | ('y' | 'd' | 'S' | 's', SpecificOperand::Y(_) | SpecificOperand::TypedY { .. }) => {
                register(beam, curr)?
            }
            ('a' | 'c' | 's', SpecificOperand::Atom(index)) => {
                ArgVal::Immediate(Term::atom(Atom(*index)).tagged_word())
            }
            ('c' | 's', SpecificOperand::SmallInt(value)) => ArgVal::Immediate(make_small(*value)),
            ('c' | 's', SpecificOperand::Nil) => ArgVal::Immediate(NIL),
            ('c' | 's' | 'q', SpecificOperand::Literal(index)) => ArgVal::Literal(*index),
            ('t' | 'I' | 'W', operand) => ArgVal::Word(word(operand, letter)?),
            ('A', operand) => ArgVal::Word(make_arityval(word(operand, letter)?)),
            ('f' | 'j', SpecificOperand::Label(label)) => ArgVal::Label(*label),
            // `BeamLoadVerifyTag(stp, tag, TAG_u)`, then `curr->type = TAG_f`.
            ('L', operand) => ArgVal::Label(
                u32::try_from(word(operand, letter)?).map_err(|_| "label number overflow")?,
            ),
            ('e', operand) => {
                let index = word(operand, letter)?;
                if index >= beam.imports.len() as u64 {
                    return Err(format!("invalid import table index {index}"));
                }
                ArgVal::Export(index as u32)
            }
            ('b', operand) => {
                let index = word(operand, letter)?;
                if index >= beam.imports.len() as u64 {
                    return Err(format!("invalid import table index {index}"));
                }
                ArgVal::Word(state.bif_function(index as usize)? as u64)
            }
            ('P', operand) => ArgVal::Word((word(operand, letter)? + 1) * 8),
            ('l', SpecificOperand::FloatRegister(index)) => ArgVal::FReg(index * 8),
            ('F', operand) => ArgVal::FunEntry(
                u32::try_from(word(operand, letter)?).map_err(|_| "lambda index overflow")?,
            ),
            ('H', SpecificOperand::Label(label)) => ArgVal::Catch(*label),
            ('M', operand) => ArgVal::BytePtr(word(operand, letter)?),
            // `curr->type = 'I'` with the value as it is.
            ('i', SpecificOperand::SmallInt(value)) => ArgVal::Immediate(*value as u64),
            ('i', SpecificOperand::Unsigned(value)) => ArgVal::Immediate(*value),
            ('i', SpecificOperand::Atom(index)) => {
                ArgVal::Immediate(Term::atom(Atom(*index)).tagged_word())
            }
            (letter, other) => return Err(format!("bad tag {other:?} for '{letter}'")),
        };
        args.push(arg);
    }
    // The variable argument list, by its primitive tags.
    for curr in rest {
        let arg = match curr {
            SpecificOperand::SmallInt(value) => ArgVal::Immediate(make_small(*value)),
            SpecificOperand::Nil => ArgVal::Immediate(NIL),
            SpecificOperand::Atom(index) => {
                ArgVal::Immediate(Term::atom(Atom(*index)).tagged_word())
            }
            SpecificOperand::Unsigned(value) => ArgVal::Word(*value),
            // asm_load.c:604-607: `TAG_v` is `'I'` with the arity header as is.
            SpecificOperand::ArityVal(header) => ArgVal::Immediate(*header),
            SpecificOperand::Label(label) => ArgVal::Label(*label),
            SpecificOperand::X(_)
            | SpecificOperand::TypedX { .. }
            | SpecificOperand::Y(_)
            | SpecificOperand::TypedY { .. } => register(beam, curr)?,
            SpecificOperand::Literal(index) => ArgVal::Literal(*index),
            other => return Err(format!("unsupported primitive type {other:?}")),
        };
        args.push(arg);
    }
    Ok(())
}
