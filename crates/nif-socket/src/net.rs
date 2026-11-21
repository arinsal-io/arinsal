//! Service database calls shared with the inet driver.
// Port of erts/emulator/nifs/common/prim_net_nif.c (enet_getservbyname and
// enet_getservbyport), OTP-29.1.1.

use std::ffi::CString;

/// Resolve a service name under a protocol using the system service database.
pub fn servbyname(name: &CString, protocol: &CString) -> Option<u16> {
    crate::raw::service_by_name(name.as_c_str(), Some(protocol.as_c_str()))
}

/// Resolve a service port under a protocol using the system service database.
pub fn servbyport(port: u16, protocol: &CString) -> Option<String> {
    crate::raw::service_by_port(port, Some(protocol.as_c_str()))
        .map(|name| String::from_utf8_lossy(&name).into_owned())
}
