// Port of erts/emulator/beam/erl_process.c (misc aux work), OTP-29.1.1.

use arinsal_erts_process::{SchedulerType, with_head};
use arinsal_thr_progress::{ErtsThrPrgrLaterOp, raw::LaterOpArgs};

mod raw;

pub use raw::{
    ErtsMiscAuxWorkFunction, erts_schedule_misc_aux_work, erts_schedule_multi_misc_aux_work,
    handle_misc_aux_work, init_misc_aux_work, misc_aux_work_clean, schedule_owned,
};

/// Queue sized reclamation from a registered runtime thread. Unmanaged threads forward
/// the operation to a normal scheduler through misc auxiliary work.
// Port of erts/emulator/beam/erl_process.c (erts_schedule_thr_prgr_later_cleanup_op)
// and erl_node_tables.c (schedule_delayed_delete), OTP-29.1.1.
pub fn erts_schedule_thr_prgr_later_cleanup_op_from_thread(
    func: fn(*mut ()),
    data: *mut (),
    lop: *mut ErtsThrPrgrLaterOp,
    size: usize,
) {
    let mut args = Some(LaterOpArgs {
        func,
        data,
        lop,
        size: Some(size),
    });
    with_head(|esdp| {
        if esdp.sched_type == SchedulerType::Normal {
            esdp.aux_work_data
                .enqueue_later_op(args.take().expect("later op args"));
        }
    });
    if let Some(args) = args {
        schedule_owned(1, move || {
            with_head(|esdp| esdp.aux_work_data.enqueue_later_op(args))
                .expect("later op runs on a normal scheduler");
        });
    }
}
