//! The `bif_table` entry points of dist.c: `node/0,1`, the `erts_internal` connection BIFs
//! and the `dist_ctrl_*` BIFs.
//!
//! Port of erts/emulator/beam/dist.c (BIF_RETTYPE functions), OTP-29.1.1.

use super::connect::{
    abort_pending_connection, create_channel, get_creation, get_dflags, new_connection,
};
use super::controller::{get_data_notification, get_opt, get_stat, input_handler, set_opt};
use crate::node_tables;
use arinsal_term::{ErtsCodePtr, Term, TermKind};

/// `node/0`: `erts_this_node->sysname`.
// Port of erts/emulator/beam/dist.c (node_0), OTP-29.1.1.
pub(crate) extern "C" fn node_0(
    _c_p: *mut arinsal_beamasm::ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::natives::node::node_0_term()
}

/// `node/1`.
// Port of erts/emulator/beam/dist.c (node_1), OTP-29.1.1.
pub(crate) extern "C" fn node_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [term] = crate::bif_table::bif_args::<1>(reg);
    // Port of erts/emulator/beam/dist.c:6219-6225 (node_1): BIF_ERROR(BIF_P, BADARG) for a
    // term that is not a node container. `i_bif` calls this with no `c_p->current`.
    match crate::natives::node::node(term) {
        Some(name) => name,
        None => crate::natives::bif::bif_badarg(c_p),
    }
}

/// `erlang:dist_get_stat/1`.
// Port of erts/emulator/beam/dist.c:4489 (dist_get_stat_1), OTP-29.1.1.
pub(crate) extern "C" fn dist_get_stat_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle] = crate::bif_table::bif_args::<1>(reg);
    get_stat(p, handle)
}

/// `erlang:dist_ctrl_get_opt/2`.
// Port of erts/emulator/beam/dist.c:4452 (dist_ctrl_get_opt_2), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_get_opt_2(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle, option] = crate::bif_table::bif_args::<2>(reg);
    get_opt(p, handle, option)
}

/// `erlang:dist_ctrl_set_opt/3`.
// Port of erts/emulator/beam/dist.c:4408 (dist_ctrl_set_opt_3), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_set_opt_3(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle, option, value] = crate::bif_table::bif_args::<3>(reg);
    set_opt(p, handle, option, value)
}

/// `erts_internal:get_dflags/0`.
// Port of erts/emulator/beam/dist.c:5543 (erts_internal_get_dflags_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_get_dflags_0(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    get_dflags(p)
}

/// `erts_internal:get_creation/0`.
// Port of erts/emulator/beam/dist.c:5571 (erts_internal_get_creation_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_get_creation_0(
    _c_p: *mut arinsal_beamasm::ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    get_creation()
}

/// `erts_internal:new_connection/1`.
// Port of erts/emulator/beam/dist.c:5588 (erts_internal_new_connection_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_new_connection_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [node] = crate::bif_table::bif_args::<1>(reg);
    new_connection(p, node)
}

/// `erts_internal:abort_pending_connection/2`.
// Port of erts/emulator/beam/dist.c:5693 (erts_internal_abort_pending_connection_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_abort_pending_connection_2(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [node, dhandle] = crate::bif_table::bif_args::<2>(reg);
    abort_pending_connection(p, node, dhandle)
}

/// `erts_internal:create_dist_channel/3`.
// Port of erts/emulator/beam/dist.c:5127 (erts_internal_create_dist_channel_3), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_create_dist_channel_3(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<3>(reg);
    create_channel(p, &args)
}

/// `net_kernel:dflag_unicode_io/1`.
// Port of erts/emulator/beam/dist.c:6670 (net_kernel_dflag_unicode_io_1), OTP-29.1.1.
pub(crate) extern "C" fn net_kernel_dflag_unicode_io_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [pid] = crate::bif_table::bif_args::<1>(reg);
    if pid.is_pid() {
        return Term::atom(arinsal_term::atoms::TRUE);
    }
    if pid.classify() != TermKind::Pid {
        return crate::natives::bif::bif_badarg(c_p);
    }
    let Some(dep) = node_tables::external_dist_entry(pid) else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    if dep.is_this() {
        return Term::atom(arinsal_term::atoms::TRUE);
    }
    let unicode_io = dep.rlock().dflags & node_tables::DFLAG_UNICODE_IO != 0;
    Term::atom(if unicode_io {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    })
}

/// `erlang:dist_ctrl_input_handler/2`.
// Port of erts/emulator/beam/dist.c:4532 (dist_ctrl_input_handler_2), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_input_handler_2(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle, handler] = crate::bif_table::bif_args::<2>(reg);
    input_handler(p, handle, handler)
}

/// `erlang:dist_ctrl_get_data_notification/1`.
// Port of erts/emulator/beam/dist.c:4272 (dist_ctrl_get_data_notification_1), OTP-29.1.1.
pub(crate) extern "C" fn dist_ctrl_get_data_notification_1(
    c_p: *mut arinsal_beamasm::ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [handle] = crate::bif_table::bif_args::<1>(reg);
    get_data_notification(p, handle)
}
