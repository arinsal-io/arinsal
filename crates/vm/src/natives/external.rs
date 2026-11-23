//! The BIFs of external.c.
//!
//! Port of erts/emulator/beam/external.c (term_to_binary_1/2, term_to_iovec_1/2,
//! term_to_binary_trap_1, erts_term_to_binary_int, external_size_1/2, binary_to_term_1/2,
//! binary_to_term_trap_1, binary_to_term_int, erts_debug_dist_ext_to_term_2), OTP-29.1.1.
//! Each BIF is `bif_table[].f` with `(c_p, reg, I)`. `erts_term_to_binary_int` runs the
//! TTBContext through TTBSize / TTBEncode / TTBCompress on the stack; only a pass that runs
//! out of reductions exports the context into a magic binary (`EXPORT_CONTEXT`), disables
//! collection and `BIF_TRAP1`s to the hidden `erts_internal:term_to_binary_trap/1` with
//! `{Term, Opts, MagicRef, BifIx}` (`RETURN_STATE`).

use crate::Process;
use crate::bif_traps::TrapContext;
use crate::natives::bif::{badarg, bif_badarg, bif_badarg_with_cause, bif_ret, bif_system_limit};
use crate::natives::erl_bif_lists::bif_trap;
use crate::natives::erl_iolist::{charge, create_holder, gc_enable};
use crate::natives::external_dec::{B2tContext, B2tState};
use crate::natives::external_dec_size::B2tSizeState;
use crate::natives::external_dist::{
    ERTS_DIST_EXT_ATOM_TRANS_TAB, ErtsDistExternal, ErtsDistExternalData, erts_decode_dist_ext,
    erts_decode_dist_ext_size,
};
use arinsal_beamasm::ProcessHeader;
use arinsal_external::{
    EncodeError, TERM_TO_BINARY_LOOP_FACTOR, TtbContext, TtbContextStorage, TtbStep,
};
use arinsal_term::raw::BinRef;
use arinsal_term::{HeapReservation, MagicBin, Term, TermBuilder, TermError, atoms};

static TERM_TO_BINARY_TRAP_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
static BINARY_TO_TERM_TRAP_EXPORT: std::sync::OnceLock<arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();

/// Initialize `term_to_binary_trap_export` and `binary_to_term_trap_export`.
// Port of erts/emulator/beam/external.c:124-133 (`erts_init_external`), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::bif_traps::init_hidden_export(
        &TERM_TO_BINARY_TRAP_EXPORT,
        "erts_internal",
        "term_to_binary_trap",
        1,
        crate::bif_table::bif!(term_to_binary_trap_1),
    );
    crate::bif_traps::init_hidden_export(
        &BINARY_TO_TERM_TRAP_EXPORT,
        "erts_internal",
        "binary_to_term_trap",
        1,
        crate::bif_table::bif!(binary_to_term_trap_1),
    );
}

fn term_to_binary_trap_export() -> &'static arinsal_term::ExportEntry {
    TERM_TO_BINARY_TRAP_EXPORT
        .get()
        .expect("term_to_binary_trap_export initialized by erl_init")
}

fn binary_to_term_trap_export() -> &'static arinsal_term::ExportEntry {
    BINARY_TO_TERM_TRAP_EXPORT
        .get()
        .expect("binary_to_term_trap_export initialized by erl_init")
}

/// The BIF error of a failure of either layer.
fn encode_error(error: EncodeError) -> TermError {
    match error {
        EncodeError::BadArg => TermError::BadArg,
        EncodeError::SystemLimit => TermError::SystemLimit,
    }
}

fn bif_term_error(c_p: *mut ProcessHeader, error: TermError) -> u64 {
    match error {
        TermError::SystemLimit => bif_system_limit(c_p),
        _ => bif_badarg(c_p),
    }
}

/// `sizeof(TTBContext)` on a 64-bit build (its encode union is the largest member): the magic
/// binary's `orig_size`.
// Port of erts/emulator/beam/dist.h (TTBContext), OTP-29.1.1.
const ERTS_TTB_CONTEXT_SIZE: usize = 296;

