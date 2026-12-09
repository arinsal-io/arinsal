//! The target-independent loader side of BeamAsm: the operand verification and massaging of
//! erts/emulator/beam/jit/asm_load.c (`beam_load_emit_op`) that turns the `BeamOpArg`s of a
//! specific instruction straight into the `ArgVal`s `beamasm_emit` hands the module assembler,
//! the literals the load adds (`beamfile_add_literal`), and the coverage and error types of
//! erts/emulator/beam/jit/beam_jit_main.cpp, OTP-29.1.1. The module assembler driver itself is
//! per target (`arm`, `x86`), as erts builds jit/ with exactly one of jit/arm or jit/x86.

use arinsal_beam::BeamFile;
use arinsal_beamasm::common::args::ArgVal;
pub use arinsal_beamops::LoaderState;
use arinsal_beamops::{
    BeamOpArg, TAG_A, TAG_F, TAG_I, TAG_L, TAG_N, TAG_P, TAG_Q, TAG_TO_LETTER, TAG_U, TAG_V, TAG_X,
    TAG_Y,
};
use arinsal_term::{Atom, Term};

/// `beam->types.entries` as the module assembler's types: the module's type table, or
/// `init_fallback_type_table`'s single "any" entry.
// Port of erts/emulator/beam/jit/beam_jit_types.hpp:119-150 (BeamArgType over BeamType),
// OTP-29.1.1.
pub(crate) fn beam_types(beam: &BeamFile) -> Vec<arinsal_beamasm::common::types::ArgType> {
    beam.types().iter().map(beam_arg_type).collect()
}

/// `BeamArgType(beam->types.entries[index])`.
// Port of erts/emulator/beam/jit/beam_jit_types.hpp:119-150 (BeamArgType), OTP-29.1.1.
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
pub(crate) fn beam_type(beam: &BeamFile, index: u32) -> arinsal_beamasm::common::types::ArgType {
    beam.types()
        .get(index as usize)
        .map_or(arinsal_beamasm::common::types::ArgType::ANY, beam_arg_type)
}

