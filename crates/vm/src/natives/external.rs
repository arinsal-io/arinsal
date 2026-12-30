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

use crate::bif_traps::TrapContext;
use crate::natives::bif::{
    bif_badarg, bif_badarg_with_cause, bif_system_limit, bif_trap_export, bump_reds,
};
use crate::natives::erl_iolist::gc_enable;
use crate::natives::external_dec::{B2tContext, B2tState};
use arinsal_beamasm::ProcessHeader;
use arinsal_erts_process::unique::erts_is_ordinary_ref_numbers;
use arinsal_external::external_dist::{erts_decode_dist_ext, erts_decode_dist_ext_size};
use arinsal_external::{
    EncodeError, TERM_TO_BINARY_LOOP_FACTOR, TtbContext, TtbContextStorage, TtbStep,
};
use arinsal_term::dist_ext::{
    ERTS_DIST_EXT_ATOM_TRANS_TAB, ErtsDistExternal, ErtsDistExternalData,
};
use arinsal_term::raw::BinRef;
use arinsal_term::{
    ErtsCodePtr, HeapFactory, HeapReservation, MagicBin, Term, TermBuilder, TermError, atoms,
};

static TERM_TO_BINARY_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();
static BINARY_TO_TERM_TRAP_EXPORT: crate::export::ExportStatic = crate::export::ExportStatic::new();

/// Initialize `term_to_binary_trap_export` and `binary_to_term_trap_export`.
// Port of erts/emulator/beam/external.c:124-133 (`erts_init_external`), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &TERM_TO_BINARY_TRAP_EXPORT,
        "erts_internal",
        "term_to_binary_trap",
        1,
        crate::bif_table::bif!(term_to_binary_trap_1),
    );
    crate::natives::bif::erts_init_trap_export(
        &BINARY_TO_TERM_TRAP_EXPORT,
        "erts_internal",
        "binary_to_term_trap",
        1,
        crate::bif_table::bif!(binary_to_term_trap_1),
    );
}

fn term_to_binary_trap_export() -> &'static arinsal_term::ExportEntry {
    TERM_TO_BINARY_TRAP_EXPORT.get()
}

fn binary_to_term_trap_export() -> &'static arinsal_term::ExportEntry {
    BINARY_TO_TERM_TRAP_EXPORT.get()
}

/// The BIF error of a failure of either layer.
fn encode_error(error: EncodeError) -> TermError {
    match error {
        EncodeError::BadArg => TermError::BadArg,
        EncodeError::SystemLimit => TermError::SystemLimit,
    }
}

fn bif_term_error(c_p: *mut ProcessHeader, error: TermError) -> Term {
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

/// `erlang:term_to_binary/1`.
// Port of erts/emulator/beam/external.c (term_to_binary_1), OTP-29.1.1.
pub(crate) extern "C" fn term_to_binary_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term] = crate::bif_table::bif_args::<1>(reg);
    let mut uninit = std::mem::MaybeUninit::uninit();
    let storage = match TtbContextStorage::initialize(&mut uninit, None, false) {
        Ok(storage) => storage,
        Err(error) => {
            return bif_term_error(c_p, encode_error(error));
        }
    };
    // `Sint reds = ERTS_BIF_REDS_LEFT(p) * TERM_TO_BINARY_LOOP_FACTOR`.
    let reds = i64::from(p.heap().abi.fcalls.max(0)) * TERM_TO_BINARY_LOOP_FACTOR as i64;
    let step =
        arinsal_external::erts_term_to_binary_int(p.heap_mut(), term, storage.context_mut(), reds);
    match step {
        TtbStep::Failed(error, bump) => {
            storage.cleanup();
            bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
            bif_term_error(c_p, encode_error(error))
        }
        TtbStep::Done(value, bump) => {
            // `context->alive = 0`: the finished context owns nothing.
            debug_assert!(storage.context_mut().is_released());
            bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
            value
        }
        TtbStep::Yield => {
            let state = export_ttb_context(
                p,
                storage.take(),
                term,
                Term::atom(atoms::UNDEFINED),
                TTB_BIF_INDEXES[0],
            );
            bif_trap_export(p, term_to_binary_trap_export(), &[state])
        }
    }
}

