// Port of erts/emulator/beam/erl_flxctr.c (FLXCTR_FREE), OTP-29.1.1.

use super::CtrArray;

pub(super) fn take_array(array: *mut CtrArray) -> Box<CtrArray> {
    // SAFETY: every caller owns the array. It was never published, was detached by
    // the table destructor, or was detached before the snapshot's thread-progress wait.
    unsafe { Box::from_raw(array) }
}
