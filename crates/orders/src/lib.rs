//! Walks through the orders in which a few threads can run the small lock-free parts of the
//! runtime (docs/runtime/thread-orders.md). The code that is walked is the shipped one: see
//! build.rs. Everything here is a test; nothing depends on this package.
#![cfg(test)]

#[path = "../faults.rs"]
#[expect(dead_code, reason = "build.rs plants them, the tests name them")]
mod faults;
mod model;
/// The shipped sources.
#[allow(
    unused,
    clippy::all,
    clippy::undocumented_unsafe_blocks,
    unfulfilled_lint_expectations,
    reason = "they are linted in the crates they ship in"
)]
mod shipped_sources {
    include!(concat!(env!("OUT_DIR"), "/shipped.rs"));
}
use shipped_sources::{drv, erts_process, term, thr_progress, vm};

mod alloc;
mod emulator;
mod nif;
mod poll;
mod process_lock;
mod scheduler;
mod thread_progress;
mod threads;
