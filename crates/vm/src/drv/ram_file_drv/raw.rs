//! Port of erts/emulator/drivers/common/ram_file_drv.c, OTP-29.1.1.

use std::ffi::c_char;
use std::ptr;

use crate::drv::{
    DrvData, DrvPortPtr, ERL_DRV_ERROR_ERRNO, binary, exports::driver_output2,
    exports_lib::driver_output_binary, mem,
};
use arinsal_alloc::typed::ErtsAlcType;

use super::{
    RAM_FILE_GET, RAM_FILE_PREAD, RAM_FILE_READ, RAM_FILE_RESP_DATA, RamFile, command_file,
    error_reply,
};

// Port of ram_file_drv.c (rfile_start): store the new file in Port.drv_data.
// The third argument is the `SysDriverOpts*` erts passes every `start` (`ERL_SYS_DRV`).
pub(crate) extern "C" fn rfile_start(
    port: DrvPortPtr,
    _command: *mut c_char,
    _opts: *mut std::ffi::c_void,
) -> DrvData {
    let data = mem::drv_data_alloc(
        ErtsAlcType::DRV,
        RamFile {
            port,
            flags: 0,
            buffer: Vec::new(),
            position: 0,
            end: 0,
        },
    );
    if data.is_null() {
        crate::sys_unix::set_errno(libc::ENOMEM);
        return ERL_DRV_ERROR_ERRNO;
    }
    data
}

// Port of ram_file_drv.c (rfile_stop): release the file and its backing buffer.
pub(crate) extern "C" fn rfile_stop(data: DrvData) {
    mem::drv_data_free::<RamFile>(ErtsAlcType::DRV, data);
}

// Port of ram_file_drv.c (rfile_command): the driver lock serializes access to drv_data.
pub(crate) extern "C" fn rfile_command(data: DrvData, bytes: *mut c_char, len: usize) {
    let Some((&op, args)) = mem::slice(bytes.cast::<u8>(), len).split_first() else {
        return;
    };
    let file = mem::deref_mut(data.cast::<RamFile>()).expect("rfile_start set drv_data");
    let Some(mut reply) = command_file(file, op, args) else {
        return;
    };
    if matches!(op, RAM_FILE_READ | RAM_FILE_PREAD | RAM_FILE_GET)
        && reply.first() == Some(&RAM_FILE_RESP_DATA)
    {
        let (header, bytes) = reply.split_at_mut(5);
        let bin = binary::alloc_binary(bytes.len());
        if !bin.is_null() {
            mem::slice_mut(binary::bytes_ptr(bin), bytes.len()).copy_from_slice(bytes);
            driver_output_binary(
                file.port,
                header.as_mut_ptr().cast(),
                header.len(),
                bin,
                0,
                bytes.len(),
            );
            binary::free_binary(bin);
            return;
        }
        reply = error_reply(libc::ENOMEM);
    }
    driver_output2(
        file.port,
        reply.as_mut_ptr().cast(),
        reply.len(),
        ptr::null_mut(),
        0,
    );
}
