//! Driver callback arguments and control replies.
//! Port of erts/emulator/beam/io.c, erl_port.h and inet_drv.c, OTP-29.1.1.

use crate::drv::{DrvPortPtr, Port, mem};

/// `ERTS_ErlDrvPort2Port(port)` from a callback of the port's own driver: the caller holds
/// the port lock, so the port outlives the callback.
// Port of erts/emulator/beam/erl_port.h (ERTS_ErlDrvPort2Port), OTP-29.1.1.
pub(crate) fn drvport2port(port: DrvPortPtr) -> Port {
    Port::from_drv_port(port).expect("a driver callback names its port")
}

/// The bytes of an `output` callback's buffer.
pub(crate) fn output_bytes<'a>(buf: *mut std::ffi::c_char, len: usize) -> &'a [u8] {
    mem::slice(buf.cast::<u8>().cast_const(), len)
}

/// The `ErlIOVec` of an `outputv` callback.
pub(crate) fn outputv_ev<'a>(ev: *mut crate::drv::ErlIOVec) -> &'a mut crate::drv::ErlIOVec {
    mem::deref_mut(ev).expect("outputv passes an ErlIOVec")
}

/// The command data of a `control` callback.
pub(crate) fn control_bytes<'a>(buf: *mut std::ffi::c_char, len: usize) -> &'a [u8] {
    mem::slice(buf.cast::<u8>().cast_const(), len)
}

/// The reply of a `control` callback: into `*rbuf` when it fits in `rsize` bytes, else into a
/// `driver_alloc`ed buffer that replaces `*rbuf`. The reply length.
// Port of erts/emulator/drivers/common/inet_drv.c (ctl_reply), OTP-29.1.1.
pub(crate) fn ctl_reply(reply: &[u8], rbuf: *mut *mut std::ffi::c_char, rsize: usize) -> isize {
    let Some(slot) = mem::deref_mut(rbuf) else {
        return -1;
    };
    let len = reply.len();
    let dst = if slot.is_null() || rsize < len {
        let buf = crate::drv::binary::alloc(len.max(1)).cast::<std::ffi::c_char>();
        if buf.is_null() {
            return -1;
        }
        *slot = buf;
        buf
    } else {
        *slot
    };
    mem::slice_mut(dst.cast::<u8>(), len).copy_from_slice(reply);
    len as isize
}
