//! The BIFs of match specifications: match_spec_test, ets:match_spec_compile, run_r and is_compiled_ms.
//! Port of erts/emulator/beam/erl_db.c, OTP-29.1.1.

use super::db_switch_cret;
use crate::bif_table::bif_args;
use crate::db::match_spec::{MatchDialect, MatchProgram};
use crate::natives::ets;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, TermKind, atoms};

/// `erlang:match_spec_test/3`.
// Port of erts/emulator/beam/erl_db_util.c (match_spec_test_3, match_spec_test), OTP-29.1.1.
pub(crate) extern "C" fn match_spec_test_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_MATCH_SPEC_TEST_3;
    let p = &mut crate::CP::bif_p(c_p);
    let [against, specification, dialect] = bif_args::<3>(reg);
    let dialect = match dialect.as_atom() {
        Some(atoms::TABLE) => MatchDialect::Table,
        Some(atoms::TRACE) => MatchDialect::Trace,
        _ => return crate::natives::bif::bif_badarg(c_p),
    };
    let cret = crate::db::match_spec::match_spec_test(p, against, specification, dialect);
    db_switch_cret(c_p, cret, BIF_IX)
}

/// `ets:match_spec_compile/1`.
// Port of erts/emulator/beam/erl_db.c (ets_match_spec_compile_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_match_spec_compile_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_MATCH_SPEC_COMPILE_1;
    let p = &mut crate::CP::bif_p(c_p);
    let [spec] = bif_args::<1>(reg);
    let cret = MatchProgram::compile(spec)
        .map(|program| program.reference(&mut ProcessHeapHandle(p.heap_mut())));
    db_switch_cret(c_p, cret, BIF_IX)
}

/// `ets:match_spec_run_r/3`: run a compiled program, consing each match onto the accumulator
/// and trapping with the tail when the reductions are used.
// Port of erts/emulator/beam/erl_db.c (ets_match_spec_run_r_3), OTP-29.1.1.
pub(crate) extern "C" fn ets_match_spec_run_r_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const BIF_IX: usize = crate::bif_table::BIF_ETS_MATCH_SPEC_RUN_R_3;
    let p = &mut crate::CP::bif_p(c_p);
    let [mut lst, compiled, mut ret] = bif_args::<3>(reg);
    if lst != Term::NIL && lst.classify() != TermKind::List {
        return crate::natives::bif::bif_badarg(c_p);
    }
    let Some(mp) = MatchProgram::from_reference(compiled) else {
        return crate::natives::bif::bif_badarg(c_p);
    };
    let mut i: isize = 0;
    while let Some((object, tail)) = ets::list_next(lst) {
        if i == crate::process::CONTEXT_REDS as isize {
            crate::natives::bif::bump_all_reds(p);
            return crate::natives::bif::erts_bif_prep_trap_ret(
                p,
                crate::bif_table::trap_export(BIF_IX),
                &[lst, compiled, ret],
            );
        }
        match mp.run(p, object) {
            Ok(Some(value)) => {
                ret = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).cons(value, ret);
            }
            Ok(None) => {}
            Err(error) => {
                return db_switch_cret(c_p, Err(error), BIF_IX);
            }
        }
        lst = tail;
        i += 1;
    }
    if lst != Term::NIL {
        return crate::natives::bif::bif_badarg(c_p);
    }
    crate::natives::bif::bump_reds(p, i.clamp(0, i32::MAX as isize) as i32);
    ret
}

/// `ets:is_compiled_ms/1`.
// Port of erts/emulator/beam/erl_db.c (ets_is_compiled_ms_1), OTP-29.1.1.
pub(crate) extern "C" fn ets_is_compiled_ms_1(
    _c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reference] = bif_args::<1>(reg);
    ets::boolean_term(MatchProgram::from_reference(reference).is_some())
}
