//! The `dt_*` tag BIFs of bif.c, as built without USE_VM_PROBES.
//!
//! Port of erts/emulator/beam/bif.c (dt_put_tag_1, dt_get_tag_0, dt_get_tag_data_0,
//! dt_prepend_vm_tag_data_1, dt_append_vm_tag_data_1, dt_spread_tag_1, dt_restore_tag_1),
//! OTP-29.1.1.

use super::bif_h::bif_badarg;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::atoms;

/// `erlang:dt_put_tag/1`.
// Port of erts/emulator/beam/bif.c:5929 (dt_put_tag_1), OTP-29.1.1: without USE_VM_PROBES
// the argument is not checked and the result is `undefined`.
pub(crate) extern "C" fn dt_put_tag_1(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    Term::atom(atoms::UNDEFINED)
}

/// `erlang:dt_get_tag/0`.
// Port of erts/emulator/beam/bif.c:5957 (dt_get_tag_0), OTP-29.1.1: without USE_VM_PROBES
// the result is `undefined`.
pub(crate) extern "C" fn dt_get_tag_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    Term::atom(atoms::UNDEFINED)
}

/// `erlang:dt_get_tag_data/0`.
// Port of erts/emulator/beam/bif.c:5965 (dt_get_tag_data_0), OTP-29.1.1: without USE_VM_PROBES
// the result is `undefined`.
pub(crate) extern "C" fn dt_get_tag_data_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    Term::atom(atoms::UNDEFINED)
}

/// `erlang:dt_prepend_vm_tag_data/1`.
// Port of erts/emulator/beam/bif.c:5973 (dt_prepend_vm_tag_data_1), OTP-29.1.1: without
// USE_VM_PROBES the argument is returned as is.
pub(crate) extern "C" fn dt_prepend_vm_tag_data_1(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    bif_args::<1>(reg)[0]
}

/// `erlang:dt_append_vm_tag_data/1`.
// Port of erts/emulator/beam/bif.c:6001 (dt_append_vm_tag_data_1), OTP-29.1.1: without
// USE_VM_PROBES the argument is returned as is.
pub(crate) extern "C" fn dt_append_vm_tag_data_1(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    bif_args::<1>(reg)[0]
}

/// `erlang:dt_spread_tag/1`.
// Port of erts/emulator/beam/bif.c:6032 (dt_spread_tag_1), OTP-29.1.1: without USE_VM_PROBES
// the BIF only checks the boolean and returns `true`.
pub(crate) extern "C" fn dt_spread_tag_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [flag] = bif_args::<1>(reg);
    if flag != Term::atom(atoms::TRUE) && flag != Term::atom(atoms::FALSE) {
        return bif_badarg(c_p);
    }
    Term::atom(atoms::TRUE)
}

/// `erlang:dt_restore_tag/1`.
// Port of erts/emulator/beam/bif.c:6066 (dt_restore_tag_1), OTP-29.1.1: without USE_VM_PROBES
// only `true` is accepted.
pub(crate) extern "C" fn dt_restore_tag_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [flag] = bif_args::<1>(reg);
    if flag != Term::atom(atoms::TRUE) {
        return bif_badarg(c_p);
    }
    Term::atom(atoms::TRUE)
}
