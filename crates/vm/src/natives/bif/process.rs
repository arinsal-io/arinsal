//! The BIFs of the calling process that have no larger subject: `self/0`, `hibernate/3`,
//! `bump_reductions/1` and `erts_internal:garbage_collect/1`.
//!
//! Port of erts/emulator/beam/bif.c (self_0, hibernate_3, bump_reductions_1,
//! erts_internal_garbage_collect_1), OTP-29.1.1.

use super::bif_h::bif_badarg;
use super::bif_h::bif_system_limit;
use super::bif_h::bump_reds;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::TermKind;
use arinsal_term::atoms;

/// `hibernate/3`.
// Port of erts/emulator/beam/bif.c:1366-1428 (`hibernate_3`), OTP-29.1.1.
pub(crate) extern "C" fn hibernate_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let registers = crate::proc_create::raw::registers_at(reg.cast());
    let [module, function, args] = crate::bif_table::bif_args::<3>(reg);
    if module.as_atom().is_none() || function.as_atom().is_none() {
        return bif_badarg(c_p);
    }
    // `MAX_ARG` (erl_vm.h): walk `is_list(args) && arity <= MAX_ARG`, then SYSTEM_LIMIT
    // when the remainder is still a list (`arity > MAX_ARG`), else BADARG if not NIL.
    const MAX_ARG: usize = 255;
    let mut arity = 0usize;
    let mut rest = args;
    while rest.classify() == TermKind::List && arity <= MAX_ARG {
        let Ok(cell) = arinsal_term::raw::Cons::try_from(rest) else {
            break;
        };
        rest = cell.tail();
        arity += 1;
    }
    if rest != Term::NIL {
        if arity > MAX_ARG {
            return bif_system_limit(c_p);
        }
        return bif_badarg(c_p);
    }

    // `BIF_P->stop = BIF_P->hend - CP_SIZE`; `return_trace_frames = 0`; `catches = 0`.
    let keep = arinsal_term::erts_cp_size();
    let words = p.heap().stack_words();
    if words >= keep {
        p.heap_mut().release_stack(words - keep);
    }
    if arinsal_term::erts_frame_layout() == arinsal_term::ErtsFrameLayout::FpRa {
        let stop = p.heap().abi.stop;
        p.heap_mut().abi.set_frame_pointer(stop);
    }
    p.heap_mut().abi.return_trace_frames = 0;
    p.heap_mut().abi.catches = 0;

    crate::beam_common::erts_hibernate(p, &mut registers.x_reg_array, 3);
    // `BIF_TRAP_CODE_PTR(BIF_P, beam_run_process, 3)`.
    p.heap_mut().abi.arity = 3;
    p.heap_mut().abi.i = crate::beam_jit_main::beam_run_process();
    p.heap_mut().abi.exc.freason = arinsal_term::exc::TRAP;
    Term::NON_VALUE
}

/// `bump_reductions/1`: `BIF_RET2(am_true, min(reds, CONTEXT_REDS))`.
// Port of erts/emulator/beam/bif.c (bump_reductions_1), OTP-29.1.1.
pub(crate) extern "C" fn bump_reductions_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [reds] = bif_args::<1>(reg);
    let Some(reds) = reds.as_small().filter(|reds| *reds >= 0) else {
        return bif_badarg(c_p);
    };
    let p = &mut crate::CP::bif_p(c_p);
    // `reds > CONTEXT_REDS` is capped; BIF_RET2 bumps after the cap.
    let reds = reds.min(i64::from(crate::process::CONTEXT_REDS)) as i32;
    bump_reds(p, reds);
    Term::atom(atoms::TRUE)
}

/// `self/0`: `c_p->common.id`, already the tagged pid on the header.
// Port of erts/emulator/beam/bif.c (self_0), OTP-29.1.1.
pub(crate) extern "C" fn self_0(c_p: *mut ProcessHeader, _reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    p.process().id()
}

/// `erts_internal:garbage_collect/1`.
// Port of erts/emulator/beam/bif.c:4077 (erts_internal_garbage_collect_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_garbage_collect_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg] = bif_args::<1>(reg);
    if arg == Term::atom(atoms::MAJOR) {
        p.heap_mut().request_full_sweep();
    } else if arg != Term::atom(atoms::MINOR) {
        return bif_badarg(c_p);
    }
    // Port of bif.c:4084 (`erts_garbage_collect(BIF_P, 0, NULL, 0)`): the caller spilled
    // live X registers, so this BIF passes no register roots.
    let gc = p.collect_heap_roots_objv(arinsal_term::raw::INVALID_HFRAG_PTR, &mut [], 0);
    p.bump_gc_reds(gc.reductions);
    // Port of bif.c:4085-4088: max-heap collection already set EXITING; THE_NON_VALUE with
    // that state, no extra freason.
    if p.process().erts_c_p_state_exiting() {
        return Term::NON_VALUE;
    }
    Term::atom(atoms::TRUE)
}
