//! Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c, OTP-29.1.1.

/// Unix dynamic loader operations and their diagnostic storage.
pub mod raw;

/// `ERL_DE_NO_ERROR` in global.h.
pub const ERL_DE_NO_ERROR: i32 = 0;
/// `ERL_DE_ERROR_UNSPECIFIED` in global.h.
pub const ERL_DE_ERROR_UNSPECIFIED: i32 = -7;
/// `ERL_DE_DYNAMIC_ERROR_OFFSET` in global.h.
pub const ERL_DE_DYNAMIC_ERROR_OFFSET: i32 = -10;
