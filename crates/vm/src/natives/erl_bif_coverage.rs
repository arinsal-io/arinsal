//! The coverage BIFs of erl_bif_coverage.c.
//!
//! Port of erts/emulator/beam/erl_bif_coverage.c (code_coverage_support_0,
//! code_set_coverage_mode_1, code_get_coverage_mode_0, code_get_coverage_mode_1,
//! code_get_coverage_2, code_reset_coverage_1), OTP-29.1.1. Each BIF is
//! `bif_table[].f` with `(c_p, reg, I)`.

use crate::code_ix::{code_tables, erts_active_code_ix};
use crate::load::native_code_version;
use crate::natives::bif::{bif_badarg, bif_ret, bif_system_limit};
use crate::{Process, VmError};
use arinsal_beamasm::ProcessHeader;
use arinsal_bifs::ProcessHeapHandle;
use arinsal_loader::CoverageMode;
use arinsal_term::{Term, TermBuilder, atoms, global_atoms};

/// `MAX_SMALL` used by coverage counters.
const COVERAGE_MAX_SMALL: u64 = arinsal_term::MAX_SMALL as u64;
/// `LINE_INVALID_LOCATION`.
const LINE_INVALID_LOCATION: u32 = 0;
/// `LOC_LINE(Loc)`.
const LOC_LINE_MASK: u32 = (1 << 24) - 1;
/// `ERTS_COV_*` of beam_load.h.
const ERTS_COV_NONE: u64 = 0;
const ERTS_COV_FUNCTION: u64 = 1;
const ERTS_COV_FUNCTION_COUNTERS: u64 = 2;
const ERTS_COV_LINE: u64 = 3;
const ERTS_COV_LINE_COUNTERS: u64 = 4;

fn badarg() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(atoms::BADARG)))
}

fn system_limit() -> VmError {
    VmError::Trap(crate::exceptions::Trap::error(Term::atom(
        atoms::SYSTEM_LIMIT,
    )))
}

fn ret(c_p: *mut ProcessHeader, i: u64, result: Result<Term, VmError>) -> u64 {
    match result {
        Ok(value) => crate::native_hooks::raw(value),
        Err(VmError::Trap(trap)) if trap.reason == Term::atom(atoms::BADARG) => bif_badarg(c_p),
        Err(VmError::Trap(trap)) if trap.reason == Term::atom(atoms::SYSTEM_LIMIT) => {
            bif_system_limit(c_p)
        }
        Err(error) => bif_ret(c_p, i, Err(error)),
    }
}

// Port of erts/emulator/beam/erl_bif_coverage.c:50-116, OTP-29.1.1.
fn coverage_mode_atom(mode: CoverageMode) -> Term {
    Term::atom(match mode {
        CoverageMode::None => atoms::NONE,
        CoverageMode::Function => atoms::FUNCTION,
        CoverageMode::FunctionCounters => atoms::FUNCTION_COUNTERS,
        CoverageMode::Line => atoms::LINE,
        CoverageMode::LineCounters => atoms::LINE_COUNTERS,
    })
}

pub(crate) fn coverage_mode_from(term: Term) -> Option<CoverageMode> {
    let text = global_atoms().text(term.as_atom()?)?;
    match text {
        "none" => Some(CoverageMode::None),
        "function" => Some(CoverageMode::Function),
        "function_counters" => Some(CoverageMode::FunctionCounters),
        "line" => Some(CoverageMode::Line),
        "line_counters" => Some(CoverageMode::LineCounters),
        _ => None,
    }
}

/// `modp->curr.code_hdr` of `erts_get_module(module)`.
// Port of erts/emulator/beam/erl_bif_coverage.c:133-141, OTP-29.1.1.
fn coverage_version(
    module: Term,
) -> Result<&'static crate::beamasm_integration::CompiledVersion, VmError> {
    let name = global_atoms()
        .text(module.as_atom().ok_or_else(badarg)?)
        .ok_or_else(badarg)?;
    let tables = code_tables(erts_active_code_ix());
    let id = tables.loaded.get(name).copied().ok_or_else(badarg)?;
    let version = native_code_version(&tables.code_meta, id).ok_or_else(badarg)?;
    if !version.has_code_hdr() {
        return Err(badarg());
    }
    Ok(version.as_ref())
}