/// `erlang:term_to_binary/2`.
// Port of erts/emulator/beam/external.c (term_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn term_to_binary_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term, opts] = crate::bif_table::bif_args::<2>(reg);
    if p.heap().abi.fcalls > 0
        && let Ok(option) = arinsal_term::raw::Cons::try_from(opts)
        && option.head() == Term::atom(atoms::LOCAL)
        && option.tail() == Term::NIL
        && let Some(numbers) = term.local_ref_numbers()
        && erts_is_ordinary_ref_numbers(&numbers)
    {
        let value = TermBuilder::new(p.heap_mut()).binary(&encode_local_ref(numbers));
        bump_reds(p, 1);
        return value;
    }
    let mut uninit = std::mem::MaybeUninit::uninit();
    let storage = match TtbContextStorage::initialize(&mut uninit, Some(opts), false) {
        Ok(storage) => storage,
        Err(error) => {
            return bif_term_error(c_p, encode_error(error));
        }
    };
    // `Sint reds = ERTS_BIF_REDS_LEFT(p) * TERM_TO_BINARY_LOOP_FACTOR`.
    let reds = i64::from(p.heap().abi.fcalls.max(0)) * TERM_TO_BINARY_LOOP_FACTOR as i64;
    let step =
        arinsal_external::erts_term_to_binary_int(p.heap_mut(), term, storage.context_mut(), reds);
    match step {
        TtbStep::Failed(error, bump) => {
            storage.cleanup();
            bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
            bif_term_error(c_p, encode_error(error))
        }
        TtbStep::Done(value, bump) => {
            // `context->alive = 0`: the finished context owns nothing.
            debug_assert!(storage.context_mut().is_released());
            bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
            value
        }
        TtbStep::Yield => {
            let state = export_ttb_context(p, storage.take(), term, opts, TTB_BIF_INDEXES[1]);
            bif_trap_export(p, term_to_binary_trap_export(), &[state])
        }
    }
}

/// Length of VERSION_MAGIC, LOCAL_EXT and a three-word NEWER_REFERENCE_EXT.
pub(crate) const LOCAL_REF_ETF_LEN: usize = 26;
const LOCAL_REF_ETF_PREFIX: [u8; 8] = [90, 0, 3, 106, 0, 0, 0, 0];

// Fixed-format specialization of external.c:enc_term_int for an ordinary local reference.
fn encode_local_ref(numbers: [u32; 3]) -> [u8; LOCAL_REF_ETF_LEN] {
    let mut bytes = [0; LOCAL_REF_ETF_LEN];
    bytes[..2].copy_from_slice(&[131, 121]);
    bytes[6..14].copy_from_slice(&LOCAL_REF_ETF_PREFIX);
    for (out, number) in bytes[14..].as_chunks_mut::<4>().0.iter_mut().zip(numbers) {
        *out = number.to_be_bytes();
    }
    let hash = arinsal_external::local_term_hash(&bytes[6..]);
    bytes[2..6].copy_from_slice(&hash.to_be_bytes());
    bytes
}

/// Read the ordinary reference form of a caller tag using external.c's LOCAL_EXT validation.
pub(crate) fn decode_local_ref(bytes: &[u8]) -> Option<[u32; 3]> {
    let bytes: &[u8; LOCAL_REF_ETF_LEN] = bytes.try_into().ok()?;
    if bytes[..2] != [131, 121] || bytes[6..14] != LOCAL_REF_ETF_PREFIX {
        return None;
    }
    let numbers = [
        u32::from_be_bytes(bytes[14..18].try_into().unwrap()),
        u32::from_be_bytes(bytes[18..22].try_into().unwrap()),
        u32::from_be_bytes(bytes[22..26].try_into().unwrap()),
    ];
    // The regular decoder handles creator PIDs and saved magic binaries.
    if numbers[0] >= 1 << 18 || !erts_is_ordinary_ref_numbers(&numbers) {
        return None;
    }
    (bytes[2..6] == arinsal_external::local_term_hash(&bytes[6..]).to_be_bytes()).then_some(numbers)
}

