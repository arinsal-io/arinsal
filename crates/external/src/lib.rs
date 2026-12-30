//! The `term_to_binary` encoder: size pass, encoding pass, compression and the I/O vector.
// The erts functions the unit-tested code reaches are the VM's.
#[cfg(test)]
use arinsal_vm as _;

// Port of erts/emulator/beam/external.c (erts_encode_ext_size, encode_size_struct_int,
// enc_term_int, erts_term_to_binary_int), OTP-29.1.1.

pub mod dist;
mod enc_integers;
mod enc_node_terms;
mod enc_walk;
mod encode_error;
mod encode_pass;
mod encode_size;
mod ext_format;
pub mod external_dec_size;
pub mod external_dec_term;
pub mod external_dist;
mod local_hash;
mod map_sort;
mod raw;
mod term_to_binary;
mod ttb_context;

pub use encode_error::EncodeError;
pub(crate) use encode_pass::enc_term_int;
pub(crate) use encode_size::encode_size_struct_int;
pub use encode_size::{erts_encode_ext_size, erts_encode_ext_size_2, erts_encode_ext_size_ets};
pub use ext_format::erts_parse_t2b_opts_flags;
pub(crate) use ext_format::{
    ATOM_INTERNAL_REF2, ATOM_INTERNAL_REF3, BIN_REF_BYTES, BINARY_INTERNAL_REF,
    BITSTRING_INTERNAL_REF, DFLAG_ETS_COMPRESSED, EMPTY_MAP_INTERNAL_REF, MAGIC_REF_BYTES,
    MAGIC_REF_INTERNAL_REF, MAX_SYSIOVEC_IOVLEN, SUB_BITS_BYTES, TERM_TO_BINARY_DFLAGS,
};
pub use external_dec_term::ErtsActiveExportEntryFn;
pub use local_hash::{BlockHashWalk, erts_late_init_external, local_term_hash};
pub use raw::erts_encode_ext_ets;
pub use raw::{
    ErtsKillDistConnectionFn, ErtsSendErrorToLoggerNoglFn, ErtsSendWarningToLoggerNoglFn,
};
pub use term_to_binary::{
    TERM_TO_BINARY_LOOP_FACTOR, TtbStep, encode_term_to_binary, erts_term_to_binary_int,
};
pub(crate) use ttb_context::{EncodeCtx, TtbEncodeContext, TtbState};
pub use ttb_context::{TtbContext, TtbContextStorage, TtbSizeContext};
