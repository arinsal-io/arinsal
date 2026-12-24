//! `code:get_debug_info/1`: the debug items of the current code of a module.
//!
//! Port of erts/emulator/beam/beam_bif_load.c (code_get_debug_info_1), OTP-29.1.1.

use crate::code_ix::erts_active_code_ix;
use crate::module::{Module, erts_get_module};
use crate::natives::bif::erts_bif_prep_error;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::exc::EXC_BADARG;
use arinsal_term::{ErtsCodePtr, HeapReservation, Term, TermBuilder, atoms};

/// `code:get_debug_info/1`.
// Port of erts/emulator/beam/beam_bif_load.c (code_get_debug_info_1), OTP-29.1.1.
pub(crate) extern "C" fn code_get_debug_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [module] = crate::bif_table::bif_args::<1>(reg);
    get_debug_info(p, module)
}

// Port of erts/emulator/beam/beam_bif_load.c:1275-1459 (code_get_debug_info_1), OTP-29.1.1.
pub(super) fn get_debug_info(p: &mut crate::CP<'_>, module: Term) -> Term {
    const MAP3_SZ: usize = 10;
    const LOADER_X_REG: u64 = 0x3;
    const LOADER_Y_REG: u64 = 0x7;

    let Some(module) = module.as_atom() else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let Some(instance) = erts_get_module(&module, erts_active_code_ix()).and_then(Module::curr)
    else {
        return erts_bif_prep_error(p, EXC_BADARG);
    };
    let hdr = instance.code_hdr();
    let lt = crate::code_ix::raw::code_header_line_table(hdr);
    let Some(items) = crate::code_ix::raw::code_header_debug_items(hdr) else {
        return Term::atom(atoms::NONE);
    };
    let mut alloc_size = 0usize;
    let active_items: Vec<_> = items
        .iter()
        // An item without an `i_debug_line` (never instrumented) has no location.
        .filter(|item| item.location_index != u32::MAX)
        .map(|item| {
            let terms = crate::code_ix::raw::debug_item_terms(item);
            let num_vars = item.num_vars as usize;
            let calls_terms = &terms[2 * num_vars..];
            // [ {Line, #{frame_size => FrameSize, vars => Pairs, calls => Calls}} ]
            alloc_size += 2 + 3 + MAP3_SZ + num_vars * (2 + 3 + 3);
            let mut n = calls_terms.len();
            while n != 0 {
                let tp = n - 1;
                alloc_size += 2;
                if n > 1 && calls_terms[tp - 1].as_small().is_some() {
                    alloc_size += 3;
                    n -= 2;
                } else if n > 2
                    && calls_terms[tp - 2]
                        .as_small()
                        .is_some_and(|arity| arity <= 255)
                {
                    alloc_size += 4;
                    n -= 3;
                } else {
                    n -= 1;
                }
            }
            (item, terms)
        })
        .collect();
    if active_items.is_empty() {
        return Term::NIL;
    }
    let am_entry = crate::atom_cache::put("entry");
    let am_x = crate::atom_cache::put("x");
    let am_y = crate::atom_cache::put("y");
    let am_value = crate::atom_cache::put("value");
    let am_frame_size = crate::atom_cache::put("frame_size");
    let am_vars = crate::atom_cache::put("vars");
    let am_calls = crate::atom_cache::put("calls");
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let mut reserved = HeapReservation::new(&mut heap, alloc_size);
    let mut builder = TermBuilder::new(&mut reserved);
    let mut result = Term::NIL;
    for (item, terms) in active_items.into_iter().rev() {
        let location = crate::code_ix::raw::line_tab_loc(lt, item.location_index as usize);
        let frame_size = match i32::from(item.frame_size) {
            arinsal_beam::BEAMFILE_FRAMESIZE_ENTRY => am_entry,
            arinsal_beam::BEAMFILE_FRAMESIZE_NONE => Term::atom(atoms::NONE),
            words => Term::make_small(i64::from(words)),
        };
        let num_vars = item.num_vars as usize;
        let mut var_list = Term::NIL;
        for pair in terms[..2 * num_vars].as_chunks::<2>().0.iter().rev() {
            // `loader_tag`: an X or Y register, else a live literal value.
            let loader_word = pair[1].word();
            let (tag, value) = match loader_word & 0xF {
                LOADER_X_REG => (am_x, Term::make_small((loader_word >> 4) as i64)),
                LOADER_Y_REG => (am_y, Term::make_small((loader_word >> 4) as i64)),
                _ => (am_value, pair[1]),
            };
            let tagged = builder.tuple2(tag, value);
            let var = builder.tuple2(pair[0], tagged);
            var_list = builder.cons(var, var_list);
        }
        // The calls are read from the last term back: `[Arity + MAX_ARG + 1, Function]` is a
        // local call, `[Arity, Module, Function]` a remote one, anything else a live term.
        let calls_terms = &terms[2 * num_vars..];
        let mut calls_list = Term::NIL;
        let mut n = calls_terms.len();
        while n != 0 {
            let tp = n - 1;
            let call = if n > 1
                && let Some(arity) = calls_terms[tp - 1].as_small()
            {
                let func = calls_terms[tp];
                n -= 2;
                builder.tuple2(func, Term::make_small(arity - 256))
            } else if n > 2
                && calls_terms[tp - 2]
                    .as_small()
                    .is_some_and(|arity| arity <= 255)
            {
                let module = calls_terms[tp - 1];
                let func = calls_terms[tp];
                let arity = calls_terms[tp - 2];
                n -= 3;
                builder.tuple3(module, func, arity)
            } else {
                let call = calls_terms[tp];
                n -= 1;
                call
            };
            calls_list = builder.cons(call, calls_list);
        }
        // MAP3 stores the keys in this order, which is not map key order.
        let map = builder.map3(
            [am_frame_size, am_vars, am_calls],
            [frame_size, var_list, calls_list],
        );
        let entry = builder.tuple2(
            Term::make_small(i64::from(crate::beam_ranges::loc_line(location))),
            map,
        );
        result = builder.cons(entry, result);
    }
    reserved.finish();
    result
}
