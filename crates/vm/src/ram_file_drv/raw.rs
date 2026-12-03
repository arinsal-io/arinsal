//! Port of erts/emulator/drivers/common/ram_file_drv.c, OTP-29.1.1.

use super::{RamFile, command_file};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};
use arinsal_drv::{DriverPort, StartError};
use std::ptr::NonNull;

// Port of erts/emulator/drivers/common/ram_file_drv.c:173 (rfile_start), OTP-29.1.1.
pub(super) fn start() -> Result<usize, StartError> {
    let data = erts_alloc_fnf(ErtsAlcType::DRV, std::mem::size_of::<RamFile>())
        .map_err(|_| StartError::Errno(libc::ENOMEM))?;
    // SAFETY: the aligned driver allocation is exclusively owned by rfile_start.
    unsafe {
        data.cast::<RamFile>().as_ptr().write(RamFile {
            flags: 0,
            buffer: Vec::new(),
            position: 0,
            end: 0,
        });
    }
    Ok(data.as_ptr() as usize)
}

// Port of erts/emulator/drivers/common/ram_file_drv.c:189 (rfile_stop), OTP-29.1.1.
pub(super) fn stop(port: &DriverPort) {
    let data = NonNull::new(port.data().cast::<RamFile>()).expect("rfile_start ran");
    // SAFETY: rfile_stop runs once under the port lock before the driver data is freed.
    unsafe { data.as_ptr().drop_in_place() };
    erts_free(ErtsAlcType::DRV, data.cast());
}

// Port of erts/emulator/drivers/common/ram_file_drv.c:397 (rfile_command), OTP-29.1.1.
pub(super) fn command(port: &DriverPort, op: u8, args: &[u8]) -> Option<Vec<u8>> {
    // SAFETY: the live driver data is exclusively borrowed under the callback's port lock.
    let file = unsafe { &mut *port.data().cast::<RamFile>() };
    command_file(file, op, args)
}