/// BIF numbers stored in the `term_to_binary_trap_1` state tuple, in OTP `bif.tab` order.
// Port of erts/emulator/beam/external.c (BIF_term_to_binary_1 ... BIF_term_to_iovec_2),
// OTP-29.1.1.
const TTB_BIF_INDEXES: [usize; 4] = [
    crate::bif_table::bif_index("erlang", "term_to_binary", 1),
    crate::bif_table::bif_index("erlang", "term_to_binary", 2),
    crate::bif_table::bif_index("erlang", "term_to_iovec", 1),
    crate::bif_table::bif_index("erlang", "term_to_iovec", 2),
];
const TTB_ARITIES: [usize; 4] = [1, 2, 1, 2];

type TtbHolder = TrapContext<TtbContext>;

/// Node name and creation for locally tagged pids, ports and references; read only when the
/// term being encoded holds one (erts reads `erts_this_node` in `enc_internal_pid`).
fn local_node_source() -> (arinsal_term::Atom, u32) {
    // `erts_this_node` is read without any lock.
    arinsal_term::this_node()
}

/// `erlang:term_to_binary/1`.
// Port of erts/emulator/beam/external.c (term_to_binary_1), OTP-29.1.1.
pub(crate) extern "C" fn term_to_binary_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [term] = crate::bif_table::bif_args::<1>(reg);
    let mut uninit = std::mem::MaybeUninit::uninit();
    let storage =
        match TtbContextStorage::initialize(&mut uninit, term, None, false, local_node_source) {
            Ok(storage) => storage,
            Err(error) => return bif_term_error(c_p, encode_error(error)),
        };
    let reds = process.heap.abi.fcalls.max(0) as usize;
    let step = arinsal_external::erts_term_to_binary_int(
        &mut process.heap,
        storage.context_mut(),
        reds.saturating_mul(TERM_TO_BINARY_LOOP_FACTOR),
    );
    match step {
        TtbStep::Failed(error, work) => {
            storage.cleanup();
            charge(process, work / TERM_TO_BINARY_LOOP_FACTOR);
            bif_term_error(c_p, encode_error(error))
        }
        TtbStep::Done(value, bump) => {
            storage.cleanup();
            charge(process, bump);
            crate::native_hooks::raw(value)
        }
        TtbStep::Yield => {
            let Some(mref) = export_ttb_context(process, storage.take()) else {
                return bif_system_limit(c_p);
            };
            let bix = Term::small(TTB_BIF_INDEXES[0] as i64).expect("bif index fits a small");
            process.heap.abi.fcalls = 0;
            match TermBuilder::new(&mut process.heap).tuple(&[
                term,
                Term::atom(atoms::UNDEFINED),
                mref,
                bix,
            ]) {
                Ok(state) => bif_ret(
                    c_p,
                    i,
                    Err(bif_trap(term_to_binary_trap_export(), vec![state])),
                ),
                Err(_) => bif_system_limit(c_p),
            }
        }
    }
}

/// `erlang:term_to_binary/2`.
// Port of erts/emulator/beam/external.c (term_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn term_to_binary_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [term, opts] = crate::bif_table::bif_args::<2>(reg);
    let mut uninit = std::mem::MaybeUninit::uninit();
    let storage = match TtbContextStorage::initialize(
        &mut uninit,
        term,
        Some(opts),
        false,
        local_node_source,
    ) {
        Ok(storage) => storage,
        Err(error) => return bif_term_error(c_p, encode_error(error)),
    };
    let reds = process.heap.abi.fcalls.max(0) as usize;
    let step = arinsal_external::erts_term_to_binary_int(
        &mut process.heap,
        storage.context_mut(),
        reds.saturating_mul(TERM_TO_BINARY_LOOP_FACTOR),
    );
    match step {
        TtbStep::Failed(error, work) => {
            storage.cleanup();
            charge(process, work / TERM_TO_BINARY_LOOP_FACTOR);
            bif_term_error(c_p, encode_error(error))
        }
        TtbStep::Done(value, bump) => {
            storage.cleanup();
            charge(process, bump);
            crate::native_hooks::raw(value)
        }
        TtbStep::Yield => {
            let Some(mref) = export_ttb_context(process, storage.take()) else {
                return bif_system_limit(c_p);
            };
            let bix = Term::small(TTB_BIF_INDEXES[1] as i64).expect("bif index fits a small");
            process.heap.abi.fcalls = 0;
            match TermBuilder::new(&mut process.heap).tuple(&[term, opts, mref, bix]) {
                Ok(state) => bif_ret(
                    c_p,
                    i,
                    Err(bif_trap(term_to_binary_trap_export(), vec![state])),
                ),
                Err(_) => bif_system_limit(c_p),
            }
        }
    }
}

