//! Reading chunks of a BEAM file given as a binary: `erts_internal:beamfile_chunk/2` and
//! `erts_internal:beamfile_module_md5/1`.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (read_iff_list, erts_internal_beamfile_chunk_2,
//! erts_internal_beamfile_module_md5_1), OTP-29.1.1.

use crate::natives::bif::erts_bif_prep_error;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::exc::EXC_BADARG;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder};

/// `erts_internal:beamfile_chunk/2`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_beamfile_chunk_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_beamfile_chunk_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    beamfile_chunk(p, &args)
}

/// `erts_internal:beamfile_module_md5/1`.
// Port of erts/emulator/beam/beam_bif_load.c (erts_internal_beamfile_module_md5_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_beamfile_module_md5_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [binary] = crate::bif_table::bif_args::<1>(reg);
    beamfile_module_md5(p, binary)
}

/// `read_iff_list(iff_list, &res)`: the IFF id of a list of four bytes.
// Port of erts/emulator/beam/beam_bif_load.c:135-163 (read_iff_list), OTP-29.1.1.
fn read_iff_list(mut iff_list: Term) -> Option<u32> {
    let mut iff = 0u32;
    for _ in 0..4 {
        let (octet, tail) = arinsal_term::erl_iolist::iolist_cons(iff_list)?;
        iff_list = tail;
        let octet = octet.as_small().filter(|octet| (0..=255).contains(octet))?;
        iff = (iff << 8) | octet as u32;
    }
    (iff_list == Term::NIL).then_some(iff)
}

// Port of erts/emulator/beam/beam_bif_load.c:165-200 (erts_internal_beamfile_chunk_2),
// OTP-29.1.1.
pub(super) fn beamfile_chunk(p: &mut crate::CP<'_>, args: &[Term]) -> Term {
    let Some(search_iff) = read_iff_list(args[1]) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some(found) = arinsal_term::erl_bits::with_aligned_bytes(args[0], |start| {
        let iff = arinsal_beamops::iff_init(start)?;
        let chunk = arinsal_beamops::iff_read_chunk(&iff, search_iff)?;
        (!chunk.is_empty()).then(|| {
            (
                chunk.as_ptr() as usize - start.as_ptr() as usize,
                chunk.len(),
            )
        })
    }) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some((offset, size)) = found else {
        return Term::atom(arinsal_term::atoms::UNDEFINED);
    };
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
        .sub_binary_bif(args[0], offset * 8, size * 8)
        .unwrap_or_else(|_| erts_bif_prep_error(p, EXC_BADARG))
}

// Port of erts/emulator/beam/beam_bif_load.c:205-229 (erts_internal_beamfile_module_md5_1),
// OTP-29.1.1.
pub(super) fn beamfile_module_md5(p: &mut crate::CP<'_>, binary: Term) -> Term {
    let Some(checksum) = arinsal_term::erl_bits::with_aligned_bytes(binary, |bytes| {
        let mut beam = arinsal_beam::BeamFile::default();
        if arinsal_beamops::beamfile_read(bytes, &mut beam).is_err() {
            return None;
        }
        let checksum = beam.checksum;
        arinsal_beam::beamfile_free(&mut beam);
        Some(checksum)
    }) else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    match checksum {
        Some(checksum) => {
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).new_binary_from_data(&checksum)
        }
        None => Term::atom(arinsal_term::atoms::UNDEFINED),
    }
}