/// `erlang:term_to_iovec/1`.
// Port of erts/emulator/beam/external.c (term_to_iovec_1), OTP-29.1.1.
pub(crate) extern "C" fn term_to_iovec_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term] = crate::bif_table::bif_args::<1>(reg);
    let mut uninit = std::mem::MaybeUninit::uninit();
    let storage = match TtbContextStorage::initialize(&mut uninit, None, true) {
        Ok(storage) => storage,
        Err(error) => {
            return bif_term_error(c_p, encode_error(error));
        }
    };
    // `Sint reds = ERTS_BIF_REDS_LEFT(p) * TERM_TO_BINARY_LOOP_FACTOR`.
    let reds = i64::from(p.heap().abi.fcalls.max(0)) * TERM_TO_BINARY_LOOP_FACTOR as i64;
    let step =
        arinsal_external::erts_term_to_binary_int(p.heap_mut(), term, storage.context_mut(), reds);
    match step {
        TtbStep::Failed(error, bump) => {
            storage.cleanup();
            bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
            bif_term_error(c_p, encode_error(error))
        }
        TtbStep::Done(value, bump) => {
            // `context->alive = 0`: the finished context owns nothing.
            debug_assert!(storage.context_mut().is_released());
            bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
            value
        }
        TtbStep::Yield => {
            let state = export_ttb_context(
                p,
                storage.take(),
                term,
                Term::atom(atoms::UNDEFINED),
                TTB_BIF_INDEXES[2],
            );
            bif_trap_export(p, term_to_binary_trap_export(), &[state])
        }
    }
}

/// `erlang:term_to_iovec/2`.
// Port of erts/emulator/beam/external.c (term_to_iovec_2), OTP-29.1.1.
pub(crate) extern "C" fn term_to_iovec_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [term, opts] = crate::bif_table::bif_args::<2>(reg);
    let mut uninit = std::mem::MaybeUninit::uninit();
    let storage = match TtbContextStorage::initialize(&mut uninit, Some(opts), true) {
        Ok(storage) => storage,
        Err(error) => {
            return bif_term_error(c_p, encode_error(error));
        }
    };
    // `Sint reds = ERTS_BIF_REDS_LEFT(p) * TERM_TO_BINARY_LOOP_FACTOR`.
    let reds = i64::from(p.heap().abi.fcalls.max(0)) * TERM_TO_BINARY_LOOP_FACTOR as i64;
    let step =
        arinsal_external::erts_term_to_binary_int(p.heap_mut(), term, storage.context_mut(), reds);
    match step {
        TtbStep::Failed(error, bump) => {
            storage.cleanup();
            bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
            bif_term_error(c_p, encode_error(error))
        }
        TtbStep::Done(value, bump) => {
            // `context->alive = 0`: the finished context owns nothing.
            debug_assert!(storage.context_mut().is_released());
            bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
            value
        }
        TtbStep::Yield => {
            let state = export_ttb_context(p, storage.take(), term, opts, TTB_BIF_INDEXES[3]);
            bif_trap_export(p, term_to_binary_trap_export(), &[state])
        }
    }
}

// Port of erts/emulator/beam/external.c (erts_term_to_binary_int, EXPORT_CONTEXT), OTP-29.1.1.
fn export_ttb_context(
    p: &mut crate::CP<'_>,
    context: TtbContext,
    term: Term,
    opts: Term,
    bif_ix: usize,
) -> Term {
    let holder = TtbHolder::new(context);
    let state = MagicBin::with_erts_payload_size_and_refn(
        holder,
        ERTS_TTB_CONTEXT_SIZE,
        crate::unique::next_ref_words(),
    );
    let result = return_ttb_state(p, state, term, opts, bif_ix);
    p.set_gc_enabled(false);
    result
}

// Port of erts/emulator/beam/external.c (erts_term_to_binary_int, RETURN_STATE), OTP-29.1.1.
fn return_ttb_state(
    p: &mut crate::CP<'_>,
    context: MagicBin,
    term: Term,
    opts: Term,
    bif_ix: usize,
) -> Term {
    let bix = Term::small(bif_ix as i64).expect("BIF index fits a small");
    let result = {
        let mut reservation = HeapReservation::new(p.heap_mut(), 3 + 5);
        let mut builder = TermBuilder::new(&mut reservation);
        let mref = builder.magic_ref(context);
        builder.tuple4(term, opts, mref, bix)
    };
    // Port of erts/emulator/beam/external.c:2484 (RETURN_STATE: BUMP_ALL_REDS), OTP-29.1.1.
    crate::natives::bif::bump_all_reds(p);
    result
}

