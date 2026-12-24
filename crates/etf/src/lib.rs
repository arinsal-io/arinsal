//! Owned Erlang External Term Format values for OTP 29.1.1.
//!
//! Decoding normalizes integer tags, Latin-1 atoms, and `STRING_EXT`. Encoding
//! follows `term_to_binary/2`; non-deterministic map entries retain vector order.
//! A large map built independently of erts cannot reproduce its HAMT order.

#![forbid(unsafe_code)]

mod atom_cache;
mod bigint;
mod compare;
mod decode;
mod decoded_size;
mod dist;
mod encode;
mod error;
mod term;

pub use atom_cache::{AtomCache, AtomTranslationTable};
pub use bigint::{BIG_ARITY_MAX, BigInt};
pub use compare::erl_cmp;
pub use decode::{decode, decode_prefix};
pub use decoded_size::{DecodedSizeWalk, ValidatedEtfBody};
pub use dist::{
    DistributionHeader, DistributionPacket, decode_dist_control, decode_dist_ext_with_atom_table,
    decode_dist_packet, decode_dist_packet_indexed, decode_dist_payload,
    decode_dist_payload_with_sizes, encode_dist_continuation, encode_dist_packet,
    encode_dist_packet_terms, encode_dist_packet_terms_fragmented,
    encode_dist_packet_terms_fragmented_indexed, encode_dist_packet_terms_indexed,
};
pub use encode::{EncodeOptions, encode};
pub use error::DecodeError;
pub use term::{MagicHandle, OwnedTerm};
