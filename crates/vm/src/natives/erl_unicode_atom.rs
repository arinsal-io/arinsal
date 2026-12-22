// Port of erts/emulator/beam/erl_unicode.c.
//! Atom and binary conversion BIFs.
//!
//! Port of erts/emulator/beam/erl_unicode.c (atom_to_binary_2, binary_to_atom_2,
//! binary_to_existing_atom_2, unicode_bin_is_7bit_1), OTP-29.1.1. Every body is a
//! `bif_table[].f` entry with `(c_p, reg, I)`.

use crate::natives::bif::{bif_badarg, bif_system_limit};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{
    AtomEncoding, AtomError, ErtsCodePtr, ProcessHeapHandle, Term, TermBuilder, atoms, global_atoms,
};

/// `atom_to_binary/2`.
// Port of erts/emulator/beam/erl_unicode.c (atom_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn atom_to_binary_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [term, enc] = crate::bif_table::bif_args::<2>(reg);
    let Some(atom) = term.as_atom() else {
        return bif_badarg(c_p);
    };
    let ap = global_atoms().atom_tab(atom);
    if enc == Term::atom(atoms::UTF8) || enc == Term::atom(atoms::UNICODE) {
        ap.bin()
    } else if enc == Term::atom(atoms::LATIN1) {
        let Ok(chars) = usize::try_from(ap.latin1_chars()) else {
            return bif_badarg(c_p);
        };
        if chars == ap.utf8_len() {
            ap.bin()
        } else {
            atom_to_latin1_binary(c_p, atom, chars)
        }
    } else {
        bif_badarg(c_p)
    }
}

/// `erts_new_binary` and `erts_utf8_to_latin1` for a name of `chars` characters that is not
/// ASCII. Out of line: inlined, its frame is set up for every atom.
// Port of erts/emulator/beam/erl_unicode.c (atom_to_binary_2), OTP-29.1.1.
#[inline(never)]
fn atom_to_latin1_binary(c_p: *mut ProcessHeader, atom: arinsal_term::Atom, chars: usize) -> Term {
    let mut process = crate::CP::bif_p(c_p);
    TermBuilder::new(&mut ProcessHeapHandle(process.heap_mut())).binary_from_fn(chars, |bytes| {
        arinsal_term::erts_utf8_to_latin1(bytes, global_atoms().text(atom).as_bytes());
    })
}

/// `binary_to_atom/2`.
// Port of erts/emulator/beam/erl_unicode.c (binary_to_atom_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_atom_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    atom_from_binary(c_p, reg, false)
}

/// `binary_to_existing_atom/2`.
// Port of erts/emulator/beam/erl_unicode.c (binary_to_existing_atom_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_existing_atom_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    atom_from_binary(c_p, reg, true)
}

// Port of erts/emulator/beam/erl_unicode.c:1963 (binary_to_atom), OTP-29.1.1.
#[inline(always)]
fn atom_from_binary(c_p: *mut ProcessHeader, reg: *mut Term, existing: bool) -> Term {
    let [binary, enc] = crate::bif_table::bif_args::<2>(reg);
    // erts_get_aligned_binary_bytes: an unaligned binary is copied; tail bits give NULL.
    let atom = arinsal_term::erl_bits::with_aligned_bytes(binary, |bytes| {
        let encoding = if enc == Term::atom(atoms::LATIN1) {
            AtomEncoding::Latin1
        } else if enc == Term::atom(atoms::UTF8) || enc == Term::atom(atoms::UNICODE) {
            AtomEncoding::Utf8
        } else {
            return Err(AtomError::BadEncoding);
        };
        if existing {
            global_atoms()
                .existing(bytes, encoding)
                .ok_or(AtomError::BadEncoding)
        } else {
            global_atoms().put(bytes, encoding, false)
        }
    });
    match atom {
        Some(Ok(atom)) => Term::atom(atom),
        Some(Err(AtomError::TooLong | AtomError::SystemLimit)) => bif_system_limit(c_p),
        Some(Err(AtomError::BadEncoding)) | None => bif_badarg(c_p),
    }
}

/// `unicode:bin_is_7bit/1`.
// Port of erts/emulator/beam/erl_unicode.c (unicode_bin_is_7bit_1), OTP-29.1.1.
pub(crate) extern "C" fn bin_is_7bit_1(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [term] = crate::bif_table::bif_args::<1>(reg);
    let is_7bit =
        arinsal_term::erl_bits::with_aligned_bytes(term, |bytes| bytes.iter().all(u8::is_ascii))
            .unwrap_or(false);
    Term::atom(if is_7bit { atoms::TRUE } else { atoms::FALSE })
}