/// `erlang:term_to_iovec/1`.
// Port of erts/emulator/beam/external.c (term_to_iovec_1), OTP-29.1.1.
pub(crate) extern "C" fn term_to_iovec_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [term] = crate::bif_table::bif_args::<1>(reg);
    let mut uninit = std::mem::MaybeUninit::uninit();
    let storage =
        match TtbContextStorage::initialize(&mut uninit, term, None, true, local_node_source) {
            Ok(storage) => storage,
            Err(error) => return bif_term_error(c_p, encode_error(error)),
        };
    let reds = process.heap.abi.fcalls.max(0) as usize;
    let step = arinsal_external::erts_term_to_binary_int(
        &mut process.heap,
        storage.context_mut(),
        reds.saturating_mul(TERM_TO_BINARY_LOOP_FACTOR),
    );
    match step {
        TtbStep::Failed(error, work) => {
            storage.cleanup();
            charge(process, work / TERM_TO_BINARY_LOOP_FACTOR);
            bif_term_error(c_p, encode_error(error))
        }
        TtbStep::Done(value, bump) => {
            storage.cleanup();
            charge(process, bump);
            crate::native_hooks::raw(value)
        }
        TtbStep::Yield => {
            let Some(mref) = export_ttb_context(process, storage.take()) else {
                return bif_system_limit(c_p);
            };
            let bix = Term::small(TTB_BIF_INDEXES[2] as i64).expect("bif index fits a small");
            process.heap.abi.fcalls = 0;
            match TermBuilder::new(&mut process.heap).tuple(&[
                term,
                Term::atom(atoms::UNDEFINED),
                mref,
                bix,
            ]) {
                Ok(state) => bif_ret(
                    c_p,
                    i,
                    Err(bif_trap(term_to_binary_trap_export(), vec![state])),
                ),
                Err(_) => bif_system_limit(c_p),
            }
        }
    }
}

/// `erlang:term_to_iovec/2`.
// Port of erts/emulator/beam/external.c (term_to_iovec_2), OTP-29.1.1.
pub(crate) extern "C" fn term_to_iovec_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [term, opts] = crate::bif_table::bif_args::<2>(reg);
    let mut uninit = std::mem::MaybeUninit::uninit();
    let storage =
        match TtbContextStorage::initialize(&mut uninit, term, Some(opts), true, local_node_source)
        {
            Ok(storage) => storage,
            Err(error) => return bif_term_error(c_p, encode_error(error)),
        };
    let reds = process.heap.abi.fcalls.max(0) as usize;
    let step = arinsal_external::erts_term_to_binary_int(
        &mut process.heap,
        storage.context_mut(),
        reds.saturating_mul(TERM_TO_BINARY_LOOP_FACTOR),
    );
    match step {
        TtbStep::Failed(error, work) => {
            storage.cleanup();
            charge(process, work / TERM_TO_BINARY_LOOP_FACTOR);
            bif_term_error(c_p, encode_error(error))
        }
        TtbStep::Done(value, bump) => {
            storage.cleanup();
            charge(process, bump);
            crate::native_hooks::raw(value)
        }
        TtbStep::Yield => {
            let Some(mref) = export_ttb_context(process, storage.take()) else {
                return bif_system_limit(c_p);
            };
            let bix = Term::small(TTB_BIF_INDEXES[3] as i64).expect("bif index fits a small");
            process.heap.abi.fcalls = 0;
            match TermBuilder::new(&mut process.heap).tuple(&[term, opts, mref, bix]) {
                Ok(state) => bif_ret(
                    c_p,
                    i,
                    Err(bif_trap(term_to_binary_trap_export(), vec![state])),
                ),
                Err(_) => bif_system_limit(c_p),
            }
        }
    }
}

fn export_ttb_context(process: &mut Process, context: TtbContext) -> Option<Term> {
    let holder = TtbHolder::new(context);
    let state = MagicBin::with_erts_payload_size_and_refn(
        holder,
        ERTS_TTB_CONTEXT_SIZE,
        arinsal_sched::unique::next_ref_words(),
    );
    let mref = TermBuilder::new(&mut process.heap).magic_ref(state).ok()?;
    process.set_gc_enabled(false);
    Some(mref)
}

