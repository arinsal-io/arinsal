//! Atom and binary conversion BIFs of erl_unicode.c (the atom half of erl_unicode.c).
//!
//! Port of erts/emulator/beam/erl_unicode.c (atom_to_binary_2, binary_to_atom_2,
//! binary_to_existing_atom_2, unicode_bin_is_7bit_1), OTP-29.1.1. Every body is a
//! `bif_table[].f` entry with `(c_p, reg, I)`.

use crate::natives::bif::{bif_badarg, bif_system_limit};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{AtomEncoding, AtomError, ErtsCodePtr, Term, TermBuilder, atoms, global_atoms};

fn encoding(term: Term) -> Option<AtomEncoding> {
    let name = term.as_atom().and_then(|atom| global_atoms().text(atom))?;
    match name {
        "utf8" | "unicode" => Some(AtomEncoding::Utf8),
        "latin1" => Some(AtomEncoding::Latin1),
        _ => None,
    }
}

/// `atom_to_binary/2`.
// Port of erts/emulator/beam/erl_unicode.c (atom_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn atom_to_binary_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let mut process = crate::CP::bif_p(c_p);
    let [term, encoding_term] = crate::bif_table::bif_args::<2>(reg);
    let (Some(atom), Some(encoding)) = (term.as_atom(), encoding(encoding_term)) else {
        return bif_badarg(c_p);
    };
    let table = global_atoms();
    if encoding == AtomEncoding::Utf8 {
        return crate::native_hooks::from_raw(
            table
                .utf8_literal(atom)
                .map_or_else(|| bif_badarg(c_p).tagged_word(), crate::native_hooks::raw),
        );
    }
    crate::native_hooks::from_raw(match table.latin1_is_stored(atom) {
        Some(true) => table
            .utf8_literal(atom)
            .map_or_else(|| bif_badarg(c_p).tagged_word(), crate::native_hooks::raw),
        Some(false) => {
            let Some(bytes) = table.latin1_bytes(atom) else {
                return bif_badarg(c_p);
            };
            crate::native_hooks::raw(
                TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(process.heap_mut()))
                    .binary(&bytes),
            )
        }
        None => bif_badarg(c_p).tagged_word(),
    })
}

/// `binary_to_atom/2`.
// Port of erts/emulator/beam/erl_unicode.c (binary_to_atom_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_atom_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(atom_from_binary(c_p, reg, false))
}

/// `binary_to_existing_atom/2`.
// Port of erts/emulator/beam/erl_unicode.c (binary_to_existing_atom_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_existing_atom_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(atom_from_binary(c_p, reg, true))
}

fn atom_from_binary(c_p: *mut ProcessHeader, reg: *mut Term, existing: bool) -> u64 {
    let [binary, encoding_term] = crate::bif_table::bif_args::<2>(reg);
    let Some(encoding) = encoding(encoding_term) else {
        return bif_badarg(c_p).tagged_word();
    };
    // erts_get_aligned_binary_bytes: an unaligned binary is copied; tail bits give NULL.
    let atom = arinsal_term::erl_bits::with_aligned_bytes(binary, |bytes| {
        if existing {
            global_atoms()
                .existing(bytes, encoding)
                .ok_or(AtomError::BadEncoding)
        } else {
            global_atoms().put(bytes, encoding, false)
        }
    });
    match atom {
        Some(Ok(atom)) => crate::native_hooks::raw(Term::atom(atom)),
        Some(Err(AtomError::TooLong | AtomError::SystemLimit)) => {
            bif_system_limit(c_p).tagged_word()
        }
        Some(Err(AtomError::BadEncoding)) | None => bif_badarg(c_p).tagged_word(),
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
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(if is_7bit {
        atoms::TRUE
    } else {
        atoms::FALSE
    })))
}
