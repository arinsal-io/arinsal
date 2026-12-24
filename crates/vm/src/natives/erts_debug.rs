//! Introspection natives implemented by the emulator debug modules.
// Port of erts/emulator/beam/beam_debug.c (erts_debug_dirty_3, erts_debug_dirty_cpu_2,
// erts_debug_dirty_io_2, erts_debug_flat_size_1, erts_debug_same_2), erl_bif_info.c
// (erts_debug_get_internal_state_1, erts_debug_set_internal_state_2), and erl_trace.c
// (system monitor event producers), OTP-29.1.1.

mod alcu_blockscan;
mod dirty_test;
mod internal_state_get;
mod internal_state_set;
mod raw;
mod relations;
mod stack_check;
mod system_monitor;
mod tier2_state;

use alcu_blockscan::BlockscanScanner;
pub(crate) use alcu_blockscan::{
    ErtsAlcuBlockscanYieldData, erts_alcu_gather_alloc_histograms, erts_alcu_gather_carrier_info,
    erts_handle_yielded_alcu_blockscan,
};
pub(crate) use dirty_test::{erts_debug_dirty_3, erts_debug_dirty_cpu_2, erts_debug_dirty_io_2};
pub(crate) use internal_state_get::internal_state_get;
pub(crate) use internal_state_set::internal_state_set;
pub(crate) use system_monitor::{
    after_collection, after_port_task, erts_chk_sys_mon_long_msgq_off,
    erts_chk_sys_mon_long_msgq_on, erts_timestamp_millis, long_msgq_ignores_next,
    monitor_busy_dist_port, monitor_long_schedule_proc, notify_busy_port, schedule_in_long_msgq,
};

use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, global_atoms};
use std::sync::atomic::{AtomicBool, Ordering};

static INTERNAL_STATE: AtomicBool = AtomicBool::new(false);

static TEST_LONG_GC_SLEEP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static UNIQUE_MONOTONIC_INTEGER_STATE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(u64::MAX);
static BINARY_LOOP_LIMIT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The `binary_loop_limit` debug state: zero means no limit.
pub(crate) fn binary_loop_limit() -> u64 {
    BINARY_LOOP_LIMIT.load(Ordering::Relaxed)
}

fn arg_name(term: Term) -> Option<&'static str> {
    Some(global_atoms().text(term.as_atom()?))
}

/// Heap words required by `erts_bld_uint` / `erts_bld_uword` for an unsigned 64-bit value.
// Port of erts/emulator/beam/utils.c (erts_bld_uint), OTP-29.1.1.
#[inline]
fn uint_words(value: u64) -> usize {
    2 * usize::from(value > arinsal_term::MAX_SMALL as u64)
}

/// `erts_debug:flat_size/1`.
// Port of erts/emulator/beam/beam_debug.c (erts_debug_flat_size_1), OTP-29.1.1.
pub(crate) extern "C" fn flat_size_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term] = crate::bif_table::bif_args::<1>(reg);
    TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
        .int_from_u64(arinsal_term::flat_size(term) as u64)
}

/// `erts_debug:same/2`.
// Port of erts/emulator/beam/beam_debug.c (erts_debug_same_2), OTP-29.1.1.
pub(crate) extern "C" fn same_2(_c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [left, right] = crate::bif_table::bif_args::<2>(reg);
    Term::atom(if left == right {
        arinsal_term::atoms::TRUE
    } else {
        arinsal_term::atoms::FALSE
    })
}

#[cfg(test)]
mod check_io_tests {
    use super::*;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn check_io_debug_counts_live_nif_selection() {
        let _node = crate::boot::test_node();
        let initial = crate::check_io::debug_info();
        let previous = INTERNAL_STATE.swap(true, Ordering::Relaxed);
        let (reader, _writer) = UnixStream::pair().unwrap();
        let registration = crate::check_io::register(
            reader.as_raw_fd(),
            crate::check_io::InterestSet {
                readable: true,
                writable: false,
            },
            |_, _| {},
        )
        .unwrap();
        // Same counters the `check_io_debug` selector reports as {0, UsedFds, DriverSelects, NifSelects}.
        let stats = crate::check_io::debug_info();
        similar_asserts::assert_eq!(
            (stats.used_fds, stats.driver_selects, stats.nif_selects),
            (
                initial.used_fds + 1,
                initial.driver_selects,
                initial.nif_selects + 1
            )
        );
        crate::check_io::deregister(registration);
        INTERNAL_STATE.store(previous, Ordering::Relaxed);
    }
}

/// The zero-size data of the probe magic binary.
struct EmptyMagicRef;
// erl_bif_info.c: empty_magic_ref_destructor.
arinsal_term::magic_payload!(EmptyMagicRef => empty_magic_ref_destructor);
