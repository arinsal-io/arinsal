//! `ErlDrvTermData` words and the term specification of `erl_drv_output_term`.
//!
//! Drivers treat the words returned by `driver_mk_atom`, `driver_mk_port`,
//! `driver_connected` and `driver_caller` as opaque and hand them back in a
//! specification. These are native immediate terms. The VM builds the term of a
//! specification with the argument readers here.
// Port of erts/emulator/beam/io.c (driver_deliver_term, driver_mk_atom), OTP-29.1.1.

use crate::drv::binary::ErlDrvBinary;
use crate::drv::mem;
use arinsal_term::{AtomEncoding, Term, global_atoms};

/// `NIL` as an `ErlDrvTermData` (`driver_term_nil`).
pub(crate) const NIL: usize = 0x3b;
/// `driver_mk_atom`: Latin-1 text to an atom word (io.c erts_atom_put).
pub(crate) fn mk_atom(text: &[u8]) -> usize {
    let atom = global_atoms()
        .put(text, AtomEncoding::Latin1, true)
        .expect("driver_mk_atom");
    Term::atom(atom).tagged_word() as usize
}

/// Atom term from its driver ABI word (`is_not_atom`).
pub(crate) fn atom(word: usize) -> Option<Term> {
    Term::from_immed_word(word as u64).filter(|term| term.as_atom().is_some())
}

/// Interpret an `ErlDrvTermData` word that contains an internal pid.
// Port of erts/emulator/beam/io.c (driver_deliver_term, is_not_internal_pid), OTP-29.1.1.
pub(crate) fn pid(word: usize) -> Option<crate::Pid> {
    Term::from_immed_word(word as u64).and_then(crate::Pid::from_term)
}

/// The port id an `ErlDrvTermData` word holds, when it is one (`is_internal_port`).
pub fn port_id(word: usize) -> Option<arinsal_term::Term> {
    arinsal_term::Term::from_immed_word(word as u64).filter(|term| term.is_port())
}

/// `*(Sint64 *) ptr` of an `ERL_DRV_INT64` argument, `None` for NULL.
pub fn arg_i64(word: usize) -> Option<i64> {
    mem::deref(word as *const i64).copied()
}

/// `*(Uint64 *) ptr` of an `ERL_DRV_UINT64` argument, `None` for NULL.
pub fn arg_u64(word: usize) -> Option<u64> {
    mem::deref(word as *const u64).copied()
}

/// `*(double *) ptr` of an `ERL_DRV_FLOAT` argument, `None` for NULL.
pub fn arg_f64(word: usize) -> Option<f64> {
    mem::deref(word as *const f64).copied()
}

/// The `len` bytes at `ptr` of a `char *, size` argument pair.
pub fn arg_bytes<'a>(ptr: usize, len: usize) -> &'a [u8] {
    mem::slice(ptr as *const u8, len)
}

/// `b->orig_size` of an `ERL_DRV_BINARY` argument, `None` for NULL.
pub fn arg_binary_size(word: usize) -> Option<usize> {
    usize::try_from(mem::deref(word as *const ErlDrvBinary)?.orig_size).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn identifiers_round_trip() {
        crate::boot::init_test_node();
        let p = crate::Pid::new(5, 7);
        let word = p.word() as usize;
        assert_eq!(pid(word), Some(p));
        assert_eq!(port_id(word), None);
        let port = arinsal_term::Term::port(9).unwrap();
        assert_eq!(port_id(port.tagged_word() as usize), Some(port));
        assert_eq!(
            atom(mk_atom(b"ok")),
            Some(Term::atom(arinsal_term::atoms::OK))
        );
        assert_eq!(atom(word), None);
    }
}