/// `erts_internal:term_to_binary_trap/1`.
// Port of erts/emulator/beam/external.c (term_to_binary_trap_1), OTP-29.1.1.
pub(crate) extern "C" fn term_to_binary_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [state] = crate::bif_table::bif_args::<1>(reg);
    let term = arinsal_term::erl_term::tuple_element(state, 0).expect("TTB trap term");
    let opts = arinsal_term::erl_term::tuple_element(state, 1).expect("TTB trap options");
    let mref = arinsal_term::erl_term::tuple_element(state, 2).expect("TTB trap magic ref");
    let bif_ix = arinsal_term::erl_term::tuple_element(state, 3)
        .and_then(Term::as_small)
        .and_then(|ix| usize::try_from(ix).ok())
        .expect("TTB trap BIF index");
    let bif_slot = TTB_BIF_INDEXES
        .iter()
        .position(|&index| index == bif_ix)
        .expect("TTB trap BIF is one of term_to_binary or term_to_iovec");
    let arity = TTB_ARITIES[bif_slot];
    let trap_export = crate::bif_table::trap_export(bif_ix);
    let args = [term, opts];
    let reds = process.heap.abi.fcalls.max(0) as usize;
    let chunk = reds.saturating_mul(TERM_TO_BINARY_LOOP_FACTOR);
    let result = mref.with_magic_payload_mut::<TtbHolder, _>(|holder| {
        let step =
            arinsal_external::erts_term_to_binary_int(&mut process.heap, &mut holder.0, chunk);
        match step {
            TtbStep::Failed(error, work) => {
                charge(process, work / TERM_TO_BINARY_LOOP_FACTOR);
                if gc_enable(process) || process.heap.bin_vheap_gc_due() {
                    crate::bif_traps::vbump_all_reds(process);
                }
                let freason = match encode_error(error) {
                    TermError::SystemLimit => arinsal_term::exc::EXC_SYSTEM_LIMIT,
                    _ => arinsal_term::exc::EXC_BADARG,
                };
                crate::natives::bif::bif_error_trapped(
                    process,
                    reg,
                    trap_export,
                    &args[..arity],
                    freason,
                )
            }
            TtbStep::Done(value, bump) => {
                charge(process, bump);
                if gc_enable(process) || process.heap.bin_vheap_gc_due() {
                    crate::bif_traps::vbump_all_reds(process);
                    let undefined = Term::atom(atoms::UNDEFINED);
                    let trap = bif_trap(
                        crate::natives::sys::bif_return_trap_export(),
                        vec![value, undefined],
                    );
                    bif_ret(c_p, i, Err(trap))
                } else {
                    crate::native_hooks::raw(value)
                }
            }
            TtbStep::Yield => {
                let bix = Term::small(bif_ix as i64).expect("bif index fits a small");
                let tuple = TermBuilder::new(&mut process.heap).tuple(&[term, opts, mref, bix]);
                process.heap.abi.fcalls = 0;
                match tuple {
                    Ok(state) => bif_ret(
                        c_p,
                        i,
                        Err(bif_trap(term_to_binary_trap_export(), vec![state])),
                    ),
                    Err(_) => crate::natives::bif::bif_error_trapped(
                        process,
                        reg,
                        trap_export,
                        &args[..arity],
                        arinsal_term::exc::EXC_SYSTEM_LIMIT,
                    ),
                }
            }
        }
    });
    result.unwrap_or_else(|| bif_badarg(c_p))
}

