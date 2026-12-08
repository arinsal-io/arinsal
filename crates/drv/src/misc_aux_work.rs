// Port of erts/emulator/beam/erl_process.c (misc aux work), OTP-29.1.1.

mod raw;

pub use raw::{
    ErtsMiscAuxWorkFunction, erts_schedule_misc_aux_work, erts_schedule_multi_misc_aux_work,
    handle_misc_aux_work, init_misc_aux_work, misc_aux_work_clean, schedule_owned,
};
