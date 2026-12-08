//! Runtime helper bodies called by BeamAsm generated code.
//!
//! Port of erts/emulator/beam/jit/x86/instr_bif.cpp:1136 (`get_on_load_address`).
//! Also ports erts/emulator/beam/beam_common.c (`expand_error_value`), OTP-29.1.1.

use arinsal_beamasm::ProcessHeader;
use arinsal_term::Term;

/// Resolves the on-load function in the process-visible active code tables.
// Port of erts/emulator/beam/jit/x86/instr_bif.cpp:1136 (get_on_load_address), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn get_on_load_address(header: *mut ProcessHeader, module_raw: u64) -> usize {
    let p = &mut crate::CP::bif_p(header);
    let ix = crate::code_ix::erts_active_code_ix();
    let address = crate::native_hooks::from_raw(module_raw)
        .as_atom()
        .and_then(|module| {
            let instance = crate::module::erts_get_module(&module, ix)?.on_load()?;
            instance.on_load_address()
        });
    match address {
        Some(address) => address,
        None => {
            p.heap_mut().abi.exc.freason = arinsal_term::exc::EXC_BADARG;
            0
        }
    }
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::GetOnLoadAddressFn = get_on_load_address;

/// `ERTS_VBUMP_REDS`: take `reds` from the slice without counting them in the process's own
/// reductions; the part beyond what is left ends the slice.
// Port of erts/emulator/beam/bif.h:85 (ERTS_VBUMP_REDS), OTP-29.1.1.
#[inline(always)]
pub(crate) fn vbump_reds(p: &mut crate::CP<'_>, reds: i32) {
    if p.heap().abi.fcalls >= reds {
        p.heap_mut().abi.fcalls -= reds;
        p.process().add_sched_virtual_reds(reds as u32);
    } else {
        if p.heap().abi.fcalls > 0 {
            p.process()
                .add_sched_virtual_reds(p.heap().abi.fcalls as u32);
        }
        p.heap_mut().abi.fcalls = 0;
    }
}

/// `exception_tag[GET_EXC_CLASS(freason)]`: the class of any raised `freason`.
// Port of erts/emulator/beam/error.h (GET_EXC_CLASS) and beam_common.c (handle_error:
// `exception_tag[GET_EXC_CLASS(c_p->freason)]`), OTP-29.1.1.
#[inline]
pub(crate) fn get_exc_class(freason: u64) -> arinsal_term::exc::Class {
    match arinsal_term::exc::exc_class(freason) {
        arinsal_beamasm::exc::EXTAG_EXIT => arinsal_term::exc::Class::Exit,
        arinsal_beamasm::exc::EXTAG_THROWN => arinsal_term::exc::Class::Throw,
        _ => arinsal_term::exc::Class::Error,
    }
}

/// The error term for `freason`'s exit code. Does not update `c_p->fvalue` or
/// `c_p->freason`.
// Port of erts/emulator/beam/beam_common.c:742-777 (expand_error_value) and :382 (error_atom),
// OTP-29.1.1.
pub(crate) fn expand_error_value(p: &mut crate::CP<'_>, freason: u64, value: Term) -> Term {
    use arinsal_term::atoms;
    const ERROR_ATOM: [arinsal_term::Atom; 23] = [
        atoms::INTERNAL_ERROR,
        atoms::NORMAL,
        atoms::INTERNAL_ERROR,
        atoms::BADARG,
        atoms::BADARITH,
        atoms::BADMATCH,
        atoms::FUNCTION_CLAUSE,
        atoms::CASE_CLAUSE,
        atoms::IF_CLAUSE,
        atoms::UNDEF,
        atoms::BADFUN,
        atoms::BADARITY,
        atoms::TIMEOUT_VALUE,
        atoms::NOPROC,
        atoms::NOTALIVE,
        atoms::SYSTEM_LIMIT,
        atoms::TRY_CLAUSE,
        atoms::NOTSUP,
        atoms::BADMAP,
        atoms::BADKEY,
        atoms::BADRECORD,
        atoms::BADFIELD,
        atoms::NOVALUE,
    ];
    // GET_EXC_INDEX: `(x & EXC_INDEXBITS) >> 10`; erts ASSERTs `r < NUMBER_EXIT_CODES`.
    let r = ((freason & arinsal_beamasm::exc::EXC_INDEXBITS) >> 10) as usize;
    match r {
        // Primary exceptions use fvalue as it is.
        0 => value,
        // Some common exceptions: value -> {atom, value}.
        5 | 7 | 10 | 11 | 16 | 18 | 19 | 20 | 21 | 22 => {
            p.heap_mut().halloc_tuple2(Term::atom(ERROR_ATOM[r]), value)
        }
        // Other exceptions just use an atom as descriptor.
        _ => Term::atom(ERROR_ATOM[r]),
    }
}
