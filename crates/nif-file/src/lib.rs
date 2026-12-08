//! OTP 29.1.1 `prim_file` NIF library, linked into the executable as a static NIF library.
//!
//! [`prim_file_nif_init`] returns the library's `ErlNifEntry` (`ERL_NIF_INIT(prim_file, ...)`),
//! which the emulator's `erts_static_nif_tab` lists; `erlang:load_nif/2` from `prim_file` binds
//! it through the same path as a dynamic library. File handles are `efile` resources; other
//! libraries reach their descriptor through `enif_dynamic_resource_call` with
//! [`PrimFileNifDyncallDup`], as `prim_socket` sendfile does.
// Port of erts/emulator/nifs/common/prim_file_nif.c and
// erts/emulator/nifs/unix/unix_prim_file.c, OTP-29.1.1.

mod prim_file_nif;
mod raw;
mod unix_prim_file;

use arinsal_nif::ErlNifEntry;

pub use raw::{PRIM_FILE_NIF_DYNCALL_DUP, PrimFileNifDyncall, PrimFileNifDyncallDup};

/// `prim_file_nif_init`: the entry of the static `prim_file` library.
// Port of erts/emulator/beam/erl_nif.h:403-404 (ERL_NIF_INIT_DECL with STATIC_ERLANG_NIF),
// OTP-29.1.1.
pub fn prim_file_nif_init() -> &'static ErlNifEntry {
    &prim_file_nif::ENTRY
}