fn coverage_mode_from_hdr(mode: u64) -> CoverageMode {
    match mode {
        ERTS_COV_FUNCTION => CoverageMode::Function,
        ERTS_COV_FUNCTION_COUNTERS => CoverageMode::FunctionCounters,
        ERTS_COV_LINE => CoverageMode::Line,
        ERTS_COV_LINE_COUNTERS => CoverageMode::LineCounters,
        ERTS_COV_NONE => CoverageMode::None,
        _ => CoverageMode::None,
    }
}

fn coverage_count(value: u64, flags: bool) -> Term {
    if flags {
        Term::atom(if value == 0 {
            atoms::FALSE
        } else {
            atoms::TRUE
        })
    } else {
        Term::small(value.min(COVERAGE_MAX_SMALL) as i64)
            .expect("coverage counter fits small integer")
    }
}

fn make_list(
    process: &mut Process,
    values: impl IntoIterator<Item = Term>,
) -> Result<Term, VmError> {
    TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
        .list_from_iter(values)
        .map_err(|_| system_limit())
}

fn make_tuple(process: &mut Process, values: &[Term]) -> Result<Term, VmError> {
    TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
        .tuple(values)
        .map_err(|_| system_limit())
}

/// Body of `code:get_coverage/2`.
// Port of erts/emulator/beam/erl_bif_coverage.c:164-440, OTP-29.1.1.
pub(crate) fn get_coverage(process: &mut Process, args: &[Term]) -> Result<Term, VmError> {
    let kind = args[0].as_atom().ok_or_else(badarg)?;
    let hdr = coverage_version(args[1])?;
    if kind == atoms::FUNCTION {
        get_function_coverage(process, hdr)
    } else if kind == atoms::LINE {
        get_line_coverage(process, hdr)
    } else if global_atoms().text(kind) == Some("cover_id_line") {
        get_cover_id_line(process, hdr)
    } else {
        Err(badarg())
    }
}

/// Body of `code:reset_coverage/1`.
// Port of erts/emulator/beam/erl_bif_coverage.c:444-482, OTP-29.1.1.
pub(crate) fn reset_coverage(module: Term) -> Result<Term, VmError> {
    let hdr = coverage_version(module)?;
    if !hdr.reset_coverage() {
        return Err(badarg());
    }
    Ok(Term::atom(atoms::OK))
}

fn skip_module_info(function: arinsal_term::Atom, arity: u8) -> bool {
    function == atoms::MODULE_INFO && arity <= 1
}

// Port of erts/emulator/beam/erl_bif_coverage.c:164-279 (get_function_coverage), OTP-29.1.1.
fn get_function_coverage(
    process: &mut Process,
    hdr: &crate::beamasm_integration::CompiledVersion,
) -> Result<Term, VmError> {
    let mode = hdr.coverage_mode();
    let n = hdr.coverage_num_functions();
    let mut rows = Vec::new();
    match mode {
        ERTS_COV_FUNCTION | ERTS_COV_FUNCTION_COUNTERS => {
            let flags = mode == ERTS_COV_FUNCTION;
            for i in 0..n {
                let (function, arity) = hdr.coverage_function_mfa(i).ok_or_else(badarg)?;
                if skip_module_info(function, arity) {
                    continue;
                }
                let count = if flags {
                    u64::from(hdr.coverage_byte(i) != 0)
                } else {
                    hdr.coverage_word(i)
                };
                rows.push(function_row(process, function, arity, count, flags)?);
            }
        }
        ERTS_COV_LINE | ERTS_COV_LINE_COUNTERS => {
            for i in 0..n {
                let (function, arity) = hdr.coverage_function_mfa(i).ok_or_else(badarg)?;
                if skip_module_info(function, arity) {
                    continue;
                }
                let (index, high) = hdr.coverage_func_range(i);
                let covered = (index..high).any(|slot| {
                    if mode == ERTS_COV_LINE {
                        hdr.coverage_byte(slot) != 0
                    } else {
                        hdr.coverage_word(slot) != 0
                    }
                });
                rows.push(function_row(
                    process,
                    function,
                    arity,
                    u64::from(covered),
                    true,
                )?);
            }
        }
        _ => return Err(badarg()),
    }
    make_list(process, rows)
}

