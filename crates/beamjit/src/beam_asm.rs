//! The target-independent loader side of BeamAsm: the operand verification and massaging of
//! erts/emulator/beam/jit/asm_load.c (`beam_load_emit_op`) that turns the `BeamOpArg`s of a
//! specific instruction straight into the `ArgVal`s `beamasm_emit` hands the module assembler,
//! the literals the load adds (`beamfile_add_literal`), and the coverage and error types of
//! erts/emulator/beam/jit/beam_jit_main.cpp, OTP-29.1.1. The module assembler driver itself is
//! per target (`arm`, `x86`), as erts builds jit/ with exactly one of jit/arm or jit/x86.

use arinsal_beam as beam;
use arinsal_beamasm::common::args::ArgVal;
pub use arinsal_beamops::LoaderState;
use arinsal_beamops::{
    BeamOpArg, LoadCodeError, TAG_A, TAG_F, TAG_I, TAG_N, TAG_P, TAG_Q, TAG_TO_LETTER, TAG_U,
    TAG_V, TAG_X, TAG_Y,
};
use arinsal_term::{Atom, Term};

/// Error returned for invalid input files or module-wide emission failures.
#[derive(Debug, thiserror::Error)]
pub enum CompileError {
    /// BEAM parser error.
    #[error("BEAM parse failed: {0:?}")]
    Parse(arinsal_beamops::BeamFileReadError),
    /// Coverage traversal or file loading failed.
    #[error("I/O at {0}: {1}")]
    Io(String, String),
    /// A `BeamLoadError*` of the loader, already reported to the logger at its site.
    #[error("{0}")]
    Load(#[from] arinsal_beamops::LoadCodeError),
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

/// `tag_to_letter[tag]`, as `BeamLoadVerifyTag` compares (and prints) it for the operands
/// the signature names by letter.
#[inline(always)]
fn tag_letter(tag: u8) -> u64 {
    TAG_TO_LETTER[usize::from(tag)] as u64
}

/// `BeamLoadVerifyTag(stp, actual, expected)` at asm_load.c line `line`.
// Port of erts/emulator/beam/beam_load.h:101-104 (BeamLoadVerifyTag), OTP-29.1.1.
#[inline(always)]
fn verify_tag(
    state: &LoaderState,
    line: u32,
    actual: u64,
    expected: u64,
) -> Result<(), LoadCodeError> {
    if actual == expected {
        Ok(())
    } else {
        Err(bad_tag(state, line, actual, expected))
    }
}

#[cold]
#[inline(never)]
fn bad_tag(state: &LoaderState, line: u32, actual: u64, expected: u64) -> LoadCodeError {
    state.beam_load_error(line, format!("bad tag {actual}; expected {expected}"))
}

#[cold]
#[inline(never)]
fn bad_tag_for(state: &LoaderState, line: u32, tag: u8, what: &str) -> LoadCodeError {
    state.beam_load_error(line, format!("bad tag {tag} for {what}"))
}

#[cold]
#[inline(never)]
fn invalid_import(state: &LoaderState, line: u32, index: u64) -> LoadCodeError {
    state.beam_load_error(line, format!("invalid import table index {}", index as i32))
}

/// The `'s'` operand's literal whose word `loader_tag` reads as a register.
#[cold]
#[inline(never)]
fn confused_with_register(state: &LoaderState, term: Term) -> LoadCodeError {
    let mut text = b"the term '".to_vec();
    arinsal_arith::printf_term::erts_printf_t(&mut text, term, -1);
    text.extend_from_slice(b"' would be confused with a register");
    state.beam_load_error(441, String::from_utf8_lossy(&text))
}

/// `BeamLoadError1(stp, "failed to emit asm for %d", stp->specific_op)`: `beamasm_emit` (or a
/// piece of the emitter the driver runs around it) failed.
// Port of erts/emulator/beam/jit/asm_load.c:664-667 (beam_load_emit_op), OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn failed_to_emit(state: &LoaderState) -> LoadCodeError {
    state.beam_load_error(666, format!("failed to emit asm for {}", state.specific_op))
}

/// `BeamLoadError2(stp, "debug_line index %u out of range (only %u entries)", ...)`.
// Port of erts/emulator/beam/jit/asm_load.c:719-723 (beam_load_emit_op, op_i_debug_line_IIt),
// OTP-29.1.1.
#[cold]
#[inline(never)]
pub(crate) fn debug_line_out_of_range(
    state: &LoaderState,
    index: usize,
    item_count: usize,
) -> LoadCodeError {
    state.beam_load_error(
        720,
        format!(
            "debug_line index {} out of range (only {} entries)",
            index as u32, item_count as u32
        ),
    )
}

/// The operand part of `beam_load_emit_op`: verifies the operands of `tmp_op` against the
/// specific instruction's signature and massages them in place into the `ArgVal`s the
/// emitters read. A failure is reported at its site (`BeamLoadError*`).
// Port of erts/emulator/beam/jit/asm_load.c:357-620 (beam_load_emit_op), OTP-29.1.1.
// Inlined into each `load_code` loop (the load and the optimizing tier's replay), so the
// load compiles to one loop with the emitter in it, as with a single caller.
#[inline(always)]
pub(crate) fn beam_load_massage_op<'a>(
    state: &mut LoaderState,
    sign: &str,
    operands: &'a mut [BeamOpArg],
) -> Result<&'a [ArgVal], LoadCodeError> {
    let imports_len = state.beam().imports.count() as u64;
    let sign_bytes = sign.as_bytes();
    // `ASSERT(arg < stp->genop->arity)`: the specific instruction was selected for this arity.
    debug_assert!(operands.len() >= sign_bytes.len());
    crate::raw::massage_in_place(operands, |i, curr| match sign_bytes.get(i) {
        Some(&letter) => massage_sign_operand(state, imports_len, letter, curr),
        None => massage_var_operand(state, curr),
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
) -> Result<ArgVal, LoadCodeError> {
    let tag = curr.ty;
    let val = curr.val;
    let sign = u64::from(letter);
    Ok(match letter {
        b'n' => {
            verify_tag(state, 386, tag_letter(tag), sign)?;
            ArgVal::immed(NIL)
        }
        // `beamcodereader_read_next` already validated register & type indices and packed
        // `reg | (type_index << 10)` into `curr.val`, as `ArgVal::xreg`/`yreg` keep it.
        b'x' => {
            verify_tag(state, 390, tag_letter(tag), sign)?;
            ArgVal::xreg(val as u32)
        }
        b'y' => {
            verify_tag(state, 390, tag_letter(tag), sign)?;
            ArgVal::yreg(val as u32)
        }
        b'a' => {
            verify_tag(state, 393, tag_letter(tag), sign)?;
            ArgVal::immed(Term::atom(Atom(val as u32)).tagged_word())
        }
        b'c' => match tag {
            TAG_I => ArgVal::immed(make_small(val as i64)),
            TAG_A => ArgVal::immed(Term::atom(Atom(val as u32)).tagged_word()),
            TAG_N => ArgVal::immed(NIL),
            TAG_Q => ArgVal::literal(val as i64),
            _ => return Err(bad_tag_for(state, 412, tag, "tagged constant")),
        },
        b's' => match tag {
            TAG_X => ArgVal::xreg(val as u32),
            TAG_Y => ArgVal::yreg(val as u32),
            TAG_I => ArgVal::immed(make_small(val as i64)),
            TAG_A => ArgVal::immed(Term::atom(Atom(val as u32)).tagged_word()),
            TAG_N => ArgVal::immed(NIL),
            TAG_Q => {
                // `loader_tag(term)` is `LOADER_X_REG` / `LOADER_Y_REG`: the immediate pid and
                // port tags.
                let term = beam::beamfile_get_literal(state.beam(), val as i64);
                if term.is_pid() || term.is_port() {
                    return Err(confused_with_register(state, term));
                }
                ArgVal::literal(val as i64)
            }
            _ => return Err(bad_tag_for(state, 448, tag, "general source")),
        },
        b'd' | b'S' => match tag {
            TAG_X => ArgVal::xreg(val as u32),
            TAG_Y => ArgVal::yreg(val as u32),
            _ => return Err(bad_tag_for(state, 462, tag, "destination")),
        },
        b't' | b'I' | b'W' => {
            verify_tag(state, 484, u64::from(tag), u64::from(TAG_U))?;
            ArgVal::word(val)
        }
        b'A' => {
            verify_tag(state, 487, u64::from(tag), u64::from(TAG_U))?;
            ArgVal::word(make_arityval(val))
        }
        b'f' => {
            verify_tag(state, 492, tag_letter(tag), sign)?;
            ArgVal::label(val as u32)
        }
        b'j' => match tag {
            TAG_P => ArgVal::label(0),
            TAG_F => ArgVal::label(val as u32),
            _ => {
                return Err(state
                    .beam_load_error(503, format!("bad tag {tag}; expected {TAG_F} or {TAG_P}")));
            }
        },
        // `BeamLoadVerifyTag(stp, tag, TAG_u)`, define label, `curr->type = TAG_f`.
        b'L' => {
            verify_tag(state, 515, u64::from(tag), u64::from(TAG_U))?;
            ArgVal::label(state.define_label(val)?)
        }
        b'e' => {
            verify_tag(state, 533, u64::from(tag), u64::from(TAG_U))?;
            if val >= imports_len {
                return Err(invalid_import(state, 535, val));
            }
            ArgVal::export(val as u32)
        }
        b'b' => {
            verify_tag(state, 541, u64::from(tag), u64::from(TAG_U))?;
            if val >= imports_len {
                return Err(invalid_import(state, 543, val));
            }
            ArgVal::word(state.bif_function(val as usize)? as u64)
        }
        b'P' => {
            verify_tag(state, 551, u64::from(tag), u64::from(TAG_U))?;
            ArgVal::word((val + 1) * 8)
        }
        b'l' => {
            verify_tag(state, 555, tag_letter(tag), sign)?;
            ArgVal::freg((val as u32) * 8)
        }
        b'q' => {
            verify_tag(state, 559, u64::from(tag), u64::from(TAG_Q))?;
            ArgVal::literal(val as i64)
        }
        b'F' => {
            verify_tag(state, 562, u64::from(tag), u64::from(TAG_U))?;
            ArgVal::fun_entry(val as u32)
        }
        b'H' => {
            verify_tag(state, 566, u64::from(tag), u64::from(TAG_F))?;
            ArgVal::catch(val as u32)
        }
        b'M' => ArgVal::byte_ptr(val),
        // `curr->type = 'I'` with the value as it is (global atoms carry untagged index in
        // `TAG_A`, so tag them here).
        b'i' => match tag {
            TAG_A => ArgVal::immed(Term::atom(Atom(val as u32)).tagged_word()),
            _ => ArgVal::immed(val),
        },
        other => {
            return Err(state.beam_load_error(576, format!("bad argument tag: {other}")));
        }
    })
}

/// One operand of the variable argument list, by its primitive tag.
// Port of erts/emulator/beam/jit/asm_load.c:593-620 (beam_load_emit_op), OTP-29.1.1.
#[inline(always)]
fn massage_var_operand(state: &LoaderState, curr: BeamOpArg) -> Result<ArgVal, LoadCodeError> {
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
        other => {
            return Err(state.beam_load_error(
                616,
                format!(
                    "unsupported primitive type '{}'",
                    TAG_TO_LETTER[usize::from(other)]
                ),
            ));
        }
    })
}
