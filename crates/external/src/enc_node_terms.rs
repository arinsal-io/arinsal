//! The terms that name a node: atoms, pids, ports and references, encoded and sized by
//! both passes (with the dist atom cache map when there is one).
//!
//! Port of erts/emulator/beam/external.c (enc_atom, encode_atom_size, enc_term_int PID_DEF,
//! PORT_DEF, REF_DEF, EXTERNAL_REF_DEF, and their encode_size_struct_int counterparts),
//! OTP-29.1.1.

use arinsal_term::{Atom, Term, global_atoms};

use crate::dist;
use crate::encode_error::EncodeError;
use crate::ext_format::{
    ATOM_INTERNAL_REF2, ATOM_INTERNAL_REF3, DFLAG_ETS_COMPRESSED, DFLAG_LOCAL_EXT, DFLAG_UTF8_ATOMS,
};
use crate::raw::Ep;

/// `enc_atom` with the atom table already in hand, one record lookup per atom.
// Port of erts/emulator/beam/external.c:2877 (enc_atom), OTP-29.1.1.
#[inline(always)]
pub(super) fn enc_atom(atoms: Atoms<'_>, atom: Atom, mut ep: Ep, dflags: u64) -> Ep {
    if dflags & DFLAG_ETS_COMPRESSED != 0 {
        return if atom.0 < 1 << 16 {
            ep.put_int8(ATOM_INTERNAL_REF2).put_int16(atom.0 as u16)
        } else {
            ep.put_int8(ATOM_INTERNAL_REF3)
                .put(&atom.0.to_be_bytes()[1..])
        };
    }
    // Port of external.c (enc_atom): an atom of the dist header's cache map is an
    // ATOM_CACHE_REF to its internal index.
    if let Some(acmp) = atoms.acmp
        && let Some(iix) = acmp.get_iix(atom)
    {
        return ep.put(&[82, iix]);
    }
    let entry = global_atoms().entry(atom);
    let name = entry.name;
    if dflags & DFLAG_UTF8_ATOMS == 0 && entry.latin1_chars >= 0 {
        let chars = entry.latin1_chars as usize;
        ep = ep.put_int8(100).put_int16(chars as u16);
        if chars == entry.len {
            ep = ep.put(name.as_bytes());
        } else {
            for character in name.chars() {
                ep = ep.put_int8(character as u8);
            }
        }
        return ep;
    }
    let bytes = name.as_bytes();
    ep = if entry.len <= 255 {
        ep.put(&[119, entry.len as u8])
    } else {
        ep.put_int8(118).put_int16(entry.len as u16)
    };
    ep.put(bytes)
}

/// The atom table and, for a dist encode, the message's atom cache map (`acmp` of erts'
/// `enc_term_int` / `encode_size_struct_int`).
#[derive(Clone, Copy)]
pub(super) struct Atoms<'a> {
    pub(super) acmp: Option<&'a dist::ErtsAtomCacheMap>,
}

// Port of erts/emulator/beam/external.c:encode_atom_size, OTP-29.1.1.
#[inline(always)]
pub(super) fn atom_size_in(
    atoms: Atoms<'_>,
    atom: Atom,
    dflags: u64,
) -> Result<usize, EncodeError> {
    if dflags & DFLAG_ETS_COMPRESSED != 0 {
        return Ok(3 + usize::from(atom.0 >= 1 << 16));
    }
    let entry = global_atoms().atom_tab(atom);
    let size = if dflags & DFLAG_UTF8_ATOMS != 0 || entry.latin1_chars() < 0 {
        let len = entry.utf8_len();
        2 + len + usize::from(len > 255)
    } else {
        3 + entry.latin1_chars() as usize
    };
    // Port of external.c (encode_atom_size): the full size is counted and the atom is
    // entered in the cache map (insert_acache_map).
    if let Some(acmp) = atoms.acmp {
        acmp.insert(atom);
    }
    Ok(size)
}

/// `enc_pid`: `enc_internal_pid` / `enc_external_pid`.
// Port of erts/emulator/beam/external.c:2967-3030 (enc_internal_pid, enc_external_pid,
// enc_pid), OTP-29.1.1.
pub(super) fn enc_pid(table: Atoms<'_>, pid: Term, ep: Ep, dflags: u64) -> Result<Ep, EncodeError> {
    let mut ep = ep.put_int8(88);
    let (number, serial, creation) = if let Some((number, serial)) = pid.as_pid() {
        let creation = if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
            // INTERNAL_LOCAL_NODE
            ep = ep.put_int8(106);
            0
        } else {
            let (sysname, creation) = arinsal_term::this_node();
            ep = enc_atom(table, sysname, ep, dflags);
            creation
        };
        (number, serial, creation)
    } else {
        let (number, serial) = pid.external_pid_number_serial();
        let (sysname, creation) = pid.external_node_name_creation();
        ep = enc_atom(table, sysname, ep, dflags);
        (number, serial, creation)
    };
    ep = ep.put_int32(number);
    ep = ep.put_int32(serial);
    Ok(ep.put_int32(creation))
}

