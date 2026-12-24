//! `atom_to_list/1`, `list_to_atom/1` and `list_to_existing_atom/1`.
//!
//! Port of erts/emulator/beam/bif.c (atom_to_list_1, list_to_atom_1, list_to_existing_atom_1),
//! OTP-29.1.1.

use super::bif_h::bif_badarg;
use super::bif_h::bif_system_limit;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::AtomEncoding;
use arinsal_term::AtomError;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::TermBuilder;
use arinsal_term::global_atoms;

/// `atom_to_list/1`.
// Port of erts/emulator/beam/bif.c (atom_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn atom_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term] = bif_args::<1>(reg);
    let Some(name) = term.as_atom().map(|atom| global_atoms().text(atom)) else {
        return bif_badarg(c_p);
    };
    let count = name.chars().count();
    let list = TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
        .reserve_cons_list(count);
    let values = name
        .chars()
        .rev()
        .map(|character| Term::small(i64::from(character as u32)).expect("Unicode point is small"));
    list.prepend_exact_with_tail(values, Term::NIL)
}

const MAX_ATOM_CHARACTERS: usize = 255;

const MAX_ATOM_BYTES: usize = MAX_ATOM_CHARACTERS * 4;

fn unicode_list_bytes(list: Term, bytes: &mut [u8; MAX_ATOM_BYTES]) -> Result<usize, bool> {
    let mut written = 0;
    let mut characters = 0;
    let mut tail = list;
    while let Ok(cons) = arinsal_term::raw::Cons::try_from(tail) {
        if characters == MAX_ATOM_CHARACTERS {
            return Err(true);
        }
        let Some(value) = cons
            .head()
            .as_small()
            .and_then(|value| u32::try_from(value).ok())
        else {
            return Err(false);
        };
        let character = char::from_u32(value).ok_or(false)?;
        let mut encoded = [0; 4];
        let encoded = character.encode_utf8(&mut encoded).as_bytes();
        let Some(destination) = bytes.get_mut(written..written + encoded.len()) else {
            return Err(true);
        };
        destination.copy_from_slice(encoded);
        written += encoded.len();
        characters += 1;
        tail = cons.tail();
    }
    if tail != Term::NIL {
        return Err(false);
    }
    Ok(written)
}

/// `list_to_atom/1`.
// Port of erts/emulator/beam/bif.c (list_to_atom_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_atom_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    atom_from_list(c_p, reg, false)
}

/// `list_to_existing_atom/1`.
// Port of erts/emulator/beam/bif.c (list_to_existing_atom_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_existing_atom_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    atom_from_list(c_p, reg, true)
}

fn atom_from_list(c_p: *mut ProcessHeader, reg: *mut Term, existing: bool) -> Term {
    let [list] = bif_args::<1>(reg);
    let mut bytes = [0; MAX_ATOM_BYTES];
    let written = match unicode_list_bytes(list, &mut bytes) {
        Ok(written) => written,
        Err(true) if !existing => return bif_system_limit(c_p),
        Err(_) => return bif_badarg(c_p),
    };
    if existing {
        return global_atoms()
            .existing(&bytes[..written], AtomEncoding::Utf8)
            .map_or_else(|| bif_badarg(c_p), Term::atom);
    }
    match global_atoms().put(&bytes[..written], AtomEncoding::Utf8, false) {
        Ok(atom) => Term::atom(atom),
        Err(AtomError::TooLong | AtomError::SystemLimit) => bif_system_limit(c_p),
        Err(AtomError::BadEncoding) => bif_badarg(c_p),
    }
}
