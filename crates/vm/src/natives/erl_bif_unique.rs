//! Reference and unique integer BIFs.
//!
//! Port of erts/emulator/beam/erl_bif_unique.c and erl_bif_unique.h, OTP-29.1.1. The scheduler's
//! reference and ordinary unique-integer BIFs reach their counters through
//! `erts_proc_sched_data(c_p)`.

use crate::Process;
use crate::bif_table::bif_args;
use crate::natives::bif::bif_badarg;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{Term, TermBuilder, atoms};

/// `erlang:make_ref/0`.
// Port of erts/emulator/beam/erl_bif_unique.c:822 (make_ref_0) and
// erl_bif_unique.h (erts_sched_make_ref_in_buffer), OTP-29.1.1.
pub(crate) extern "C" fn make_ref_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let scheduler_data = &process.scheduler_data;
    let result = Term::local_ref_with_process_heap(&mut process.heap, || {
        scheduler_data
            .erts_proc_sched_data(|esdp| esdp.erts_sched_make_ref_in_array())
            .expect("make_ref_0 runs on a scheduler")
    });
    result.word()
}

fn option_flags(options: Term) -> Option<(bool, bool)> {
    // Port of erts/emulator/beam/erl_bif_unique.c (unique_integer_1), OTP-29.1.1: the option
    // list is walked comparing each element with `am_monotonic` and `am_positive`.
    const MONOTONIC: Term = Term::atom(atoms::MONOTONIC);
    const POSITIVE: Term = Term::atom(atoms::POSITIVE);
    let mut positive = false;
    let mut monotonic = false;
    let mut modlist = options;
    while let Ok(cons) = arinsal_term::raw::Cons::try_from(modlist) {
        let (option, next) = cons.pair();
        match option {
            MONOTONIC => monotonic = true,
            POSITIVE => positive = true,
            _ => return None,
        }
        modlist = next;
    }
    (modlist == Term::NIL).then_some((positive, monotonic))
}

// Port of erts/emulator/beam/erl_bif_unique.c (unique_integer_bif), OTP-29.1.1.
#[inline(always)]
fn unique_integer_bif(process: &mut Process, positive: bool) -> Term {
    let value =
        arinsal_sched::erts_proc_sched_data_ref(process, |esdp| esdp.next_unique_integer(positive))
            .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)");
    TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap)).int_from_i128(value)
}

// Port of erts/emulator/beam/erl_bif_unique.c (unique_monotonic_integer_bif), OTP-29.1.1.
fn unique_monotonic_integer_bif(process: &mut Process, positive: bool) -> Term {
    let value = if positive {
        arinsal_sched::unique::next_unique_monotonic_positive()
    } else {
        arinsal_sched::unique::next_unique_monotonic()
    };
    TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap)).int_from_i128(value)
}

/// `erlang:unique_integer/0`.
// Port of erts/emulator/beam/erl_bif_unique.c (unique_integer_0), OTP-29.1.1.
pub(crate) extern "C" fn unique_integer_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    unique_integer_bif(process, false).word()
}

/// `erlang:unique_integer/1`.
// Port of erts/emulator/beam/erl_bif_unique.c (unique_integer_1), OTP-29.1.1.
pub(crate) extern "C" fn unique_integer_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let Some((positive, monotonic)) = option_flags(bif_args::<1>(reg)[0]) else {
        return bif_badarg(c_p);
    };
    if monotonic {
        unique_monotonic_integer_bif(process, positive).word()
    } else {
        unique_integer_bif(process, positive).word()
    }
}
