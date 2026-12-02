//! `erlang:phash2/1,2`.
//!
//! Port of erts/emulator/beam/bif.c (`phash2_1`, `phash2_2`) and
//! erts/emulator/beam/erl_term_hashing.c (`trapping_make_hash2`), OTP-29.1.1. The walk keeps its
//! hash state and ESTACK in this stack-local run; only a yield moves that state into the magic
//! binary used by `BIF_TRAP1` / `BIF_TRAP2`.

use crate::Process;
use crate::natives::bif::bif_badarg;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsMakeHash2Context, Term};

/// `erlang:phash2/1`.
// Port of erts/emulator/beam/bif.c (phash2_1), OTP-29.1.1.
pub(crate) extern "C" fn phash2_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [term] = crate::bif_table::bif_args::<1>(reg);
    let mut trap_state = Term::NON_VALUE;
    let hash = trapping_make_hash2(process, term, &mut trap_state);
    if trap_state == Term::NON_VALUE {
        return Term::make_small(i64::from(hash & ((1 << 27) - 1))).word();
    }
    trap(
        process,
        crate::bif_table::BIF_ERLANG_PHASH2_1,
        &[trap_state],
    )
}

/// `erlang:phash2/2`.
// Port of erts/emulator/beam/bif.c (phash2_2), OTP-29.1.1.
pub(crate) extern "C" fn phash2_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [term, range_term] = crate::bif_table::bif_args::<2>(reg);
    let Some(range) = phash2_range_arg(range_term) else {
        return bif_badarg(c_p);
    };
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let mut trap_state = Term::NON_VALUE;
    let hash = trapping_make_hash2(process, term, &mut trap_state);
    if trap_state != Term::NON_VALUE {
        return trap(
            process,
            crate::bif_table::BIF_ERLANG_PHASH2_2,
            &[trap_state, range_term],
        );
    }
    let value = if range == 0 { hash } else { hash % range };
    Term::make_small(i64::from(value)).word()
}

/// `trapping_make_hash2`: resume a magic context or begin a stack-local `make_hash2_helper` walk.
// Port of erts/emulator/beam/erl_term_hashing.c (trapping_make_hash2, make_hash2_helper) and
// erts/emulator/beam/bif.c (phash2_1, phash2_2), OTP-29.1.1.
fn trapping_make_hash2(process: &mut Process, term: Term, trap_state: &mut Term) -> u32 {
    if let Some(hash) = arinsal_term::hash2_immediate(term) {
        return hash;
    }

    if let Some(hash) = term.with_magic_payload_mut::<ErtsMakeHash2Context, _>(|context| {
        process.set_gc_enabled(true);
        arinsal_term::resume_make_hash2(term, context, &mut process.heap, trap_state)
    }) {
        return hash;
    }

    arinsal_term::trapping_make_hash2(term, &mut process.heap, trap_state)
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
fn trap(process: &mut Process, bif_number: usize, args: &[Term]) -> u64 {
    let reg = crate::beam_common::erts_proc_sched_x_reg_array(process);
    super::bif::erts_bif_prep_trap(
        process,
        reg,
        crate::bif_table::trap_export(bif_number),
        args,
    );
    arinsal_term::THE_NON_VALUE
}
