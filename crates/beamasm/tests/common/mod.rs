//! Byte-test support: the process-wide fragments ([`ga`]), the collector of a byte-test
//! binary whose heaps always have room, its `eq` and `add_stacktrace`. A binary that collects for real
//! (`construct.rs`) includes `ga.rs` alone and defines its own runtime symbols.
// Each byte-test binary compiles this module and uses only some of its helpers.
#![allow(dead_code)]

mod ga;
pub mod raw;
#[allow(unused_imports)]
pub use ga::*;

/// `erts_garbage_collect_nobump` (erl_gc.h) of a byte test: its heaps always have room, so no
/// fragment collects.
#[unsafe(no_mangle)]
extern "C" fn erts_garbage_collect_nobump(
    _: *mut arinsal_beamasm::ProcessHeader,
    _: usize,
    _: *mut u64,
    _: i32,
    _: i32,
) -> i32 {
    unreachable!("byte-test heaps always have room")
}

/// Calls of [`eq`] so far: a test checks that an inline comparison never reaches the runtime.
pub static EQ_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// `int eq(Eterm, Eterm)` (utils.c) of a byte test: exact equality of two terms.
#[unsafe(no_mangle)]
extern "C" fn eq(a: u64, b: u64) -> i32 {
    EQ_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    i32::from(arinsal_term::exact_eq(
        arinsal_beamasm::rt::fixture_term(a),
        arinsal_beamasm::rt::fixture_term(b),
    ))
}

/// `Eterm add_stacktrace(Process *c_p, Eterm Value, Eterm exc)` (beam_common.c) of a byte
/// test: no stack trace is built, the value is returned as is.
#[unsafe(no_mangle)]
extern "C" fn add_stacktrace(_: *mut arinsal_beamasm::ProcessHeader, value: u64, _: u64) -> u64 {
    value
}