/// `erts_internal:term_to_binary_trap/1`.
// Port of erts/emulator/beam/external.c (term_to_binary_trap_1), OTP-29.1.1.
pub(crate) extern "C" fn term_to_binary_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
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
    let reds = i64::from(p.heap().abi.fcalls.max(0)) * TERM_TO_BINARY_LOOP_FACTOR as i64;
    let result = mref.with_magic_payload_mut::<TtbHolder, _>(|holder| {
        let step =
            arinsal_external::erts_term_to_binary_int(p.heap_mut(), term, &mut holder.0, reds);
        match step {
            TtbStep::Failed(error, bump) => {
                bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
                if gc_enable(p) || p.heap().bin_vheap_gc_due() {
                    crate::bif_traps::vbump_all_reds(p);
                }
                let freason = match encode_error(error) {
                    TermError::SystemLimit => arinsal_term::exc::EXC_SYSTEM_LIMIT,
                    _ => arinsal_term::exc::EXC_BADARG,
                };
                crate::natives::bif::bif_error_trapped(p, reg, trap_export, &args[..arity], freason)
            }
            TtbStep::Done(value, bump) => {
                bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
                if gc_enable(p) || p.heap().bin_vheap_gc_due() {
                    crate::bif_traps::vbump_all_reds(p);
                    let undefined = Term::atom(atoms::UNDEFINED);
                    bif_trap_export(
                        p,
                        crate::natives::bif::bif_return_trap_export(),
                        &[value, undefined],
                    )
                } else {
                    value
                }
            }
            TtbStep::Yield => {
                let context = mref
                    .magic_owner()
                    .expect("the TTB context has a magic reference");
                let state = return_ttb_state(p, context, term, opts, bif_ix);
                bif_trap_export(p, term_to_binary_trap_export(), &[state])
            }
        }
    });
    result.unwrap_or_else(|| bif_badarg(c_p))
}

/// `erts_debug:get_internal_state({term_to_binary, Term, Opts})`: the `term_to_binary/2` engine
/// with its failures reported as `system_limit` and its trap as a plain `BIF_TRAP1`.
// Port of erts/emulator/beam/external.c (erts_debug_term_to_binary), OTP-29.1.1.
pub(crate) fn erts_debug_term_to_binary(p: &mut crate::CP<'_>, term: Term, opts: Term) -> Term {
    let mut uninit = std::mem::MaybeUninit::uninit();
    let Ok(storage) = TtbContextStorage::initialize(&mut uninit, Some(opts), false) else {
        return crate::natives::bif::erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    let reds = i64::from(p.heap().abi.fcalls.max(0)) * TERM_TO_BINARY_LOOP_FACTOR as i64;
    match arinsal_external::erts_term_to_binary_int(p.heap_mut(), term, storage.context_mut(), reds)
    {
        TtbStep::Done(value, bump) => {
            // `context->alive = 0`: the finished context owns nothing.
            debug_assert!(storage.context_mut().is_released());
            bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
            value
        }
        TtbStep::Failed(_, bump) => {
            storage.cleanup();
            bump_reds(p, i32::try_from(bump).unwrap_or(i32::MAX));
            crate::natives::bif::erts_bif_prep_error(p, arinsal_term::exc::EXC_SYSTEM_LIMIT)
        }
        TtbStep::Yield => {
            let state = export_ttb_context(p, storage.take(), term, opts, TTB_BIF_INDEXES[1]);
            let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
            crate::natives::bif::erts_bif_prep_trap(p, reg, term_to_binary_trap_export(), &[state]);
            Term::NON_VALUE
        }
    }
}

/// `erlang:external_size/1`.
// Port of erts/emulator/beam/external.c (external_size_1), OTP-29.1.1.
pub(crate) extern "C" fn external_size_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let args = crate::bif_table::bif_args::<1>(reg);
    match arinsal_external::erts_encode_ext_size(args[0]) {
        Ok(size) => external_size_ret(c_p, size),
        Err(error) => bif_term_error(c_p, encode_error(error)),
    }
}

