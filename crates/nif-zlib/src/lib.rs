//! OTP 29.1.1 `zlib` and `zstd` NIFs backed by stock zlib and zstd 1.5.7.
//!
//! Both modules are static NIF libraries (`ERL_NIF_INIT`): [`zlib_nif_init`] and
//! [`zstd_nif_init`] are the `erts_static_nif_tab` entries and the bodies are C-ABI `enif`
//! functions.

mod raw;
mod zlib;
mod zstd;

pub use zlib::zlib_nif_init;
pub use zstd::zstd_nif_init;

#[cfg(test)]
use arinsal_term_test_symbols as _;
