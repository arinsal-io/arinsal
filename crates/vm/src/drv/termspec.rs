//! `ErlDrvTermData` words and the term specification of `erl_drv_output_term`.
//!
//! Drivers treat the words returned by `driver_mk_atom`, `driver_mk_port`,
//! `driver_connected` and `driver_caller` as opaque and hand them back in a
//! specification. Here an atom is `index << 6 | 0xb` into a table of this crate,
//! a pid is `data << 4 | 3` and a port `id << 4 | 7`. The VM builds the term of a
//! specification (io.c driver_deliver_term) with the argument readers here.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::drv::binary::{self, ErlDrvBinary};
use crate::drv::mem;

/// `NIL` as an `ErlDrvTermData` (`driver_term_nil`).
pub(crate) const NIL: usize = 0x3b;
const ATOM_TAG: usize = 0x0b;

struct Atoms {
    names: Vec<String>,
    index: HashMap<String, usize>,
}

fn atoms() -> &'static Mutex<Atoms> {
    static ATOMS: OnceLock<Mutex<Atoms>> = OnceLock::new();
    ATOMS.get_or_init(|| {
        Mutex::new(Atoms {
            names: Vec::new(),
            index: HashMap::new(),
        })
    })
}

/// `driver_mk_atom`: Latin-1 text to an atom word (io.c erts_atom_put).
pub(crate) fn mk_atom(text: &[u8]) -> usize {
    let name: String = text.iter().map(|&b| char::from(b)).collect();
    let mut atoms = atoms().lock().unwrap();
    let next = atoms.names.len();
    let index = *atoms.index.entry(name.clone()).or_insert(next);
    if index == next {
        atoms.names.push(name);
    }
    index << 6 | ATOM_TAG
}

/// Name of a `driver_mk_atom` word, `None` for any other word (`is_not_atom`).
pub fn atom_name(word: usize) -> Option<String> {
    if word & 0x3f != ATOM_TAG {
        return None;
    }
    atoms().lock().unwrap().names.get(word >> 6).cloned()
}

/// Pid word of the process-table `data`.
pub(crate) fn mk_pid(data: u64) -> usize {
    (data << 4 | 3) as usize
}

/// Process-table data of a pid word.
pub fn pid_data(word: usize) -> Option<u64> {
    (word & 15 == 3).then_some(word as u64 >> 4)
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

/// `&b->orig_bytes[offset]`, `size` bytes, of an `ERL_DRV_BINARY` argument with `b` as its
/// Binary; the caller checked `size + offset <= b->orig_size`.
pub fn arg_binary_part<'a>(word: usize, offset: usize, size: usize) -> crate::drv::VecPart<'a> {
    let bin = word as *mut ErlDrvBinary;
    crate::drv::VecPart::new(
        bin,
        mem::slice(binary::bytes_ptr(bin).wrapping_add(offset), size),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_round_trip() {
        let pid = mk_pid((7 << 28) | 5);
        assert_eq!(pid_data(pid), Some((7 << 28) | 5));
        assert_eq!(port_id(pid), None);
        let port = arinsal_term::Term::port(9).unwrap();
        assert_eq!(port_id(port.tagged_word() as usize), Some(port));
        assert_eq!(atom_name(mk_atom(b"ok")).as_deref(), Some("ok"));
        assert_eq!(atom_name(mk_pid(1)), None);
    }
}
