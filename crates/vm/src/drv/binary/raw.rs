// Port of erts/emulator/beam/erl_binary.h (ErlDrvBinary2Binary), OTP-29.1.1.

use super::ErlDrvBinary;
use arinsal_alloc::raw::{BinaryView, header_of_driver_binary};

/// The driver binary's containing allocation, bounded by its original size.
pub(crate) fn view<'a>(bin: *mut ErlDrvBinary) -> BinaryView<'a> {
    let header = header_of_driver_binary(bin.cast::<u8>());
    // SAFETY: the driver-binary pointer names the live allocation's embedded header.
    unsafe { BinaryView::from_header(header) }
}
