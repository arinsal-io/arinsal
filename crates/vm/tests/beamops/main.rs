//! Tests of `arinsal_beamops` on the runtime of the one VM image.

// The erts functions the tested code calls are the VM's.
use arinsal_vm as _;

#[allow(dead_code)]
mod common;

mod beam_file;
mod corpus;
mod erts_programs;
mod erts_tables;