/// `erts_debug:get_internal_state({term_to_binary, Term, Opts})`: the `term_to_binary/2` engine
/// with its failures reported as `system_limit` and its trap as a plain `BIF_TRAP1`.
// Port of erts/emulator/beam/external.c (erts_debug_term_to_binary), OTP-29.1.1.
pub(crate) fn erts_debug_term_to_binary(
    process: &mut Process,
    term: Term,
    opts: Term,
) -> Result<Term, crate::VmError> {
    let mut uninit = std::mem::MaybeUninit::uninit();
    let storage =
        TtbContextStorage::initialize(&mut uninit, term, Some(opts), false, local_node_source)
            .map_err(|_| badarg())?;
    let reds = process.heap.abi.fcalls.max(0) as usize;
    let chunk = reds.saturating_mul(TERM_TO_BINARY_LOOP_FACTOR);
    match arinsal_external::erts_term_to_binary_int(&mut process.heap, storage.context_mut(), chunk)
    {
        TtbStep::Done(value, bump) => {
            storage.cleanup();
            charge(process, bump);
            Ok(value)
        }
        TtbStep::Failed(_, work) => {
            storage.cleanup();
            charge(process, work / TERM_TO_BINARY_LOOP_FACTOR);
            Err(crate::VmError::Trap(crate::exceptions::Trap::error(
                Term::atom(atoms::SYSTEM_LIMIT),
            )))
        }
        TtbStep::Yield => {
            let Some(mref) = export_ttb_context(process, storage.take()) else {
                return Err(crate::VmError::Trap(crate::exceptions::Trap::error(
                    Term::atom(atoms::SYSTEM_LIMIT),
                )));
            };
            let tuple = TermBuilder::new(&mut process.heap)
                .tuple(&[
                    term,
                    opts,
                    mref,
                    Term::small(TTB_BIF_INDEXES[1] as i64).expect("BIF index fits a small"),
                ])
                .map_err(|_| {
                    crate::VmError::Trap(crate::exceptions::Trap::error(Term::atom(
                        atoms::SYSTEM_LIMIT,
                    )))
                })?;
            process.heap.abi.fcalls = 0;
            Err(bif_trap(term_to_binary_trap_export(), vec![tuple]))
        }
    }
}

/// `erlang:external_size/1`.
// Port of erts/emulator/beam/external.c (external_size_1), OTP-29.1.1.
pub(crate) extern "C" fn external_size_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    external_size(c_p, reg, i, 1)
}

/// `erlang:external_size/2`.
// Port of erts/emulator/beam/external.c (external_size_2), OTP-29.1.1.
pub(crate) extern "C" fn external_size_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    external_size(c_p, reg, i, 2)
}

/// `erts_encode_ext_size[_2]` with an unbounded budget, then `make_small` or `uint_to_big`.
// Port of erts/emulator/beam/external.c (external_size_1, external_size_2,
// erts_encode_ext_size_2), OTP-29.1.1.
fn external_size(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64, arity: usize) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let args = crate::bif_table::bif_args::<2>(reg);
    let result = (|| {
        let size = arinsal_external::erts_encode_ext_size(&args[..arity], local_node_source)
            .map_err(encode_error)?;
        let size = u64::try_from(size).map_err(|_| TermError::SystemLimit)?;
        TermBuilder::new(&mut process.heap)
            .int_from_u64(size)
            .map_err(|_| TermError::SystemLimit)
    })();
    match result {
        Ok(value) => crate::native_hooks::raw(value),
        Err(error) => bif_term_error(c_p, error),
    }
}

/// `B2T_BYTES_PER_REDUCTION`.
const B2T_BYTES_PER_REDUCTION: i64 = 128;

/// `B2T_MEMCPY_FACTOR`.
const B2T_MEMCPY_FACTOR: i64 = 8;

/// `sizeof(B2TContext)` on a 64-bit build (its decode union is the largest member): the magic
/// binary's `orig_size`.
// Port of erts/emulator/beam/external.c (B2TContext), OTP-29.1.1.
const ERTS_B2T_CONTEXT_SIZE: usize = 296;

const BINARY_TO_TERM_BIF_1: usize = crate::bif_table::bif_index("erlang", "binary_to_term", 1);
const BINARY_TO_TERM_BIF_2: usize = crate::bif_table::bif_index("erlang", "binary_to_term", 2);

pub(crate) type B2tHolder = TrapContext<Option<Box<B2tContext<'static>>>>;

/// Why `b2t_run` left the loop.
enum B2tExit {
    /// `B2TDone`.
    Done,
    /// `B2TBadArg` / `B2TDecodeFail`, with the error the phase reported.
    Fail(TermError),
    /// `ctx->reds <= 0` before `B2TDone`.
    Yield,
    /// `b2t_export_context` is wanted (`B2TPrepare` of compressed input, `B2TDecodeInit` that
    /// will probably trap).
    Export,
}

/// `erlang:binary_to_term/1`.
// Port of erts/emulator/beam/external.c (binary_to_term_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_term_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    binary_to_term_start(c_p, reg, i, 1)
}

/// `erlang:binary_to_term/2`.
// Port of erts/emulator/beam/external.c (binary_to_term_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_term_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    binary_to_term_start(c_p, reg, i, 2)
}