/// `encode_pid_size`: `encode_internal_pid_size` / `encode_external_pid_size`.
// Port of erts/emulator/beam/external.c:5529-5555 (encode_pid_size), OTP-29.1.1.
pub(super) fn encode_pid_size(
    table: Atoms<'_>,
    pid: Term,
    dflags: u64,
) -> Result<usize, EncodeError> {
    let nlen = if pid.as_pid().is_some() {
        if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
            1
        } else {
            atom_size_in(table, arinsal_term::this_node().0, dflags)?
        }
    } else {
        atom_size_in(table, pid.external_node_name_creation().0, dflags)?
    };
    Ok(1 + nlen + 4 + 4 + 4)
}

/// `PORT_DEF` / `EXTERNAL_PORT_DEF` of `enc_term_int`.
// Port of erts/emulator/beam/external.c:3670-3704 (enc_term_int, PORT_DEF), OTP-29.1.1.
pub(super) fn enc_port(table: Atoms<'_>, port: Term, ep: Ep, dflags: u64) -> Ep {
    let mut ep = ep.put_int8(120);
    let (number, creation) = if let Some(number) = port.as_port() {
        let creation = if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
            // INTERNAL_LOCAL_NODE
            ep = ep.put_int8(106);
            0
        } else {
            let (sysname, creation) = arinsal_term::this_node();
            ep = enc_atom(table, sysname, ep, dflags);
            creation
        };
        (number, creation)
    } else {
        let (sysname, creation) = port.external_node_name_creation();
        ep = enc_atom(table, sysname, ep, dflags);
        (port.external_port_number(), creation)
    };
    ep = ep.put_int64(number);
    ep.put_int32(creation)
}

/// `PORT_DEF` / `EXTERNAL_PORT_DEF` of `encode_size_struct_int`.
// Port of erts/emulator/beam/external.c:5680-5695 (encode_size_struct_int, PORT_DEF),
// OTP-29.1.1.
pub(super) fn encode_port_size(
    table: Atoms<'_>,
    port: Term,
    dflags: u64,
) -> Result<usize, EncodeError> {
    let nlen = if port.as_port().is_some() {
        if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
            1
        } else {
            atom_size_in(table, arinsal_term::this_node().0, dflags)?
        }
    } else {
        atom_size_in(table, port.external_node_name_creation().0, dflags)?
    };
    Ok(1 + nlen + 8 + 4)
}

/// `EXTERNAL_REF_DEF` of `enc_term_int`.
// Port of erts/emulator/beam/external.c:3610-3624, 3654-3669 (enc_term_int,
// EXTERNAL_REF_DEF), OTP-29.1.1.
pub(super) fn enc_external_ref(table: Atoms<'_>, obj: Term, ep: Ep, dflags: u64) -> Ep {
    let mut ep = ep.put_int8(90);
    let (ref_num, i) = obj.external_ref_numbers_n();
    ep = ep.put_int16(i as u16);
    let (sysname, creation) = obj.external_node_name_creation();
    ep = enc_atom(table, sysname, ep, dflags);
    ep = ep.put_int32(creation);
    for num in &ref_num[..i] {
        ep = ep.put_int32(*num);
    }
    ep
}

/// `REF_DEF` of `encode_size_struct_int`: an internal reference read in place.
// Port of erts/emulator/beam/external.c:5662-5679 (encode_size_struct_int, REF_DEF), OTP-29.1.1.
#[inline(never)]
pub(super) fn internal_ref_size(
    table: Atoms<'_>,
    obj: Term,
    dflags: u64,
) -> Result<usize, EncodeError> {
    let (_, i) = obj.internal_ref_numbers_n();
    let nlen = if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
        1
    } else {
        atom_size_in(table, arinsal_term::this_node().0, dflags)?
    };
    Ok(1 + 2 + nlen + 4 + 4 * i)
}

/// `REF_DEF` of `enc_term_int`: `NEWER_REFERENCE_EXT` of an internal reference read in place.
// Port of erts/emulator/beam/external.c:3626-3667 (enc_term_int, REF_DEF), OTP-29.1.1.
#[inline(never)]
pub(super) fn enc_internal_ref(table: Atoms<'_>, term: Term, ep: Ep, dflags: u64) -> Ep {
    let mut ep = ep.put_int8(90);
    term.save_magic_ref();
    let (ref_num, i) = term.internal_ref_numbers_n();
    ep = ep.put_int16(i as u16);
    let creation = if dflags & (DFLAG_ETS_COMPRESSED | DFLAG_LOCAL_EXT) != 0 {
        // INTERNAL_LOCAL_NODE
        ep = ep.put_int8(106);
        0
    } else {
        let (sysname, creation) = arinsal_term::this_node();
        ep = enc_atom(table, sysname, ep, dflags);
        creation
    };
    ep = ep.put_int32(creation);
    for num in &ref_num[..i] {
        ep = ep.put_int32(*num);
    }
    ep
}