// Port of erts/emulator/beam/erl_bif_coverage.c:284-342 (get_line_coverage), OTP-29.1.1.
fn get_line_coverage(
    process: &mut Process,
    hdr: &crate::beamasm_integration::CompiledVersion,
) -> Result<Term, VmError> {
    let mode = hdr.coverage_mode();
    if !matches!(mode, ERTS_COV_LINE | ERTS_COV_LINE_COUNTERS) {
        return Err(badarg());
    }
    let flags = mode == ERTS_COV_LINE;
    let mut rows = Vec::new();
    for i in 0..hdr.line_coverage_len() {
        if !hdr.line_coverage_valid(i) {
            continue;
        }
        let location = hdr.line_location(i);
        if location == LINE_INVALID_LOCATION {
            continue;
        }
        let count = if flags {
            u64::from(hdr.coverage_byte(i) != 0)
        } else {
            hdr.coverage_word(i)
        };
        let key = Term::small(i64::from(location & LOC_LINE_MASK)).ok_or_else(badarg)?;
        rows.push(make_tuple(process, &[key, coverage_count(count, flags)])?);
    }
    make_list(process, rows)
}

// Port of erts/emulator/beam/erl_bif_coverage.c:347-404 (get_cover_id_line), OTP-29.1.1.
fn get_cover_id_line(
    process: &mut Process,
    hdr: &crate::beamasm_integration::CompiledVersion,
) -> Result<Term, VmError> {
    if hdr.coverage_mode() != ERTS_COV_LINE_COUNTERS {
        return Err(badarg());
    }
    let mut rows = Vec::new();
    for i in 0..hdr.line_coverage_len() {
        if !hdr.line_coverage_valid(i) {
            continue;
        }
        if hdr.line_location(i) == LINE_INVALID_LOCATION {
            continue;
        }
        let key = Term::small(i64::from(hdr.loc_index_to_cover_id(i))).ok_or_else(badarg)?;
        rows.push(make_tuple(
            process,
            &[key, coverage_count(hdr.coverage_word(i), false)],
        )?);
    }
    make_list(process, rows)
}

fn function_row(
    process: &mut Process,
    function: arinsal_term::Atom,
    arity: u8,
    count: u64,
    flags: bool,
) -> Result<Term, VmError> {
    let mfa = make_tuple(
        process,
        &[
            Term::atom(function),
            Term::small(i64::from(arity)).ok_or_else(badarg)?,
        ],
    )?;
    make_tuple(process, &[mfa, coverage_count(count, flags)])
}

/// `code:coverage_support/0`.
// Port of erts/emulator/beam/erl_bif_coverage.c (code_coverage_support_0), OTP-29.1.1.
pub(crate) extern "C" fn code_coverage_support_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

/// `code:set_coverage_mode/1`.
// Port of erts/emulator/beam/erl_bif_coverage.c (code_set_coverage_mode_1), OTP-29.1.1.
pub(crate) extern "C" fn code_set_coverage_mode_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [mode] = crate::bif_table::bif_args::<1>(reg);
    let Some(next) = coverage_mode_from(mode) else {
        return bif_badarg(c_p);
    };
    let previous = crate::code_ix::global().coverage_mode();
    crate::code_ix::global().set_coverage_mode(next);
    ret(c_p, i, Ok(coverage_mode_atom(previous)))
}

/// `code:get_coverage_mode/0`.
// Port of erts/emulator/beam/erl_bif_coverage.c (code_get_coverage_mode_0), OTP-29.1.1.
pub(crate) extern "C" fn code_get_coverage_mode_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::native_hooks::raw(coverage_mode_atom(crate::code_ix::global().coverage_mode()))
}

/// `code:get_coverage_mode/1`.
// Port of erts/emulator/beam/erl_bif_coverage.c (code_get_coverage_mode_1), OTP-29.1.1.
pub(crate) extern "C" fn code_get_coverage_mode_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [module] = crate::bif_table::bif_args::<1>(reg);
    ret(c_p, i, get_coverage_mode_1(module))
}

fn get_coverage_mode_1(module: Term) -> Result<Term, VmError> {
    let hdr = coverage_version(module)?;
    Ok(coverage_mode_atom(coverage_mode_from_hdr(
        hdr.coverage_mode(),
    )))
}

/// `code:get_coverage/2`.
// Port of erts/emulator/beam/erl_bif_coverage.c (code_get_coverage_2), OTP-29.1.1.
pub(crate) extern "C" fn code_get_coverage_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let args = crate::bif_table::bif_args::<2>(reg);
    ret(c_p, i, get_coverage(process, &args))
}

/// `code:reset_coverage/1`.
// Port of erts/emulator/beam/erl_bif_coverage.c (code_reset_coverage_1), OTP-29.1.1.
pub(crate) extern "C" fn code_reset_coverage_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let [module] = crate::bif_table::bif_args::<1>(reg);
    ret(c_p, i, reset_coverage(module))
}
