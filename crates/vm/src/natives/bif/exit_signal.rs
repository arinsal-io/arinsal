//! `exit/2,3` and `erts_internal:exit_signal/2,3`.
//!
//! Port of erts/emulator/beam/bif.c (exit_2, exit_3, erts_internal_exit_signal_2,
//! erts_internal_exit_signal_3, send_exit_signal_bif), OTP-29.1.1.

use super::bif_h::badarg_ext;
use super::bif_h::erts_bif_prep_error;
use super::bif_h::erts_bif_prep_trap_ret;
use super::link::External;
use super::link::erts_link_opts;
use super::link::external;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::atoms;

/// `exit/2`.
// Port of erts/emulator/beam/bif.c (exit_2), OTP-29.1.1.
pub(crate) extern "C" fn exit_2(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    exit_signal_bif(c_p, reg, 2, true)
}

/// `exit/3`.
// Port of erts/emulator/beam/bif.c (exit_3), OTP-29.1.1.
pub(crate) extern "C" fn exit_3(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    exit_signal_bif(c_p, reg, 3, true)
}

/// `exit_signal/2`.
// Port of erts/emulator/beam/bif.c (exit_signal_2), OTP-29.1.1.
pub(crate) extern "C" fn exit_signal_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    exit_signal_bif(c_p, reg, 2, false)
}

/// `exit_signal/3`.
// Port of erts/emulator/beam/bif.c (exit_signal_3), OTP-29.1.1.
pub(crate) extern "C" fn exit_signal_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    exit_signal_bif(c_p, reg, 3, false)
}

#[inline(always)]
fn exit_signal_bif(c_p: *mut ProcessHeader, reg: *mut Term, arity: usize, exit2: bool) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [id, reason] = crate::bif_table::bif_args::<2>(reg);
    let opts = if arity == 3 {
        crate::bif_table::bif_args::<3>(reg)[2]
    } else {
        Term::NIL
    };
    send_exit_signal_bif(p, id, reason, opts, exit2)
}

/// `send_exit_signal_bif(c_p, id, reason, opts, exit2)`.
// Port of erts/emulator/beam/bif.c (send_exit_signal_bif), OTP-29.1.1.
fn send_exit_signal_bif(
    p: &mut crate::CP<'_>,
    id: Term,
    reason: Term,
    opts: Term,
    exit2: bool,
) -> Term {
    let Some(prio) = erts_link_opts(opts) else {
        return badarg_ext(p, Term::atom(atoms::BADOPT));
    };
    let ok = Term::atom(atoms::TRUE);
    let Some(me) = p.process().self_pid() else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    // is_internal_pid(id) || is_internal_ref(id): an alias names its creator; a non-alias
    // internal ref (ordinary or magic) has no receiver and send_gen_exit_signal drops it.
    if id.is_pid() || id.is_internal_ref() {
        // "Preserve the very old and *very strange* behaviour of erlang:exit/2": the caller
        // terminates itself before exit/2 returns, even for `normal`, unless it traps exits.
        let exit2_suicide = exit2
            && id == Term::from(me)
            && (reason == Term::atom(atoms::KILL) || !p.process().trap_exit());
        crate::process::erts_proc_sig_send_exit(
            Some(p.proc_ptr()),
            me.into(),
            id,
            reason,
            Term::NIL,
            exit2_suicide,
            prio,
        );
        if exit2_suicide {
            // Port of erts/emulator/beam/bif.c:1763-1771: fetch the self-signal before trapping
            // to the hidden erts_internal:await_exit/0 export.
            crate::proc_create::raw::fetch_signals(p);
            return erts_bif_prep_trap_ret(p, crate::natives::bif::await_exit_trap_export(), &[]);
        }
        return ok;
    }
    if id.is_port() {
        // An exit signal to a port that is gone is dropped.
        if crate::port::is_live(id) && !crate::port::exit_port(p, id, reason) {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        return ok;
    }
    match external(id, true, false) {
        External::Remote(node) => crate::dist::exit2_remote(p, &node, id, reason, prio),
        External::ThisNode => ok,
        // is_external_port: an old incarnation of this node is `true`, another node `badarg`.
        External::No => match external(id, false, true) {
            External::ThisNode => ok,
            _ => erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG),
        },
    }
}
