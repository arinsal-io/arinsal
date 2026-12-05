//! Runtime symbols for the standalone ARM assembler fixture.
//! ABIs from erts/emulator/beam/beam_common.c, big.c, bif.c, erl_process_dict.c,
//! and export.h, OTP-29.1.1.

use arinsal_term::{ExportEntry, NativeAbi};
use std::sync::OnceLock;

#[unsafe(no_mangle)]
extern "C" fn build_stacktrace(_header: *mut NativeAbi, _trace: u64) -> u64 {
    0
}

#[unsafe(no_mangle)]
extern "C" fn raw_raise(_trace: u64, _class: u64, _value: u64, _header: *mut NativeAbi) -> i32 {
    1
}

type Bif = extern "C" fn(*mut NativeAbi, *mut u64, u64) -> u64;
const BIF_COUNT: usize = arinsal_spec::BIFS.len();

#[unsafe(no_mangle)]
static bif_table: [Option<Bif>; BIF_COUNT] = [Some(unexpected_bif); BIF_COUNT];

#[unsafe(no_mangle)]
static bif_trap_exports__: [OnceLock<ExportEntry>; BIF_COUNT] =
    [const { OnceLock::new() }; BIF_COUNT];

// Port of erts/emulator/beam/beam_bif_load.c (erts_init_bif), OTP-29.1.1.
pub(super) fn init_bif_exports() {
    let atoms = arinsal_term::global_atoms();
    for bif in &arinsal_spec::BIFS {
        let module = atoms.intern(bif.module).unwrap();
        let function = atoms.intern(bif.name).unwrap();
        arinsal_term_test_symbols::erts_export_get_or_make_stub(
            module,
            function,
            u32::from(bif.arity),
        )
        .set_bif_number(i32::from(bif.index));
    }

    let send = arinsal_spec::bif_lookup("erlang", "send", 2).unwrap();
    bif_trap_exports__[usize::from(send.index)].get_or_init(|| {
        let atoms = arinsal_term::global_atoms();
        ExportEntry::new(
            atoms.intern("erlang").unwrap(),
            atoms.intern("send").unwrap(),
            2,
        )
    });
}

extern "C" fn unexpected_bif(_: *mut NativeAbi, _: *mut u64, _: u64) -> u64 {
    unreachable!("native fixture called a BIF body");
}

#[unsafe(no_mangle)]
extern "C" fn send_2(_: *mut NativeAbi, _: *mut u64, _: u64) -> u64 {
    unreachable!("native fixture called send/2");
}

#[unsafe(no_mangle)]
extern "C" fn erts_pd_hash_get(_: *mut NativeAbi, _: u64) -> u64 {
    unreachable!("native fixture called the process dictionary");
}

#[unsafe(no_mangle)]
extern "C" fn big_to_double(_: u64, _: *mut f64) -> i32 {
    unreachable!("native fixture converted a bignum");
}