fn beam_arg_type(entry: &arinsal_beam::BeamType) -> arinsal_beamasm::common::types::ArgType {
    use arinsal_beam::{BEAM_TYPE_HAS_LOWER_BOUND, BEAM_TYPE_HAS_UNIT, BEAM_TYPE_HAS_UPPER_BOUND};
    arinsal_beamasm::common::types::ArgType {
        union_bits: entry.type_union as u16,
        min: (entry.metadata_flags & BEAM_TYPE_HAS_LOWER_BOUND != 0).then_some(entry.min),
        max: (entry.metadata_flags & BEAM_TYPE_HAS_UPPER_BOUND != 0).then_some(entry.max),
        unit: if entry.metadata_flags & BEAM_TYPE_HAS_UNIT != 0 {
            u16::from(entry.size_unit)
        } else {
            1
        },
    }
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
#[inline(always)]
fn make_small(value: i64) -> u64 {
    ((value as u64) << 4) | 0xf
}

/// `make_arityval(arity)` (`make_arityval_zero()` for zero).
#[inline(always)]
fn make_arityval(arity: u64) -> u64 {
    arity << 6
}

#[inline(always)]
fn tag_letter(tag: u8) -> char {
    TAG_TO_LETTER.get(usize::from(tag)).copied().unwrap_or('?')
}

#[cold]
#[inline(never)]
fn err_missing_operand(letter: u8) -> Box<str> {
    format!("operand '{}' missing", char::from(letter)).into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_expected_tag(tag: u8, wanted: u8, slot: u8) -> Box<str> {
    format!(
        "bad tag {} for operand '{}'; expected {}",
        tag_letter(tag),
        char::from(slot),
        tag_letter(wanted)
    )
    .into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_bad_tag(tag: u8, slot: u8) -> Box<str> {
    match slot {
        b'c' => format!("bad tag {} for tagged constant", tag_letter(tag)),
        b's' => format!("bad tag {} for general source", tag_letter(tag)),
        b'd' | b'S' => format!("bad tag {} for destination", tag_letter(tag)),
        b'j' => format!(
            "bad tag {}; expected {} or {}",
            tag_letter(tag),
            tag_letter(TAG_F),
            tag_letter(TAG_P)
        ),
        other => format!("bad tag {} for '{}'", tag_letter(tag), char::from(other)),
    }
    .into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_invalid_import(index: u64) -> Box<str> {
    format!("invalid import table index {index}").into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_bad_sign(letter: u8) -> Box<str> {
    format!("bad argument tag: {}", char::from(letter)).into_boxed_str()
}

#[cold]
#[inline(never)]
fn err_bad_primitive(tag: u8) -> Box<str> {
    format!("unsupported primitive type '{}'", tag_letter(tag)).into_boxed_str()
}

#[inline(always)]
fn verify_tag(tag: u8, wanted: u8, slot: u8) -> Result<(), Box<str>> {
    if tag == wanted {
        Ok(())
    } else {
        Err(err_expected_tag(tag, wanted, slot))
    }
}

/// The operand part of `beam_load_emit_op`: verifies the operands of `tmp_op` against the
/// specific instruction's signature and massages them in place into the `ArgVal`s the
/// emitters read, returning an 8-byte `Box<str>` error so the common `Ok` path needs no
/// 24-byte `String` return slot on the stack.
// Port of erts/emulator/beam/jit/asm_load.c:357-620 (beam_load_emit_op), OTP-29.1.1.
pub(crate) fn beam_load_massage_op<'a>(
    state: &mut LoaderState,
    sign: &str,
    operands: &'a mut [BeamOpArg],
) -> Result<&'a [ArgVal], Box<str>> {
    let imports_len = state.beam().imports.count() as u64;
    let sign_bytes = sign.as_bytes();
    if operands.len() < sign_bytes.len() {
        return Err(err_missing_operand(sign_bytes[operands.len()]));
    }
    crate::raw::massage_in_place(operands, |i, curr| match sign_bytes.get(i) {
        Some(&letter) => massage_sign_operand(state, imports_len, letter, curr),
        None => massage_var_operand(curr),
    })
}

/// One operand of the signature part of the `beam_load_emit_op` loop.
// Port of erts/emulator/beam/jit/asm_load.c:375-588 (beam_load_emit_op), OTP-29.1.1.
#[inline(always)]
fn massage_sign_operand(
    state: &mut LoaderState,
    imports_len: u64,
    letter: u8,
    curr: BeamOpArg,
) -> Result<ArgVal, Box<str>> {
    let tag = curr.ty;
    let val = curr.val;
    Ok(match letter {
        b'n' => {
            verify_tag(tag, TAG_N, b'n')?;
            ArgVal::immed(NIL)
        }
        // `beamcodereader_read_next` already validated register & type indices and packed
        // `reg | (type_index << 10)` into `curr.val`, as `ArgVal::xreg`/`yreg` keep it.
        b'x' => {
            verify_tag(tag, TAG_X, b'x')?;
            ArgVal::xreg(val as u32)
        }
        b'y' => {
            verify_tag(tag, TAG_Y, b'y')?;
            ArgVal::yreg(val as u32)
        }
        b'a' => {
            verify_tag(tag, TAG_A, b'a')?;
            ArgVal::immed(Term::atom(Atom(val as u32)).tagged_word())
        }
        b'c' => match tag {
            TAG_I => ArgVal::immed(make_small(val as i64)),
            TAG_A => ArgVal::immed(Term::atom(Atom(val as u32)).tagged_word()),
            TAG_N => ArgVal::immed(NIL),
            TAG_Q => ArgVal::literal(val as i64),
            _ => return Err(err_bad_tag(tag, b'c')),
        },
        b's' => match tag {
            TAG_X => ArgVal::xreg(val as u32),
            TAG_Y => ArgVal::yreg(val as u32),
            TAG_I => ArgVal::immed(make_small(val as i64)),
            TAG_A => ArgVal::immed(Term::atom(Atom(val as u32)).tagged_word()),
            TAG_N => ArgVal::immed(NIL),
            TAG_Q => ArgVal::literal(val as i64),
            _ => return Err(err_bad_tag(tag, b's')),
        },
        b'd' | b'S' => match tag {
            TAG_X => ArgVal::xreg(val as u32),
            TAG_Y => ArgVal::yreg(val as u32),
            _ => return Err(err_bad_tag(tag, letter)),
        },
        b't' | b'I' | b'W' => {
            verify_tag(tag, TAG_U, letter)?;
            ArgVal::word(val)
        }
        b'A' => {
            verify_tag(tag, TAG_U, b'A')?;
            ArgVal::word(make_arityval(val))
        }
        b'f' => {
            verify_tag(tag, TAG_F, b'f')?;
            ArgVal::label(val as u32)
        }
        b'j' => match tag {
            TAG_P => ArgVal::label(0),
            TAG_F => ArgVal::label(val as u32),
            _ => return Err(err_bad_tag(tag, b'j')),
        },
        // `BeamLoadVerifyTag(stp, tag, TAG_u)`, define label, `curr->type = TAG_f`.
        b'L' => {
            verify_tag(tag, TAG_U, b'L')?;
            ArgVal::label(state.define_label(val)?)
        }
        b'e' => {
            verify_tag(tag, TAG_U, b'e')?;
            if val >= imports_len {
                return Err(err_invalid_import(val));
            }
            ArgVal::export(val as u32)
        }
        b'b' => {
            verify_tag(tag, TAG_U, b'b')?;
            if val >= imports_len {
                return Err(err_invalid_import(val));
            }
            ArgVal::word(state.bif_function(val as usize)? as u64)
        }
        b'P' => {
            verify_tag(tag, TAG_U, b'P')?;
            ArgVal::word((val + 1) * 8)
        }
        b'l' => {
            verify_tag(tag, TAG_L, b'l')?;
            ArgVal::freg((val as u32) * 8)
        }
        b'q' => {
            verify_tag(tag, TAG_Q, b'q')?;
            ArgVal::literal(val as i64)
        }
        b'F' => {
            verify_tag(tag, TAG_U, b'F')?;
            ArgVal::fun_entry(val as u32)
        }
        b'H' => {
            verify_tag(tag, TAG_F, b'H')?;
            ArgVal::catch(val as u32)
        }
        b'M' => ArgVal::byte_ptr(val),
        // `curr->type = 'I'` with the value as it is (global atoms carry untagged index in
        // `TAG_A`, so tag them here).
        b'i' => match tag {
            TAG_A => ArgVal::immed(Term::atom(Atom(val as u32)).tagged_word()),
            _ => ArgVal::immed(val),
        },
        other => return Err(err_bad_sign(other)),
    })
}

/// One operand of the variable argument list, by its primitive tag.
// Port of erts/emulator/beam/jit/asm_load.c:593-620 (beam_load_emit_op), OTP-29.1.1.
#[inline(always)]
fn massage_var_operand(curr: BeamOpArg) -> Result<ArgVal, Box<str>> {
    let val = curr.val;
    Ok(match curr.ty {
        TAG_I => ArgVal::immed(make_small(val as i64)),
        TAG_N => ArgVal::immed(NIL),
        TAG_A => ArgVal::immed(Term::atom(Atom(val as u32)).tagged_word()),
        // asm_load.c:604-607: `TAG_v` is `'I'` with the arity header as is.
        TAG_V => ArgVal::immed(val),
        TAG_U => ArgVal::word(val),
        TAG_F => ArgVal::label(val as u32),
        TAG_X => ArgVal::xreg(val as u32),
        TAG_Y => ArgVal::yreg(val as u32),
        TAG_Q => ArgVal::literal(val as i64),
        other => return Err(err_bad_primitive(other)),
    })
}
