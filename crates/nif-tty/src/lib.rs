//! OTP 29.1.1 `prim_tty` NIF library, linked into the executable as a static NIF library.
//!
//! [`prim_tty_nif_init`] returns the library's `ErlNifEntry` (`ERL_NIF_INIT(prim_tty, ...)`),
//! which the emulator's `erts_static_nif_tab` lists; `erlang:load_nif/2` from `prim_tty` binds
//! it through the same path as a dynamic library. TTY handles are `tty` resources.
// Port of erts/emulator/nifs/common/prim_tty_nif.c, OTP-29.1.1.

mod prim_tty_nif;
mod raw;

use arinsal_nif::ErlNifEntry;

/// `prim_tty_nif_init`: the entry of the static `prim_tty` library.
// Port of erts/emulator/beam/erl_nif.h:403-404 (ERL_NIF_INIT_DECL with STATIC_ERLANG_NIF),
// OTP-29.1.1.
pub fn prim_tty_nif_init() -> &'static ErlNifEntry {
    &prim_tty_nif::ENTRY
}