/// `erlang:external_size/2`.
// Port of erts/emulator/beam/external.c (external_size_2), OTP-29.1.1.
pub(crate) extern "C" fn external_size_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let args = crate::bif_table::bif_args::<2>(reg);
    let size = arinsal_external::erts_parse_t2b_opts_flags(args[1])
        .and_then(|flags| arinsal_external::erts_encode_ext_size_2(args[0], flags));
    match size {
        Ok(size) => external_size_ret(c_p, size),
        Err(error) => bif_term_error(c_p, encode_error(error)),
    }
}

/// `make_small(size)`, or `uint_to_big` on a `BIG_UINT_HEAP_SIZE` `HAlloc`.
// Port of erts/emulator/beam/external.c (external_size_1: IS_USMALL), OTP-29.1.1.
fn external_size_ret(c_p: *mut ProcessHeader, size: usize) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    TermBuilder::new(p.heap_mut()).int_from_u64(size as u64)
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

type B2tHolder = TrapContext<Option<B2tContext>>;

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
pub(crate) extern "C" fn binary_to_term_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    binary_to_term_start::<1>(c_p, reg, i)
}

/// `erlang:binary_to_term/2`.
// Port of erts/emulator/beam/external.c (binary_to_term_2), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_term_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    binary_to_term_start::<2>(c_p, reg, i)
}

/// The BADARG of `binary_to_term_N` / `binary_to_term_int` with the reductions done so far
/// (`BUMP_REDS`); `trapped` is `ERTS_BIF_PREP_ERROR_TRAPPED*` after `erts_set_gc_state(p, 1)`.
fn b2t_error(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    p: &mut crate::CP<'_>,
    args: &[Term],
    error: TermError,
    consumed: i64,
    trapped_bif: Option<&'static arinsal_term::ExportEntry>,
) -> Term {
    bump_reds(
        p,
        (consumed / B2T_BYTES_PER_REDUCTION).clamp(0, i64::from(i32::MAX)) as i32,
    );
    if let Some(bif) = trapped_bif {
        let freason = match error {
            TermError::SystemLimit => arinsal_term::exc::EXC_SYSTEM_LIMIT,
            _ => arinsal_term::exc::EXC_BADARG,
        };
        return crate::natives::bif::bif_error_trapped(p, reg, bif, args, freason);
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
fn binary_to_term_start<const ARITY: usize>(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<ARITY>(reg);
    let bif_number = match ARITY {
        1 => BINARY_TO_TERM_BIF_1,
        2 => BINARY_TO_TERM_BIF_2,
        _ => unreachable!("binary_to_term has arity one or two"),
    };
    let ctx = match B2tContext::new(&args, crate::bif_table::trap_export(bif_number)) {
        Ok(ctx) => ctx,
        Err(error) => return b2t_error(c_p, reg, p, &args, error, 0, None),
    };
    binary_to_term_int(c_p, reg, i, p, ctx)
}

/// `erts_internal:binary_to_term_trap/1`.
// Port of erts/emulator/beam/external.c (binary_to_term_trap_1), OTP-29.1.1.
pub(crate) extern "C" fn binary_to_term_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mref] = crate::bif_table::bif_args::<1>(reg);
    mref.with_magic_payload_mut::<B2tHolder, _>(|holder| {
        let ctx = holder.0.as_mut()?;
        b2t_init_reds(p, ctx);
        let exit = b2t_run_exported(p, ctx);
        Some(b2t_exit_exported(c_p, reg, i, p, holder, exit, false))
    })
    .flatten()
    .unwrap_or_else(|| bif_badarg(c_p))
}

/// `initial_reds = ERTS_BIF_REDS_LEFT(p) * B2T_BYTES_PER_REDUCTION`, `ctx->reds = initial_reds`.
fn b2t_init_reds(p: &crate::CP<'_>, ctx: &mut B2tContext) {
    ctx.initial_reds = p.heap().abi.fcalls.max(0) as i64 * B2T_BYTES_PER_REDUCTION;
    ctx.reds = ctx.initial_reds;
}

