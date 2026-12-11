//! The match-specification BIFs of erl_db_util.c that `guard_tab` points at.
//!
//! Port of erts/emulator/beam/erl_db_util.c (db_get_trace_control_word_0,
//! db_set_trace_control_word_1, db_set_trace_control_word_fake_1, db_length_1,
//! trace_control_word), OTP-29.1.1. Each is a `(c_p, reg, I)` body like every `bif_table[].f`.

use crate::bif_table::bif_args;
use crate::natives::bif::bif_badarg;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::raw::Cons;
use std::sync::atomic::{AtomicU32, Ordering};

// Port of erts/emulator/beam/erl_db_util.c (trace_control_word), OTP-29.1.1.
static TRACE_CONTROL_WORD: AtomicU32 = AtomicU32::new(0);

/// `db_get_trace_control_word(p)`: `erts_make_integer(trace_control_word, p)`; a 32-bit value is
/// always a small.
// Port of erts/emulator/beam/erl_db_util.c (db_get_trace_control_word), OTP-29.1.1.
pub(crate) fn db_get_trace_control_word() -> Term {
    Term::small(i64::from(TRACE_CONTROL_WORD.load(Ordering::Acquire)))
        .expect("a 32-bit value is a small")
}

/// `db_set_trace_control_word(p, new)`: the old word, or `BIF_ERROR(p, BADARG)` as `None`.
// Port of erts/emulator/beam/erl_db_util.c (db_set_trace_control_word), OTP-29.1.1.
pub(crate) fn db_set_trace_control_word(new: Term) -> Option<Term> {
    let value = u32::try_from(arinsal_arith::big::term_to_uint(new)?).ok()?;
    let old = TRACE_CONTROL_WORD.swap(value, Ordering::Release);
    Some(Term::small(i64::from(old)).expect("a 32-bit value is a small"))
}

/// The trace control word BIF `get_tcw/0` of `guard_tab`.
// Port of erts/emulator/beam/erl_db_util.c (db_get_trace_control_word_0), OTP-29.1.1.
pub(crate) extern "C" fn db_get_trace_control_word_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(db_get_trace_control_word()))
}

/// The trace control word BIF `set_tcw/1` of `guard_tab`.
// Port of erts/emulator/beam/erl_db_util.c (db_set_trace_control_word_1), OTP-29.1.1.
pub(crate) extern "C" fn db_set_trace_control_word_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [new] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(match db_set_trace_control_word(new) {
        Some(old) => crate::native_hooks::raw(old),
        None => bif_badarg(c_p),
    })
}

/// The `set_tcw_fake/1` of `guard_tab`: validates the word, changes nothing.
// Port of erts/emulator/beam/erl_db_util.c (db_set_trace_control_word_fake_1), OTP-29.1.1.
pub(crate) extern "C" fn db_set_trace_control_word_fake_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [new] = bif_args::<1>(reg);
    crate::native_hooks::from_raw(
        match arinsal_arith::big::term_to_uint(new).and_then(|value| u32::try_from(value).ok()) {
            Some(_) => crate::native_hooks::raw(db_get_trace_control_word()),
            None => bif_badarg(c_p),
        },
    )
}

/// `length/1` of `guard_tab`: the non-trapping walk.
// Port of erts/emulator/beam/erl_db_util.c (db_length_1), OTP-29.1.1.
pub(crate) extern "C" fn db_length_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [mut list] = bif_args::<1>(reg);
    let mut count = 0i64;
    while let Ok(cons) = Cons::try_from(list) {
        count += 1;
        list = cons.tail();
    }
    if list != Term::NIL {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    crate::native_hooks::from_raw(crate::native_hooks::raw(
        Term::small(count).expect("a list length is a small"),
    ))
}
