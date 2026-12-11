//! Reference and unique integer BIFs.
//!
//! Port of erts/emulator/beam/erl_bif_unique.c and erl_bif_unique.h, OTP-29.1.1. The scheduler's
//! reference and ordinary unique-integer BIFs reach their counters through
//! `erts_proc_sched_data(c_p)`.

use crate::bif_table::bif_args;
use crate::natives::bif::bif_badarg;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, atoms};

/// `erts_sched_make_ref_in_buffer(esdp, hp)` on `c_p`'s heap: `HAlloc` three words and fill them
/// from `esdp->ref++`.
// Port of erts/emulator/beam/erl_bif_unique.h:190-199 (erts_sched_make_ref_in_buffer), OTP-29.1.1.
#[inline]
pub(crate) fn erts_sched_make_ref_in_buffer(
    esdp: &crate::ErtsSchedulerData,
    c_p: &mut crate::CP<'_>,
) -> Term {
    Term::local_ref_with_process_heap(c_p.heap_mut(), |_| {
        let mut ref_n = [0; 3];
        esdp.erts_sched_make_ref_in_array(&mut ref_n);
        ref_n
    })
}

/// `erlang:make_ref/0`.
// Port of erts/emulator/beam/erl_bif_unique.c:822 (make_ref_0) and
// erl_bif_unique.h (erts_sched_make_ref_in_buffer), OTP-29.1.1.
pub(crate) extern "C" fn make_ref_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let mut p = crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(
        Term::local_ref_with_process_heap(p.heap_mut(), |heap| {
            let mut ref_n = [0; 3];
            crate::ProcSchedData::from_heap(heap)
                .erts_proc_sched_data(|esdp| esdp.erts_sched_make_ref_in_array(&mut ref_n))
                .expect("make_ref_0 runs on a scheduler");
            ref_n
        })
        .word(),
    )
}

/// `erts_make_ref(c_p)`: a new ordinary reference on `c_p`'s heap, its numbers made by the
/// current scheduler straight into the ref thing.
// Port of erts/emulator/beam/erl_bif_unique.c:134-147 (erts_make_ref), OTP-29.1.1.
#[inline]
pub(crate) fn erts_make_ref(c_p: &mut crate::CP<'_>) -> Term {
    Term::local_ref_with_process_heap(c_p.heap_mut(), |_| {
        let mut ref_n = [0; 3];
        crate::unique::erts_make_ref_in_array(&mut ref_n);
        ref_n
    })
}

/// `erts_make_pid_ref(c_p)`: a new reference carrying `c_p`'s pid (an alias or a spawn
/// request reference).
// Port of erts/emulator/beam/erl_bif_unique.c:149-170 (erts_make_pid_ref), OTP-29.1.1.
#[inline]
pub(crate) fn erts_make_pid_ref(c_p: &mut crate::CP<'_>) -> Term {
    let pid = c_p.pid();
    let mut heap = ProcessHeapHandle(c_p.heap_mut());
    let mut ref_n = [0; 3];
    crate::unique::erts_make_ref_in_array(&mut ref_n);
    Term::local_pid_ref(&mut heap, ref_n, pid.into())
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
fn unique_integer_bif(p: &mut crate::CP<'_>, positive: bool) -> Term {
    let value =
        crate::erts_proc_sched_data_ref(p.process(), |esdp| esdp.next_unique_integer(positive))
            .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)");
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_i128(value)
}

// Port of erts/emulator/beam/erl_bif_unique.c (unique_monotonic_integer_bif), OTP-29.1.1.
fn unique_monotonic_integer_bif(p: &mut crate::CP<'_>, positive: bool) -> Term {
    let value = if positive {
        crate::unique::next_unique_monotonic_positive()
    } else {
        crate::unique::next_unique_monotonic()
    };
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_i128(value)
}

/// `erlang:unique_integer/0`.
// Port of erts/emulator/beam/erl_bif_unique.c (unique_integer_0), OTP-29.1.1.
pub(crate) extern "C" fn unique_integer_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    crate::native_hooks::from_raw(unique_integer_bif(p, false).word())
}

/// `erlang:unique_integer/1`.
// Port of erts/emulator/beam/erl_bif_unique.c (unique_integer_1), OTP-29.1.1.
pub(crate) extern "C" fn unique_integer_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let Some((positive, monotonic)) = option_flags(bif_args::<1>(reg)[0]) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(if monotonic {
        unique_monotonic_integer_bif(p, positive).word()
    } else {
        unique_integer_bif(p, positive).word()
    })
}