/// The BADARG of `binary_to_term_N` / `binary_to_term_int` with the reductions done so far
/// (`BUMP_REDS`); `trapped` is `ERTS_BIF_PREP_ERROR_TRAPPED*` after `erts_set_gc_state(p, 1)`.
fn b2t_error(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    process: &mut Process,
    args: &[Term],
    error: TermError,
    consumed: i64,
    trapped_bif: Option<&'static arinsal_term::ExportEntry>,
) -> u64 {
    charge(
        process,
        (consumed / B2T_BYTES_PER_REDUCTION).max(0) as usize,
    );
    // A decoder that cannot read the input is the input's fault.
    let error = match error {
        TermError::Unsupported(_) => TermError::BadArg,
        other => other,
    };
    if let Some(bif) = trapped_bif {
        let freason = match error {
            TermError::SystemLimit => arinsal_term::exc::EXC_SYSTEM_LIMIT,
            _ => arinsal_term::exc::EXC_BADARG,
        };
        return crate::natives::bif::bif_error_trapped(process, reg, bif, args, freason);
    }
    crate::bif_table::set_bif_arg(reg, 0, args[0]);
    if args.len() > 1 {
        crate::bif_table::set_bif_arg(reg, 1, args[1]);
    }
    if args
        .get(1)
        .is_some_and(|options| super::external_dec::decode_options_badopt(Some(*options)))
    {
        return bif_badarg_with_cause(c_p, Term::atom(atoms::BADOPT));
    }
    bif_term_error(c_p, error)
}

/// `binary_to_term_1/2`: the context on the stack, then `binary_to_term_int`.
// Port of erts/emulator/beam/external.c (binary_to_term_1, binary_to_term_2), OTP-29.1.1.
fn binary_to_term_start(c_p: *mut ProcessHeader, reg: *mut u64, i: u64, arity: usize) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let call_args = crate::bif_table::bif_args::<2>(reg);
    let args = &call_args[..arity];
    let bif_number = match arity {
        1 => BINARY_TO_TERM_BIF_1,
        2 => BINARY_TO_TERM_BIF_2,
        _ => unreachable!("binary_to_term has arity one or two"),
    };
    let mut ctx = match B2tContext::new(args, arity, crate::bif_table::trap_export(bif_number)) {
        Ok(ctx) => ctx,
        Err(error) => return b2t_error(c_p, reg, process, args, error, 0, None),
    };
    // `dec_is_this_node`.
    let local_node = arinsal_term::this_node();
    ctx.set_local_node(local_node.0, local_node.1);
    binary_to_term_int(c_p, reg, i, process, ctx)
}

/// `erts_internal:binary_to_term_trap/1`.
// Port of erts/emulator/beam/external.c (binary_to_term_trap_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_term_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    let context = mref
        .with_magic_payload_mut::<B2tHolder, _>(|holder| holder.0.take())
        .flatten();
    let Some(mut ctx) = context else {
        return bif_badarg(c_p);
    };
    b2t_init_reds(process, &mut ctx);
    let exit = b2t_run(process, &mut ctx);
    b2t_exit_exported(c_p, reg, i, process, ctx, exit)
}

/// `initial_reds = ERTS_BIF_REDS_LEFT(p) * B2T_BYTES_PER_REDUCTION`, `ctx->reds = initial_reds`.
fn b2t_init_reds(process: &Process, ctx: &mut B2tContext<'_>) {
    ctx.initial_reds = process.heap.abi.fcalls.max(0) as i64 * B2T_BYTES_PER_REDUCTION;
    ctx.reds = ctx.initial_reds;
}

/// `binary_to_term_int` on the context of the first call (on the stack): the B2T state
/// machine with `ERTS_BIF_REDS_LEFT * 128` bytes of budget; it traps through
/// `erts_internal:binary_to_term_trap/1` when that runs out.
// Port of erts/emulator/beam/external.c (binary_to_term_int), OTP-29.1.1.
#[inline(always)]
fn binary_to_term_int(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    process: &mut Process,
    mut ctx: B2tContext<'_>,
) -> u64 {
    b2t_init_reds(process, &mut ctx);
    let exit = b2t_run(process, &mut ctx);
    if let B2tExit::Done | B2tExit::Fail(_) = exit {
        return b2t_finish(c_p, reg, process, &mut ctx, exit);
    }
    // `b2t_export_context` (`ASSERT(ctx->state < B2TDecode)`): the rest of the call runs on the
    // exported context, which stays at its address in the magic binary.
    let mut exported = match b2t_export_context(process, ctx) {
        Ok(owned) => owned,
        Err((args, error)) => return b2t_error(c_p, reg, process, &args, error, 0, None),
    };
    let exit = match exit {
        B2tExit::Export => b2t_run(process, &mut exported),
        exit => exit,
    };
    b2t_exit_exported(c_p, reg, i, process, exported, exit)
}

