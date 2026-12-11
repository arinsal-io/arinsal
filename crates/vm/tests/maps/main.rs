//! Tests of `arinsal_maps` on the runtime of the one VM image.

// The erts functions the tested code calls are the VM's.
use arinsal_vm as _;

#[allow(dead_code)]
mod common;

mod erl_map_port;
mod hamt_hot_differential;
mod key_order;
mod map_words;
mod maps;
mod merge;
mod merge_dispatch;
