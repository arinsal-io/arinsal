//! Port of erts/emulator/beam/bif.c (registered-name BIFs), OTP-29.1.1.

use super::bif::{bif_badarg, bif_badarg_with_cause};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, Term, atoms};

use crate::register::{self, RegId};

/// `register/2`: the registry operation supplies the extended error cause on failure.
// Port of erts/emulator/beam/bif.c (register_2), OTP-29.1.1.
pub(crate) extern "C" fn register_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [name, id] = crate::bif_table::bif_args::<2>(reg);
    let caller = crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(
        match register::erts_register_name(caller.proc_ptr(), name, id) {
            Ok(()) => Term::atom(atoms::TRUE).word(),
            Err(cause) => bif_badarg_with_cause(c_p, Term::atom(cause)),
        },
    )
}

/// `unregister/1` resolves the name and clears its endpoint's registration under the locks.
// Port of erts/emulator/beam/bif.c (unregister_1), OTP-29.1.1.
pub(crate) extern "C" fn unregister_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [name] = crate::bif_table::bif_args::<1>(reg);
    let caller = crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(match name.as_atom() {
        Some(name) if register::erts_unregister_name(Some(caller.process()), None, Some(name)) => {
            Term::atom(atoms::TRUE).word()
        }
        _ => bif_badarg(c_p),
    })
}

/// `whereis/1` returns the registered identifier, or `undefined`.
// Port of erts/emulator/beam/bif.c (whereis_1), OTP-29.1.1.
pub(crate) extern "C" fn whereis_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [name] = crate::bif_table::bif_args::<1>(reg);
    let Some(name) = name.as_atom() else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let caller = crate::CP::bif_p(c_p);
    let id = match register::erts_whereis_name_to_id(Some(caller.process()), name) {
        Some(RegId::Proc(pid)) => Term::from(pid),
        Some(RegId::Port(id)) => id,
        None => Term::atom(atoms::UNDEFINED),
    };
    crate::native_hooks::from_raw(id.word())
}

/// `registered/0` builds its result from the table while holding the registry read lock.
// Port of erts/emulator/beam/register.c (registered_0), OTP-29.1.1.
pub(crate) extern "C" fn registered_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(register::registered(c_p).word())
}
