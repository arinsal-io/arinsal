//! The coverage BIFs of erl_bif_coverage.c.
//!
//! Port of erts/emulator/beam/erl_bif_coverage.c (code_coverage_support_0,
//! code_set_coverage_mode_1, code_get_coverage_mode_0, code_get_coverage_mode_1,
//! code_get_coverage_2, code_reset_coverage_1), OTP-29.1.1. Each BIF is
//! `bif_table[].f` with `(c_p, reg, I)`.

use crate::Process;
use crate::code_ix::erts_active_code_ix;
use crate::natives::bif::bif_badarg;
use arinsal_beamasm::ProcessHeader;
use arinsal_loader::CoverageMode;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{Term, TermBuilder, atoms, exc, global_atoms};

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
fn coverage_version(module: Term) -> Option<&'static crate::beamasm_integration::CompiledVersion> {
    let name = global_atoms().text(module.as_atom()?)?;
    let instance = crate::module::erts_get_module(name, erts_active_code_ix())
        .and_then(crate::module::Module::curr)?;
    let version = instance.code().native();
    version.has_code_hdr().then(|| version.as_ref())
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

fn make_list(process: &mut Process, values: &[Term]) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(&mut process.heap))
        .list_from_slice(values)
        .expect("coverage table length fits a cons list")
}

fn skip_module_info(function: arinsal_term::Atom, arity: u8) -> bool {
    function == atoms::MODULE_INFO && arity <= 1
}

// Port of erts/emulator/beam/erl_bif_coverage.c:164-279 (get_function_coverage), OTP-29.1.1.
fn get_function_coverage(
    process: &mut Process,
    hdr: &crate::beamasm_integration::CompiledVersion,
) -> Term {
    let mode = hdr.coverage_mode();
    let n = hdr.coverage_num_functions();
    let mut rows = Vec::new();
    match mode {
        ERTS_COV_FUNCTION | ERTS_COV_FUNCTION_COUNTERS => {
            let flags = mode == ERTS_COV_FUNCTION;
            for i in 0..n {
                let Some((function, arity)) = hdr.coverage_function_mfa(i) else {
                    process.heap.abi.exc.freason = exc::EXC_BADARG;
                    return Term::NON_VALUE;
                };
                if skip_module_info(function, arity) {
                    continue;
                }
                let count = if flags {
                    u64::from(hdr.coverage_byte(i) != 0)
                } else {
                    hdr.coverage_word(i)
                };
                rows.push(function_row(process, function, arity, count, flags));
            }
        }
        ERTS_COV_LINE | ERTS_COV_LINE_COUNTERS => {
            for i in 0..n {
                let Some((function, arity)) = hdr.coverage_function_mfa(i) else {
                    process.heap.abi.exc.freason = exc::EXC_BADARG;
                    return Term::NON_VALUE;
                };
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
                ));
            }
        }
        _ => {
            process.heap.abi.exc.freason = exc::EXC_BADARG;
            return Term::NON_VALUE;
        }
    }
    make_list(process, &rows)
}

// Port of erts/emulator/beam/erl_bif_coverage.c:284-342 (get_line_coverage), OTP-29.1.1.
fn get_line_coverage(
    process: &mut Process,
    hdr: &crate::beamasm_integration::CompiledVersion,
) -> Term {
    let mode = hdr.coverage_mode();
    if !matches!(mode, ERTS_COV_LINE | ERTS_COV_LINE_COUNTERS) {
        process.heap.abi.exc.freason = exc::EXC_BADARG;
        return Term::NON_VALUE;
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
        let key = Term::small(i64::from(location & LOC_LINE_MASK)).expect("line fits a small");
        rows.push(
            process
                .heap
                .halloc_tuple2(key, coverage_count(count, flags)),
        );
    }
    make_list(process, &rows)
}

// Port of erts/emulator/beam/erl_bif_coverage.c:347-404 (get_cover_id_line), OTP-29.1.1.
fn get_cover_id_line(
    process: &mut Process,
    hdr: &crate::beamasm_integration::CompiledVersion,
) -> Term {
    if hdr.coverage_mode() != ERTS_COV_LINE_COUNTERS {
        process.heap.abi.exc.freason = exc::EXC_BADARG;
        return Term::NON_VALUE;
    }
    let mut rows = Vec::new();
    for i in 0..hdr.line_coverage_len() {
        if !hdr.line_coverage_valid(i) {
            continue;
        }
        if hdr.line_location(i) == LINE_INVALID_LOCATION {
            continue;
        }
        let key =
            Term::small(i64::from(hdr.loc_index_to_cover_id(i))).expect("cover id fits a small");
        rows.push(
            process
                .heap
                .halloc_tuple2(key, coverage_count(hdr.coverage_word(i), false)),
        );
    }
    make_list(process, &rows)
}

fn function_row(
    process: &mut Process,
    function: arinsal_term::Atom,
    arity: u8,
    count: u64,
    flags: bool,
) -> Term {
    let arity = Term::small(i64::from(arity)).expect("arity fits a small");
    let mfa = process.heap.halloc_tuple2(Term::atom(function), arity);
    process
        .heap
        .halloc_tuple2(mfa, coverage_count(count, flags))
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
    _i: u64,
) -> u64 {
    let [mode] = crate::bif_table::bif_args::<1>(reg);
    let Some(next) = coverage_mode_from(mode) else {
        return bif_badarg(c_p);
    };
    let previous = crate::code_ix::global().coverage_mode();
    crate::code_ix::global().set_coverage_mode(next);
    coverage_mode_atom(previous).word()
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
    _i: u64,
) -> u64 {
    let [module] = crate::bif_table::bif_args::<1>(reg);
    let Some(hdr) = coverage_version(module) else {
        return bif_badarg(c_p);
    };
    coverage_mode_atom(coverage_mode_from_hdr(hdr.coverage_mode())).word()
}

/// `code:get_coverage/2`.
// Port of erts/emulator/beam/erl_bif_coverage.c (code_get_coverage_2), OTP-29.1.1.
pub(crate) extern "C" fn code_get_coverage_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [kind, module] = crate::bif_table::bif_args::<2>(reg);
    let (Some(kind), Some(hdr)) = (kind.as_atom(), coverage_version(module)) else {
        return bif_badarg(c_p);
    };
    let result = if kind == atoms::FUNCTION {
        get_function_coverage(process, hdr)
    } else if kind == atoms::LINE {
        get_line_coverage(process, hdr)
    } else if global_atoms().text(kind) == Some("cover_id_line") {
        get_cover_id_line(process, hdr)
    } else {
        return bif_badarg(c_p);
    };
    result.word()
}

/// `code:reset_coverage/1`.
// Port of erts/emulator/beam/erl_bif_coverage.c (code_reset_coverage_1), OTP-29.1.1.
pub(crate) extern "C" fn code_reset_coverage_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [module] = crate::bif_table::bif_args::<1>(reg);
    let Some(hdr) = coverage_version(module) else {
        return bif_badarg(c_p);
    };
    if !hdr.reset_coverage() {
        return bif_badarg(c_p);
    }
    Term::atom(atoms::OK).word()
}
