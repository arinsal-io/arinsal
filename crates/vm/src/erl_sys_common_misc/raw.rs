//! The libc locale calls of erl_sys_common_misc.c.
// Port of erts/emulator/sys/common/erl_sys_common_misc.c (erts_init_sys_common_misc),
// OTP-29.1.1.

use std::ffi::CStr;

/// `l = setlocale(LC_CTYPE, "")` is not NULL and `nl_langinfo(CODESET)` is `"UTF-8"`.
pub(super) fn setlocale_codeset_is_utf8() -> bool {
    // SAFETY: the locale name is a static C string.
    let l = unsafe { libc::setlocale(libc::LC_CTYPE, c"".as_ptr()) };
    if l.is_null() {
        return false;
    }
    // SAFETY: nl_langinfo(CODESET) returns a NUL-terminated string owned by libc.
    let codeset = unsafe { CStr::from_ptr(libc::nl_langinfo(libc::CODESET)) };
    codeset == c"UTF-8"
}