/// `binary_to_term_int` on the context of the first call (on the stack): the B2T state
/// machine with `ERTS_BIF_REDS_LEFT * 128` bytes of budget; it traps through
/// `erts_internal:binary_to_term_trap/1` when that runs out.
// Port of erts/emulator/beam/external.c (binary_to_term_int), OTP-29.1.1.
#[inline(always)]
fn binary_to_term_int(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    mut ctx: B2tContext,
) -> Term {
    b2t_init_reds(p, &mut ctx);
    let exit = b2t_run(p, &mut ctx);
    if let B2tExit::Done | B2tExit::Fail(_) = exit {
        return b2t_finish(c_p, reg, p, &ctx, exit, true);
    }
    // `b2t_export_context` (`ASSERT(ctx->state < B2TDecode)`): the rest of the call runs on the
    // exported context, which stays at its address in the magic binary.
    let mref = b2t_export_context(p, ctx);
    mref.with_magic_payload_mut::<B2tHolder, _>(|holder| {
        let ctx = holder.0.as_mut().expect("exported context");
        let exit = if matches!(exit, B2tExit::Export) {
            if ctx.state == B2tState::UncompressChunk {
                ctx.uncompress_init();
            }
            if ctx.reds > 0 {
                b2t_run_exported(p, ctx)
            } else {
                B2tExit::Yield
            }
        } else {
            exit
        };
        b2t_exit_exported(c_p, reg, i, p, holder, exit, true)
    })
    .expect("binary_to_term magic binary")
}

/// What `binary_to_term_int` does after its loop on an exported context: the result, the
/// BADARG, or BUMP_ALL_REDS and BIF_TRAP1 with the context in its magic binary.
fn b2t_exit_exported(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    holder: &mut B2tHolder,
    exit: B2tExit,
    first_call: bool,
) -> Term {
    let ctx = holder.0.as_mut().expect("active binary_to_term context");
    if let B2tExit::Done | B2tExit::Fail(_) = exit {
        let result = b2t_finish(c_p, reg, p, ctx, exit, first_call);
        // b2t_destroy_context: release the decode allocations when the call completes.
        holder.0 = None;
        return result;
    }
    let mref = ctx.trap_bin.expect("exported context has a trap_bin");
    if first_call {
        p.set_gc_enabled(false);
    }
    // Port of erts/emulator/beam/external.c:2138 (binary_to_term_int: BUMP_ALL_REDS), OTP-29.1.1.
    crate::natives::bif::bump_all_reds(p);
    bif_trap_export(p, binary_to_term_trap_export(), &[mref])
}

/// `B2TDone` / `B2TDecodeFail` of `binary_to_term_int`: the result or the BADARG.
fn b2t_finish(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    p: &mut crate::CP<'_>,
    ctx: &B2tContext,
    exit: B2tExit,
    first_call: bool,
) -> Term {
    match exit {
        B2tExit::Fail(error) => {
            if !first_call {
                gc_enable(p);
            }
            let consumed = ctx.initial_reds - ctx.reds;
            let trapped_bif = (!first_call).then_some(ctx.bif);
            let (arity, arg) = (ctx.arity, ctx.arg);
            b2t_error(c_p, reg, p, &arg[..arity], error, consumed, trapped_bif)
        }
        _ => {
            // erts_set_gc_state(p, 1) when a magic binary disabled it; BUMP_REDS.
            if !first_call {
                gc_enable(p);
            }
            bump_reds(
                p,
                ((ctx.initial_reds - ctx.reds) / B2T_BYTES_PER_REDUCTION)
                    .clamp(0, i64::from(i32::MAX)) as i32,
            );
            ctx.result()
        }
    }
}

/// `b2t_export_context`: move the active context into a new magic binary. Its input keeps the
/// same address, held live by the BIF's argument and the GC state over a trap.
// Port of erts/emulator/beam/external.c (b2t_export_context), OTP-29.1.1.
#[inline(never)]
fn b2t_export_context(p: &mut crate::CP<'_>, ctx: B2tContext) -> Term {
    debug_assert!(ctx.trap_bin.is_none());
    debug_assert!(ctx.state < B2tState::Decode);
    let bin = MagicBin::with_erts_payload_size_and_refn(
        B2tHolder::new(Some(ctx)),
        ERTS_B2T_CONTEXT_SIZE,
        crate::unique::next_ref_words(),
    );
    let mref = TermBuilder::new(p.heap_mut()).magic_ref(bin);
    mref.with_magic_payload_mut::<B2tHolder, _>(|holder| {
        holder.0.as_mut().expect("exported context").trap_bin = Some(mref);
    })
    .expect("binary_to_term magic binary");
    mref
}

