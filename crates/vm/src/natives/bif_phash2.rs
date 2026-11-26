//! `erlang:phash2/1,2`.
//!
//! Port of erts/emulator/beam/bif.c (`phash2_1`, `phash2_2`) and
//! erts/emulator/beam/erl_term_hashing.c (`trapping_make_hash2`), OTP-29.1.1. The walk keeps its
//! hash state and ESTACK in this stack-local run; only a yield moves that state into the magic
//! binary used by `BIF_TRAP1` / `BIF_TRAP2`.

use super::bif::bif_ret;
use super::erl_bif_lists::bif_trap;
use crate::bif_traps::TrapContext;
use crate::natives::bif::bif_badarg;
use crate::{Process, VmError};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsMakeHash2Context, Hash2Progress, MagicBin, Term, TermBuilder};

/// `sizeof(ErtsMakeHash2Context)` on a 64-bit build: the magic binary's `orig_size`.
// Port of erts/emulator/beam/erl_term_hashing.c (ErtsMakeHash2Context), OTP-29.1.1.
const ERTS_HASH2_CONTEXT_SIZE: usize = 136;

/// `erlang:phash2/1`.
// Port of erts/emulator/beam/bif.c (phash2_1), OTP-29.1.1.
pub(crate) extern "C" fn phash2_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [term] = crate::bif_table::bif_args::<1>(reg);
    let result = trapping_make_hash2(process, term, None, crate::bif_table::BIF_ERLANG_PHASH2_1)
        .map(phash2_1_result);
    bif_ret(c_p, i, result)
}

/// `erlang:phash2/2`.
// Port of erts/emulator/beam/bif.c (phash2_2), OTP-29.1.1.
pub(crate) extern "C" fn phash2_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [term, range_term] = crate::bif_table::bif_args::<2>(reg);
    let Some(range) = phash2_range_arg(range_term) else {
        return bif_badarg(c_p);
    };
    let result = trapping_make_hash2(
        process,
        term,
        Some(range_term),
        crate::bif_table::BIF_ERLANG_PHASH2_2,
    )
    .map(|hash| phash2_2_result(hash, range));
    bif_ret(c_p, i, result)
}

/// `trapping_make_hash2`: resume a magic context or begin a stack-local `make_hash2_helper` walk.
// Port of erts/emulator/beam/erl_term_hashing.c (trapping_make_hash2, make_hash2_helper) and
// erts/emulator/beam/bif.c (phash2_1, phash2_2), OTP-29.1.1.
fn trapping_make_hash2(
    process: &mut Process,
    term: Term,
    trap_range: Option<Term>,
    bif_number: usize,
) -> Result<u32, VmError> {
    if let Some(hash) = arinsal_term::hash2_immediate(term) {
        return Ok(hash);
    }

    let iterations = i64::from(process.heap.abi.fcalls.max(0))
        .saturating_mul(arinsal_term::HASH2_ITERATIONS_PER_RED);
    if term.is_magic_ref()
        && let Some(progress) =
            term.with_magic_payload_mut::<TrapContext<ErtsMakeHash2Context>, _>(|context| {
                process.set_gc_enabled(true);
                match arinsal_term::resume_make_hash2(&mut context.0, iterations) {
                    Hash2Progress::Yield(state) => {
                        context.0 = state;
                        None
                    }
                    Hash2Progress::Done { hash, used } => Some((hash, used)),
                }
            })
    {
        return match progress {
            Some((hash, used)) => {
                bump_reds(process, used);
                Ok(hash)
            }
            None => {
                process.set_gc_enabled(false);
                bump_all_reds(process);
                Err(bif_trap(
                    trap_export(bif_number),
                    trap_args(term, trap_range),
                ))
            }
        };
    }

    match arinsal_term::trapping_make_hash2(term, iterations) {
        Hash2Progress::Done { hash, used } => {
            bump_reds(process, used);
            Ok(hash)
        }
        Hash2Progress::Yield(context) => {
            let state = save_trap_state(process, context);
            Err(bif_trap(
                trap_export(bif_number),
                trap_args(state, trap_range),
            ))
        }
    }
}

fn phash2_1_result(hash: u32) -> Term {
    Term::small((hash & ((1 << 27) - 1)) as i64).expect("phash2 result is a small integer")
}

fn phash2_2_result(hash: u32, range: u32) -> Term {
    let value = if range == 0 { hash } else { hash % range };
    Term::small(value as i64).expect("phash2 result is a small integer")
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

fn bump_reds(process: &mut Process, used: i64) {
    let reductions = (used / arinsal_term::HASH2_ITERATIONS_PER_RED).max(0) as i32;
    process.heap.abi.fcalls = (process.heap.abi.fcalls - reductions).max(0);
}

fn bump_all_reds(process: &mut Process) {
    process.heap.abi.fcalls = 0;
}

fn save_trap_state(process: &mut Process, context: ErtsMakeHash2Context) -> Term {
    let state = MagicBin::with_erts_payload_size_and_refn(
        TrapContext::new(context),
        ERTS_HASH2_CONTEXT_SIZE,
        arinsal_sched::unique::next_ref_words(),
    );
    let state = TermBuilder::new(&mut process.heap).magic_ref(state);
    process.set_gc_enabled(false);
    bump_all_reds(process);
    state
}

fn trap_export(bif_number: usize) -> &'static arinsal_term::ExportEntry {
    crate::bif_table::trap_export(bif_number)
}

fn trap_args(state: Term, range: Option<Term>) -> Vec<Term> {
    match range {
        Some(range) => vec![state, range],
        None => vec![state],
    }
}