/// What `binary_to_term_int` does after its loop on an exported context: the result, the
/// BADARG, or BUMP_ALL_REDS and BIF_TRAP1 with the context in its magic binary.
fn b2t_exit_exported(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    i: u64,
    process: &mut Process,
    mut ctx: Box<B2tContext<'static>>,
    exit: B2tExit,
) -> u64 {
    if let B2tExit::Done | B2tExit::Fail(_) = exit {
        return b2t_finish(c_p, reg, process, &mut ctx, exit);
    }
    let mref = ctx.trap_bin.expect("exported context has a trap_bin");
    let _ = mref.with_magic_payload_mut::<B2tHolder, _>(|holder| {
        holder.0 = Some(ctx);
    });
    process.heap.abi.fcalls = 0;
    let trap = bif_trap(binary_to_term_trap_export(), vec![mref]);
    bif_ret(c_p, i, Err(trap))
}

/// `B2TDone` / `B2TDecodeFail` of `binary_to_term_int`: the result or the BADARG.
fn b2t_finish(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    process: &mut Process,
    ctx: &mut B2tContext<'_>,
    exit: B2tExit,
) -> u64 {
    match exit {
        B2tExit::Fail(error) => {
            ctx.undo_factory(&mut process.heap);
            if ctx.trap_bin.is_some() {
                gc_enable(process);
            }
            let consumed = ctx.initial_reds - ctx.reds;
            let trapped_bif = ctx.trap_bin.map(|_| ctx.bif);
            let (arity, arg) = (ctx.arity, ctx.arg);
            b2t_error(
                c_p,
                reg,
                process,
                &arg[..arity],
                error,
                consumed,
                trapped_bif,
            )
        }
        _ => {
            // erts_set_gc_state(p, 1) when a magic binary disabled it; BUMP_REDS.
            if ctx.trap_bin.is_some() {
                gc_enable(process);
            }
            charge(
                process,
                ((ctx.initial_reds - ctx.reds) / B2T_BYTES_PER_REDUCTION).max(0) as usize,
            );
            crate::native_hooks::raw(ctx.result)
        }
    }
}

/// `b2t_export_context`: the context moves into a new magic binary (owned input, so nothing
/// borrows the caller's argument) and `trap_bin` names it.
// Port of erts/emulator/beam/external.c (b2t_export_context), OTP-29.1.1.
#[allow(clippy::result_large_err)]
fn b2t_export_context(
    process: &mut Process,
    ctx: B2tContext<'_>,
) -> Result<Box<B2tContext<'static>>, ([Term; 2], TermError)> {
    let arg = ctx.arg;
    debug_assert!(ctx.trap_bin.is_none());
    debug_assert!(ctx.state < B2tState::Decode);
    let mut owned = Box::new(ctx.into_owned().map_err(|error| (arg, error))?);
    owned.trap_bin = Some(
        create_holder(process, B2tHolder::new(None), ERTS_B2T_CONTEXT_SIZE)
            .ok_or((arg, TermError::SystemLimit))?,
    );
    Ok(owned)
}