/// The `do { switch (ctx->state) ... } while (ctx->reds > 0 || ctx->state >= B2TDone)` loop.
///
/// Inside the BIF for a call that ends without a trap, where erts has the loop of all calls;
/// [`b2t_run_exported`] is the loop of a call that goes on from its magic binary.
// Port of erts/emulator/beam/external.c (binary_to_term_int), OTP-29.1.1.
#[inline(always)]
fn b2t_run(p: &mut crate::CP<'_>, ctx: &mut B2tContext) -> B2tExit {
    loop {
        match ctx.state {
            B2tState::Prepare => {
                if let Err(error) = ctx.prepare() {
                    return B2tExit::Fail(error);
                }
                if ctx.state == B2tState::UncompressChunk {
                    return B2tExit::Export;
                }
            }
            B2tState::UncompressChunk => match ctx.uncompress_chunk(ctx.reds as usize) {
                Ok((done, consumed)) => {
                    ctx.reds -= consumed as i64;
                    if done {
                        ctx.state = B2tState::SizeInit;
                    } else {
                        ctx.reds = 0;
                    }
                }
                Err(error) => return B2tExit::Fail(error),
            },
            B2tState::SizeInit | B2tState::Size => {
                if ctx.state == B2tState::SizeInit {
                    ctx.size_init();
                }
                match ctx.decoded_size() {
                    Ok(Some(words)) => {
                        ctx.set_heap_words(words);
                        ctx.state = B2tState::DecodeInit;
                    }
                    Ok(None) => {}
                    Err(error) => return B2tExit::Fail(error),
                }
            }
            B2tState::DecodeInit
            | B2tState::Decode
            | B2tState::DecodeList
            | B2tState::DecodeTuple
            | B2tState::DecodeString
            | B2tState::DecodeBinary => {
                if ctx.state == B2tState::DecodeInit {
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
                    ctx.decode_init(p.heap_mut());
                }
                if let Err(error) = ctx.decode() {
                    return B2tExit::Fail(error);
                }
            }
            B2tState::Done => return B2tExit::Done,
        }
        if !(ctx.reds > 0 || ctx.state >= B2tState::Done) {
            return B2tExit::Yield;
        }
    }
}

/// [`b2t_run`] on an exported context.
#[inline(never)]
fn b2t_run_exported(p: &mut crate::CP<'_>, ctx: &mut B2tContext) -> B2tExit {
    b2t_run(p, ctx)
}

/// `ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES`.
// Port of erts/emulator/beam/external.h, OTP-29.1.1.
const ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES: usize = 255;

/// `erts_debug:dist_ext_to_term/2`.
// Port of erts/emulator/beam/external.c (erts_debug_dist_ext_to_term_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_dist_ext_to_term_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [cache, bitstring] = crate::bif_table::bif_args::<2>(reg);
    let Some(arity) = arinsal_term::erl_term::tuple_arity(cache) else {
        return bif_badarg(c_p);
    };
    if arity > ERTS_MAX_INTERNAL_ATOM_CACHE_ENTRIES {
        return bif_badarg(c_p);
    }
    let mut attab = arinsal_term::dist_ext::ErtsAtomTranslationTable::new();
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
    let mut ede_data = ErtsDistExternalData::new(bytes, None);
    let mut ede = ErtsDistExternal::new(
        None,
        None,
        &mut ede_data,
        ERTS_DIST_EXT_ATOM_TRANS_TAB,
        0,
        attab,
    );
    let hsz = erts_decode_dist_ext_size(&mut ede, true, true);
    if hsz < 0 {
        return bif_badarg(c_p);
    }
    let mut factory = HeapFactory::proc_prealloc_init(p.heap_mut(), hsz as usize);
    let res = erts_decode_dist_ext(&mut factory, &mut ede, true);
    factory.erts_factory_close();
    match res {
        Some(result) => result,
        None => bif_badarg(c_p),
    }
}

arinsal_term::magic_payload!(
    TtbHolder => ttb_context_destructor,
    B2tHolder => b2t_context_destructor,
);
