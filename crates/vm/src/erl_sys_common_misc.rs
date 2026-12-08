//! Common Unix system services set up at boot: the locale, the native file name encoding and
//! the printable character range.
// Port of erts/emulator/sys/common/erl_sys_common_misc.c, OTP-29.1.1.

mod raw;

use std::sync::atomic::{AtomicI32, Ordering};

// Port of erts/emulator/beam/sys.h:1375-1398, OTP-29.1.1.
pub(crate) const ERL_FILENAME_UNKNOWN: i32 = 0;
pub(crate) const ERL_FILENAME_LATIN1: i32 = 1;
pub(crate) const ERL_FILENAME_UTF8: i32 = 2;
pub(crate) const ERL_FILENAME_UTF8_MAC: i32 = 3;
pub(crate) const ERL_FILENAME_WARNING_WARNING: i32 = 0;
pub(crate) const ERL_FILENAME_WARNING_IGNORE: i32 = 1;
pub(crate) const ERL_FILENAME_WARNING_ERROR: i32 = 2;
pub(crate) const ERL_PRINTABLE_CHARACTERS_LATIN1: i32 = 0;
pub(crate) const ERL_PRINTABLE_CHARACTERS_UNICODE: i32 = 1;

// erts keeps these as plain `static int`s written before the scheduler threads start; the
// atomics are only the Rust spelling of such a static.
static FILENAME_ENCODING: AtomicI32 = AtomicI32::new(ERL_FILENAME_UNKNOWN);
static FILENAME_WARNING: AtomicI32 = AtomicI32::new(ERL_FILENAME_WARNING_WARNING);
// Darwin (as Windows and Android) defaults the user-requested encoding to UTF-8.
static USER_FILENAME_ENCODING: AtomicI32 = AtomicI32::new(if cfg!(target_os = "macos") {
    ERL_FILENAME_UTF8
} else {
    ERL_FILENAME_UNKNOWN
});
static PRINTABLE_CHARACTER_SET: AtomicI32 = AtomicI32::new(ERL_PRINTABLE_CHARACTERS_LATIN1);

/// `+fn{u|l|a}[w|i|e]`. erts reads the requested encoding back only on its
/// `ERL_FILENAME_WIN_WCHAR` paths (`erts_get_user_requested_filename_encoding`), which a Unix
/// runtime does not have; here it feeds `erts_init_sys_common_misc`.
// Port of erts/emulator/sys/common/erl_sys_common_misc.c (erts_set_user_requested_filename_encoding),
// OTP-29.1.1.
pub(crate) fn erts_set_user_requested_filename_encoding(encoding: i32, warning: i32) {
    USER_FILENAME_ENCODING.store(encoding, Ordering::Relaxed);
    FILENAME_WARNING.store(warning, Ordering::Relaxed);
}

// Port of erts/emulator/sys/common/erl_sys_common_misc.c (erts_get_filename_warning_type),
// OTP-29.1.1.
pub(crate) fn erts_get_filename_warning_type() -> i32 {
    FILENAME_WARNING.load(Ordering::Relaxed)
}

/// `+pc latin1|unicode`.
// Port of erts/emulator/sys/common/erl_sys_common_misc.c (erts_set_printable_characters),
// OTP-29.1.1.
pub(crate) fn erts_set_printable_characters(range: i32) {
    PRINTABLE_CHARACTER_SET.store(range, Ordering::Relaxed);
}

// Port of erts/emulator/sys/common/erl_sys_common_misc.c (erts_get_printable_characters),
// OTP-29.1.1.
pub(crate) fn erts_get_printable_characters() -> i32 {
    PRINTABLE_CHARACTER_SET.load(Ordering::Relaxed)
}

/// The user-requested encoding wins; otherwise `setlocale(LC_CTYPE, "")` decides: UTF-8 when
/// its codeset is, else latin1. Darwin stores decomposed UTF-8.
// Port of erts/emulator/sys/common/erl_sys_common_misc.c (erts_init_sys_common_misc),
// OTP-29.1.1 (the `HAVE_NL_LANGINFO` branch).
pub(crate) fn erts_init_sys_common_misc() {
    let user = USER_FILENAME_ENCODING.load(Ordering::Relaxed);
    let mut encoding = if user != ERL_FILENAME_UNKNOWN {
        user
    } else if raw::setlocale_codeset_is_utf8() {
        ERL_FILENAME_UTF8
    } else {
        ERL_FILENAME_LATIN1
    };
    if cfg!(target_os = "macos") && encoding == ERL_FILENAME_UTF8 {
        encoding = ERL_FILENAME_UTF8_MAC;
    }
    FILENAME_ENCODING.store(encoding, Ordering::Relaxed);
}

// Port of erts/emulator/sys/common/erl_sys_common_misc.c (erts_get_native_filename_encoding),
// OTP-29.1.1.
pub(crate) fn erts_get_native_filename_encoding() -> i32 {
    FILENAME_ENCODING.load(Ordering::Relaxed)
}