/// The `do { switch (ctx->state) ... } while (ctx->reds > 0 || ctx->state >= B2TDone)` loop.
// Port of erts/emulator/beam/external.c (binary_to_term_int), OTP-29.1.1.
fn b2t_run(process: &mut Process, ctx: &mut B2tContext<'_>) -> B2tExit {
    loop {
        match ctx.state {
            B2tState::Prepare => {
                // binary2term_prepare: compressed input exports the context first.
                ctx.reds -= ctx.prepare_reds_charge() as i64;
                if ctx.is_compressed() {
                    ctx.state = B2tState::UncompressChunk;
                    if ctx.trap_bin.is_none() {
                        return B2tExit::Export;
                    }
                } else {
                    ctx.state = B2tState::SizeInit;
                }
            }
            B2tState::UncompressChunk => match ctx.uncompress_chunk(ctx.reds.max(1) as usize) {
                Ok((done, consumed)) => {
                    ctx.reds -= consumed as i64;
                    if done {
                        ctx.state = B2tState::SizeInit;
                    } else {
                        ctx.reds = 0;
                    }
                }
                Err((error, consumed)) => {
                    ctx.reds -= consumed as i64;
                    return B2tExit::Fail(error);
                }
            },
            B2tState::SizeInit | B2tState::Size => {
                ctx.state = B2tState::Size;
                let before = ctx.reds;
                let sized = ctx.decoded_size();
                match sized {
                    Ok(Some(words)) => {
                        ctx.set_heap_words(words);
                        ctx.state = B2tState::DecodeInit;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        // The reductions of a failed `decoded_size` stay in `ctx->reds`.
                        ctx.reds = before;
                        return B2tExit::Fail(error);
                    }
                }
            }
            B2tState::DecodeInit => {
                if ctx.trap_bin.is_none() {
                    if ctx.extsize() as i64 > ctx.reds {
                        // dec_term will maybe trap: the magic binary is allocated before the
                        // factory so the result term can be trimmed with HRelease.
                        return B2tExit::Export;
                    }
                    // We will probably not trap: artificially increase the available
                    // reductions (GH-11404).
                    let consumed = ctx.initial_reds - ctx.reds;
                    ctx.reds = i32::MAX as i64 / B2T_MEMCPY_FACTOR;
                    ctx.initial_reds = ctx.reds + consumed;
                }
                if let Err(error) = ctx.decode_init(&mut process.heap) {
                    return B2tExit::Fail(error);
                }
            }
            B2tState::Decode
            | B2tState::DecodeList
            | B2tState::DecodeTuple
            | B2tState::DecodeString
            | B2tState::DecodeBinary => match ctx.decode(&mut process.heap) {
                Ok(Some(value)) => ctx.result = value,
                Ok(None) => {}
                Err(error) => return B2tExit::Fail(error),
            },
            B2tState::Done => return B2tExit::Done,
        }
        if !(ctx.reds > 0 || ctx.state >= B2tState::Done) {
            return B2tExit::Yield;
        }
    }
}

/// `ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES`.
// Port of erts/emulator/beam/external.h, OTP-29.1.1.
const ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES: usize = 255;

/// `erts_debug:dist_ext_to_term/2`.
// Port of erts/emulator/beam/external.c (erts_debug_dist_ext_to_term_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_dist_ext_to_term_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [cache, bitstring] = crate::bif_table::bif_args::<2>(reg);
    let Some(arity) = arinsal_term::erl_term::tuple_arity(cache) else {
        return bif_badarg(c_p);
    };
    if arity > ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES {
        return bif_badarg(c_p);
    }
    let mut attab = Vec::with_capacity(arity);
    for index in 0..arity {
        let Some(entry) = arinsal_term::erl_term::tuple_element(cache, index) else {
            return bif_badarg(c_p);
        };
        let Some(atom) = entry.as_atom() else {
            return bif_badarg(c_p);
        };
        attab.push(atom);
    }
    let Ok(view) = BinRef::try_from(bitstring) else {
        return bif_badarg(c_p);
    };
    let Some(bytes) = view.bytes() else {
        return bif_badarg(c_p);
    };
    if bytes.is_empty() {
        return bif_badarg(c_p);
    }
    let mut ede = ErtsDistExternal {
        data: ErtsDistExternalData {
            extp: 0,
            ext_endp: bytes.len(),
            binp: bytes.into(),
        },
        flags: ERTS_DIST_EXT_ATOM_TRANS_TAB,
        connection_id: 0,
        heap_size: -1,
        dep: atoms::NONAME,
        attab: attab.into_boxed_slice(),
        size_state: B2tSizeState::default(),
    };
    let hsz = erts_decode_dist_ext_size(None, &mut ede, true);
    if hsz < 0 {
        return bif_badarg(c_p);
    }
    let Ok(mut factory) = HeapReservation::new(&mut process.heap, hsz as usize) else {
        return bif_system_limit(c_p);
    };
    match erts_decode_dist_ext(None, &mut factory, &mut ede, true) {
        Some(result) => crate::native_hooks::raw(result),
        None => bif_badarg(c_p),
    }
}

arinsal_term::magic_payload!(
    TtbHolder => ttb_context_destructor,
    B2tHolder => b2t_context_destructor,
);
