//! Port of erts/emulator/beam/erl_fun.h and erl_term.h, OTP-29.1.1.

use super::{ExportEntry, FUN, FunEntry, FunRef, Term};

// Port of erts/emulator/beam/erl_fun.h (ErlFunThing, is_local_fun, fun_num_free), OTP-29.1.1.
#[inline(always)]
pub(crate) fn fun_from_header<'h>(term: Term, header: u64) -> FunRef<'h> {
    debug_assert_eq!(header & 63, FUN);
    // SAFETY: the caller keeps the boxed fun's heap live.
    let p = unsafe { term.raw_ptr() };
    // SAFETY: both fun kinds store their entry pointer one word after the header.
    let entry_slot = unsafe { p.add(1) };
    // SAFETY: the entry slot is initialized for every fun.
    let entry_word = unsafe { *entry_slot };
    if header & (1 << 24) != 0 {
        // SAFETY: the external-fun flag selects a permanent export entry.
        let entry = unsafe { &*(entry_word as *const ExportEntry) };
        FunRef::Export { entry }
    } else {
        // SAFETY: this local fun's entry is permanent.
        let entry = unsafe { &*(entry_word as *const FunEntry) };
        // SAFETY: the environment begins after the entry word, possibly at the allocation's end.
        let environment = unsafe { p.add(2) };
        // SAFETY: the header gives the number of initialized environment words.
        let free_vars =
            unsafe { std::slice::from_raw_parts(environment, ((header >> 16) & 255) as usize) };
        FunRef::Local { entry, free_vars }
    }
}
