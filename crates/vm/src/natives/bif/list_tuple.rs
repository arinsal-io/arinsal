//! The list and tuple BIFs: `hd/1`, `tl/1`, `element/2`, `tuple_size/1`, `setelement/3`,
//! `tuple_to_list/1`, `list_to_tuple/1`, `make_tuple/2,3`, `append_element/2`,
//! `delete_element/2` and `insert_element/3`.
//!
//! Port of erts/emulator/beam/bif.c (hd_1, tl_1, element_2, tuple_size_1, setelement_3,
//! tuple_to_list_1, list_to_tuple_1, make_tuple_2, make_tuple_3, append_element_2,
//! delete_element_2, insert_element_3), OTP-29.1.1.

use super::bif_h::bif_badarg;
use super::raw;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::TermBuilder;

/// `hd/1`. The JIT has its own implementation (`get_hd` and the guard BIF); this is the body
/// `apply` and the export entry reach.
// Port of erts/emulator/beam/bif.c (hd_1), OTP-29.1.1.
pub(crate) extern "C" fn hd_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [list] = bif_args::<1>(reg);
    match arinsal_term::raw::Cons::try_from(list) {
        Ok(cons) => cons.head(),
        Err(_) => bif_badarg(c_p),
    }
}

/// `tl/1`.
// Port of erts/emulator/beam/bif.c (tl_1), OTP-29.1.1.
pub(crate) extern "C" fn tl_1(c_p: *mut ProcessHeader, reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let [list] = bif_args::<1>(reg);
    match arinsal_term::raw::Cons::try_from(list) {
        Ok(cons) => cons.tail(),
        Err(_) => bif_badarg(c_p),
    }
}

/// `element/2`.
// Port of erts/emulator/beam/bif.c (element_2), OTP-29.1.1.
pub(crate) extern "C" fn element_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [index, tuple] = bif_args::<2>(reg);
    let element = index
        .as_small()
        .filter(|ix| *ix >= 1)
        .zip(arinsal_term::raw::Tuple::try_from(tuple).ok())
        .and_then(|(ix, tuple)| tuple.get(ix as usize - 1));
    match element {
        Some(value) => value,
        None => bif_badarg(c_p),
    }
}

/// `tuple_size/1`.
// Port of erts/emulator/beam/bif.c (tuple_size_1), OTP-29.1.1.
pub(crate) extern "C" fn tuple_size_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [term] = bif_args::<1>(reg);
    match arinsal_term::raw::Tuple::try_from(term) {
        // A tuple's arity is below 2^24, a small integer.
        Ok(tuple) => Term::make_small(tuple.arity() as i64),
        Err(_) => bif_badarg(c_p),
    }
}

/// `setelement/3`: one `HAlloc` of `arity + 1` words, the copy of the tuple, then the replaced
/// element.
// Port of erts/emulator/beam/bif.c:2976-3002 (setelement_3), OTP-29.1.1.
pub(crate) extern "C" fn setelement_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    raw::setelement_body(p.heap_mut(), reg, || bif_badarg(c_p))
}

/// `ERTS_MAX_TUPLE_SIZE`.
// Port of erts/emulator/beam/erl_term.h (ERTS_MAX_TUPLE_SIZE), OTP-29.1.1.
pub(super) const ERTS_MAX_TUPLE_SIZE: usize = arinsal_term::MAX_ARITYVAL;

/// `tuple_to_list/1`: `n` cons cells, filled from the last element to the first.
// Port of erts/emulator/beam/bif.c:3762-3786 (tuple_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn tuple_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term] = bif_args::<1>(reg);
    let Ok(tuple) = arinsal_term::raw::Tuple::try_from(term) else {
        return bif_badarg(c_p);
    };
    tuple.to_list(p.heap_mut())
}

/// `list_to_tuple/1`.
// Port of erts/emulator/beam/bif.c:3789-3814 (list_to_tuple_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_tuple_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    raw::list_to_tuple_body(p.heap_mut(), list, || bif_badarg(c_p))
}

/// The arity argument of `make_tuple/2,3`, `None` for `BADARG`.
fn make_tuple_arity(n: Term) -> Option<usize> {
    n.as_small()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n <= ERTS_MAX_TUPLE_SIZE)
}

/// `make_tuple/2`.
// Port of erts/emulator/beam/bif.c:3006-3024 (make_tuple_2), OTP-29.1.1.
pub(crate) extern "C" fn make_tuple_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [n, initial] = bif_args::<2>(reg);
    let Some(n) = make_tuple_arity(n) else {
        return bif_badarg(c_p);
    };
    p.heap_mut().make_tuple(n, initial)
}

/// `make_tuple/3`: the tuple of `BIF_ARG_2`, then each `{Index, Value}` of the list stored.
// Port of erts/emulator/beam/bif.c:3027-3077 (make_tuple_3), OTP-29.1.1.
pub(crate) extern "C" fn make_tuple_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [n, initial, mut list] = bif_args::<3>(reg);
    let Some(limit) = make_tuple_arity(n) else {
        return bif_badarg(c_p);
    };
    let mut builder = TermBuilder::new(p.heap_mut());
    let mut tuple = builder.reserve_tuple(limit, initial);
    while let Ok(cons) = arinsal_term::raw::Cons::try_from(list) {
        list = cons.tail();
        let Some(entry) = arinsal_term::raw::Tuple::try_from(cons.head())
            .ok()
            .filter(|entry| entry.arity() == 2)
        else {
            return bif_badarg(c_p);
        };
        let Some(index) = entry.get(0).and_then(Term::as_small) else {
            return bif_badarg(c_p);
        };
        let index = (index as usize).wrapping_sub(1);
        if index >= limit {
            return bif_badarg(c_p);
        }
        tuple.set(
            index,
            entry.get(1).expect("a two-tuple has a second element"),
        );
    }
    if list != Term::NIL {
        return bif_badarg(c_p);
    }
    tuple.finish()
}

/// `append_element/2`.
// Port of erts/emulator/beam/bif.c:3083-3108 (append_element_2), OTP-29.1.1.
pub(crate) extern "C" fn append_element_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [tuple, value] = bif_args::<2>(reg);
    let Some(source) = arinsal_term::raw::Tuple::try_from(tuple)
        .ok()
        .filter(|source| source.arity() < ERTS_MAX_TUPLE_SIZE)
    else {
        return bif_badarg(c_p);
    };
    p.heap_mut().append_element(source, value)
}

/// `delete_element/2`.
// Port of erts/emulator/beam/bif.c:3144-3180 (delete_element_2), OTP-29.1.1.
pub(crate) extern "C" fn delete_element_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [index, tuple] = bif_args::<2>(reg);
    let Ok(source) = arinsal_term::raw::Tuple::try_from(tuple) else {
        return bif_badarg(c_p);
    };
    let Some(ix) = index
        .as_small()
        .filter(|ix| *ix >= 1 && *ix as usize <= source.arity())
    else {
        return bif_badarg(c_p);
    };
    p.heap_mut().delete_element(source, ix as usize)
}

/// `insert_element/3`.
// Port of erts/emulator/beam/bif.c:3110-3141 (insert_element_3), OTP-29.1.1.
pub(crate) extern "C" fn insert_element_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [index, tuple, value] = bif_args::<3>(reg);
    let Ok(source) = arinsal_term::raw::Tuple::try_from(tuple) else {
        return bif_badarg(c_p);
    };
    let Some(ix) = index
        .as_small()
        .filter(|ix| *ix >= 1 && *ix as usize <= source.arity() + 1)
    else {
        return bif_badarg(c_p);
    };
    p.heap_mut().insert_element(source, ix as usize, value)
}
