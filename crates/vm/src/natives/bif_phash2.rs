//! `erlang:phash2/1,2`.
//!
//! Port of erts/emulator/beam/bif.c (`phash2_1`, `phash2_2`), OTP-29.1.1.

use crate::natives::bif::bif_badarg;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;

#[inline(never)]
fn trapping_make_hash2(p: &mut crate::CP<'_>, term: Term, trap_state: &mut Term) -> u32 {
    let (hash, resumed) = arinsal_term::trapping_make_hash2(term, p.heap_mut(), trap_state);
    if resumed {
        crate::proc_create::raw::erts_move_delayed_gc_tasks_if_any(p.as_ptr());
    }
    hash
}

/// `erlang:phash2/1`.
// Port of erts/emulator/beam/bif.c (phash2_1), OTP-29.1.1.
pub(crate) extern "C" fn phash2_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term] = crate::bif_table::bif_args::<1>(reg);
    let mut trap_state = Term::NON_VALUE;
    let hash = trapping_make_hash2(p, term, &mut trap_state);
    if trap_state == Term::NON_VALUE {
        return crate::native_hooks::from_raw(
            Term::make_small(i64::from(hash & ((1 << 27) - 1))).word(),
        );
    }
    crate::native_hooks::from_raw(trap(
        p,
        crate::bif_table::BIF_ERLANG_PHASH2_1,
        &[trap_state],
    ))
}

/// `erlang:phash2/2`.
// Port of erts/emulator/beam/bif.c (phash2_2), OTP-29.1.1.
pub(crate) extern "C" fn phash2_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [term, range_term] = crate::bif_table::bif_args::<2>(reg);
    let Some(range) = phash2_range_arg(range_term) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let p = &mut crate::CP::bif_p(c_p);
    let mut trap_state = Term::NON_VALUE;
    let hash = trapping_make_hash2(p, term, &mut trap_state);
    if trap_state != Term::NON_VALUE {
        return crate::native_hooks::from_raw(trap(
            p,
            crate::bif_table::BIF_ERLANG_PHASH2_2,
            &[trap_state, range_term],
        ));
    }
    let value = if range == 0 { hash } else { hash % range };
    crate::native_hooks::from_raw(Term::make_small(i64::from(value)).word())
}

fn phash2_range_arg(term: Term) -> Option<u32> {
    let range = u64::try_from(term.as_small()?).ok()?;
    if range == 1_u64 << 32 {
        Some(0)
    } else if range != 0 && range <= u64::from(u32::MAX) {
        Some(range as u32)
    } else {
        None
    }
}

// Port of erts/emulator/beam/bif.h:403-415 (BIF_TRAP1, BIF_TRAP2), OTP-29.1.1.
#[cold]
#[inline(never)]
fn trap(p: &mut crate::CP<'_>, bif_number: usize, args: &[Term]) -> u64 {
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
    super::bif::erts_bif_prep_trap(p, reg, crate::bif_table::trap_export(bif_number), args);
    arinsal_term::THE_NON_VALUE
}
