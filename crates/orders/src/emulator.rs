//! What the shipped sources take from crates above them by symbol.

use crate::thr_progress::raw::ErtsAlcType_t;
use std::ffi::c_void;
use std::ptr::NonNull;

#[unsafe(export_name = "erts_alloc")]
fn erts_alloc(_: ErtsAlcType_t, size: usize) -> NonNull<c_void> {
    NonNull::new(crate::model::alloc_block(size)).expect("a block")
}

/// The block lives until the end of the order.
#[unsafe(export_name = "erts_free")]
unsafe fn erts_free(_: ErtsAlcType_t, _: NonNull<c_void>) {}

#[unsafe(export_name = "erl_crash_dump_v")]
fn erl_crash_dump_v(slogan: &[u8]) {
    panic!("crash dump: {}", String::from_utf8_lossy(slogan));
}
