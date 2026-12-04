//! The `B2TContext` of `binary_to_term` and `binary2term_prepare` / `B2TUncompressChunk`; the
//! `dec_term` and `decoded_size` functions live in `external_dec_term.rs` and
//! `external_dec_size.rs`.
//!
//! Port of erts/emulator/beam/external.c (`B2TContext`, `binary2term_prepare`,
//! `B2TUncompressChunk`, `decoded_size`, `dec_term`, `erts_factory_*` as used by
//! `binary_to_term_int`), OTP-29.1.1. Every length is checked against the end of the data by
//! `decoded_size`.

mod raw;

use arinsal_external::external_dec_size::{B2tSizeState, ValidatedBytes, decoded_size};
pub(crate) use arinsal_external::external_dec_term::B2tState;
use arinsal_external::external_dec_term::{
    B2tDecodeContext, DecCtx, DecFlags, dec_term, map_term_build_error,
};
use arinsal_term::dist_ext::B2tValidation;
use arinsal_term::{HeapFactory, ProcessHeap, Term, TermBuilder, TermError, atoms};
use flate2::{Decompress, FlushDecompress, Status};
use raw::ExtTermData;

/// Size a driver reply and retain the validated ETF body for `erts_decode_ext`.
// Port of erts/emulator/beam/external.c:1252 (erts_decode_ext_size), OTP-29.1.1.
pub(crate) fn erts_decode_ext_size(bytes: &[u8]) -> Option<(usize, ValidatedBytes<'_>)> {
    let body = bytes.strip_prefix(&[131])?;
    let mut state = B2tSizeState::default();
    let mut reds = i64::MAX;
    let words = decoded_size(body, &mut state, &mut reds).ok()??;
    Some((words, ValidatedBytes::of(state.validation, body)?))
}

/// Decode a sized driver reply on the supplied heap factory.
// Port of erts/emulator/beam/external.c:1313 (erts_decode_ext), OTP-29.1.1.
pub(crate) fn erts_decode_ext<H: arinsal_term::HeapAlloc + ?Sized>(
    heap: &mut arinsal_term::HeapReservation<'_, H>,
    body: ValidatedBytes<'_>,
) -> Option<Term> {
    let mut result = 0;
    let slot = arinsal_term::raw::HeapSlotPtr::from_ptr(&mut result)?;
    let mut flags = DecFlags {
        safe: false,
        internal_nc: false,
        attab: None,
        binp: None,
    };
    dec_term(heap, body, 0, Some(slot), None, &mut flags).ok()??;
    Some(arinsal_term::raw::term_from_bits(result))
}

/// `ErtsBinary2TermState` for one validated `ERL_DRV_EXT2TERM` operand.
pub(crate) struct ErtsBinary2TermState<'a> {
    body: &'a [u8],
    plain: Option<ExtTermData>,
    validation: B2tValidation,
    words: usize,
}

impl<'a> ErtsBinary2TermState<'a> {
    /// Validate and size the external term, retaining the decompressed bytes when present.
    // Port of erts/emulator/beam/external.c:1743-1857 (erts_binary2term_prepare), OTP-29.1.1.
    pub(crate) fn prepare(bytes: &'a [u8]) -> Option<(Self, usize)> {
        let body = bytes.strip_prefix(&[131])?;
        let plain = if body.len() >= 5 && body[0] == 80 {
            let size = u32::from_be_bytes(body[1..5].try_into().ok()?) as usize;
            let input = &body[5..];
            let (mut output, _) = alloc_uncompressed(input, size).ok()?;
            let mut inflater = Decompress::new(true);
            if output.inflate_chunk(&mut inflater, input, size).ok()? != Status::StreamEnd
                || output.bytes().len() != size
            {
                return None;
            }
            Some(output)
        } else {
            None
        };
        let mut state = B2tSizeState::default();
        let mut reds = i64::MAX;
        let words = decoded_size(
            plain.as_ref().map_or(body, ExtTermData::bytes),
            &mut state,
            &mut reds,
        )
        .ok()??;
        Some((
            Self {
                body,
                plain,
                validation: state.validation?,
                words,
            },
            words,
        ))
    }

    /// Decode directly into the term specification's message factory.
    // Port of erts/emulator/beam/external.c:1825-1838 (binary2term_create), OTP-29.1.1.
    pub(crate) fn create(self, heap: &mut (impl arinsal_term::HeapAlloc + ?Sized)) -> Option<Term> {
        let body = self.plain.as_ref().map_or(self.body, ExtTermData::bytes);
        let validated = ValidatedBytes::of(Some(self.validation), body)?;
        let mut reserved = arinsal_term::HeapReservation::with_extra(heap, self.words, 200);
        erts_decode_ext(&mut reserved, validated)
    }
}

/// `B2T_MAX_DIRECT_UNCOMPRESSED_SIZE`.
// Port of erts/emulator/beam/external.c:1768-1769, OTP-29.1.1.
const B2T_MAX_DIRECT_UNCOMPRESSED_SIZE: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct DecodeOpts {
    safe: bool,
    used: bool,
}

fn decode_options(term: Option<Term>) -> Result<DecodeOpts, TermError> {
    let mut opts = DecodeOpts::default();
    let Some(mut tail) = term else {
        return Ok(opts);
    };
    while tail != Term::NIL {
        let (head, next) = arinsal_term::raw::Cons::try_from(tail)
            .map_err(|_| badopt())?
            .pair();
        tail = next;
        match head.as_atom() {
            Some(atoms::SAFE) => opts.safe = true,
            Some(atoms::USED) => opts.used = true,
            _ => return Err(badopt()),
        }
    }
    Ok(opts)
}

pub(crate) fn decode_options_badopt(term: Option<Term>) -> bool {
    decode_options(term).is_err()
}

fn badopt() -> TermError {
    TermError::BadArg
}

enum DecodeInput {
    Aligned(raw::AlignedInput),
    Unaligned(ExtTermData),
}

impl DecodeInput {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Aligned(input) => input.bytes(),
            Self::Unaligned(bytes) => bytes.bytes(),
        }
    }
}

// Port of erts/emulator/beam/erl_bits.h (erts_get_aligned_binary_bytes_extra), OTP-29.1.1.
fn decode_input(term: Term) -> Result<DecodeInput, TermError> {
    let view = arinsal_term::raw::bif_arg_binary_ref(term).ok_or(TermError::BadArg)?;
    if !view.bit_len().is_multiple_of(8) {
        return Err(TermError::BadArg);
    }
    // `erts_get_aligned_binary_bytes_extra`: aligned bytes are used where they lie (heap binary,
    // refc binary or sub binary); only an unaligned sub binary is copied.
    let len = view.bit_len() / 8;
    if view.start_bit().is_multiple_of(8) {
        let offset = view.start_bit() / 8;
        Ok(DecodeInput::Aligned(raw::AlignedInput::new(
            &view.bytes()[offset..offset + len],
        )))
    } else {
        let mut bytes = ExtTermData::alloc(len);
        arinsal_term::erl_bits::copy_binary_to_buffer(
            bytes.zeroed_bytes_mut(),
            0,
            view.bytes(),
            view.start_bit(),
            view.bit_len(),
        )
        .map_err(|_| TermError::BadArg)?;
        Ok(DecodeInput::Unaligned(bytes))
    }
}

/// The active member of `B2TContext.u`.
// Port of erts/emulator/beam/external.c (B2TContext.u), OTP-29.1.1.
enum B2tPhase {
    Empty,
    Uncompress(Decompress),
    Size(B2tSizeState),
    Decode(B2tDecodeContext, B2tValidation),
}

/// `B2TContext`: the state, the reductions left, `trap_bin` once exported, `bif` and `arg[]` (the
/// original call's number of arguments and arguments, which a failure reports) and `b2ts`,
/// `u.uc`, `u.sc`, `u.dc`: the input and its inflate state, the `decoded_size` state and the
/// `dec_term` state (the `next` chain, the `PSTACK` of maps, the factory).
// Port of erts/emulator/beam/external.c (B2TContext), OTP-29.1.1.
pub(crate) struct B2tContext {
    // B2TContext.
    pub(crate) state: B2tState,
    pub(crate) reds: i64,
    pub(crate) initial_reds: i64,
    pub(crate) result: Term,
    pub(crate) trap_bin: Option<Term>,
    /// `B2TContext.bif`: the original BIF export used by trapped decode failures.
    pub(crate) bif: &'static arinsal_term::ExportEntry,
    pub(crate) arity: usize,
    pub(crate) arg: [Term; 2],
    // b2ts, u.uc and u.dc of B2TContext.
    input: Option<DecodeInput>,
    plain: Option<ExtTermData>,
    extsize: usize,
    phase: B2tPhase,
    internal_nc: bool,
    safe: bool,
    used: bool,
    used_prefix: usize,
    heap_words: Option<usize>,
}

impl B2tContext {
    /// Initialize the BIF's stack context. The phase data is initialized on entry to each phase.
    #[inline(always)]
    pub(crate) fn new(
        args: &[Term],
        bif: &'static arinsal_term::ExportEntry,
    ) -> Result<Self, TermError> {
        let opts = decode_options(args.get(1).copied())?;
        let mut arg = [Term::NIL; 2];
        arg[..args.len()].copy_from_slice(args);
        Ok(Self {
            state: B2tState::Prepare,
            reds: 0,
            initial_reds: 0,
            result: Term::NIL,
            trap_bin: None,
            bif,
            arity: args.len(),
            arg,
            input: None,
            plain: None,
            extsize: 0,
            phase: B2tPhase::Empty,
            internal_nc: false,
            safe: opts.safe,
            used: opts.used,
            used_prefix: 1,
            heap_words: None,
        })
    }

    /// `B2TPrepare`: get aligned input and examine the version and compression header.
    // Port of erts/emulator/beam/external.c:1972-1993 (binary_to_term_int), OTP-29.1.1.
    pub(super) fn prepare(&mut self) -> Result<(), TermError> {
        let input = decode_input(self.arg[0])?;
        let bytes = input.bytes();
        if matches!(input, DecodeInput::Unaligned(_)) {
            self.reds -= (bytes.len() / 8) as i64;
        }
        if bytes.first() != Some(&131) {
            return Err(TermError::BadArg);
        }
        if bytes.len() >= 6 && bytes[1] == 80 {
            let size = u32::from_be_bytes(bytes[2..6].try_into().unwrap()) as usize;
            // Port of erts/emulator/beam/external.c:1770-1779 (binary2term_prepare),
            // OTP-29.1.1. ERTS validates oversized length claims by counting output in
            // 64 KiB chunks before allocating the uncompressed external term.
            let (plain, counted) = alloc_uncompressed(&bytes[6..], size)?;
            if counted {
                self.reds -= size as i64;
            }
            self.plain = Some(plain);
            self.extsize = size;
            self.state = B2tState::UncompressChunk;
        } else {
            self.extsize = bytes.len() - 1;
            self.state = B2tState::SizeInit;
        }
        self.input = Some(input);
        Ok(())
    }

    /// Initialize `u.uc.stream` once the context is at its final address in the magic binary.
    // Port of erts/emulator/beam/external.c:1788-1805 (binary2term_prepare), OTP-29.1.1.
    pub(super) fn uncompress_init(&mut self) {
        self.phase = B2tPhase::Uncompress(Decompress::new(true));
    }

    /// `B2TSizeInit`: `u.sc.ep = NULL` tells the size pass to start at the beginning.
    pub(super) fn size_init(&mut self) {
        self.phase = B2tPhase::Size(B2tSizeState::default());
        self.state = B2tState::Size;
    }

    /// `B2TSize`: one `decoded_size` slice over the external term data.
    pub(crate) fn decoded_size(&mut self) -> Result<Option<usize>, TermError> {
        let bytes = external_bytes(self.plain.as_ref(), self.input.as_ref());
        let B2tPhase::Size(size) = &mut self.phase else {
            unreachable!("B2TSize requires the size context");
        };
        decoded_size(bytes, size, &mut self.reds)
    }

    /// `b2ts.extsize`: the decoded external term data's size in bytes.
    // Port of erts/emulator/beam/external.c (ErtsBinary2TermState.extsize), OTP-29.1.1.
    pub fn extsize(&self) -> usize {
        self.extsize
    }

    /// `B2TUncompressChunk`: inflate at most `budget` bytes; `true` when the stream ended.
    // Port of erts/emulator/beam/external.c (binary_to_term_int, B2TUncompressChunk),
    // OTP-29.1.1.
    pub fn uncompress_chunk(&mut self, budget: usize) -> Result<(bool, usize), TermError> {
        let B2tPhase::Uncompress(inflater) = &mut self.phase else {
            unreachable!("B2TUncompressChunk requires the inflate context");
        };
        let input = self.input.as_ref().expect("prepared input").bytes();
        let plain = self.plain.as_mut().expect("inflate destination");
        let input_start = 6 + inflater.total_in() as usize;
        let output_start = inflater.total_out() as usize;
        let status = plain.inflate_chunk(inflater, &input[input_start..], budget);
        let output_end = inflater.total_out() as usize;
        let produced = output_end - output_start;
        match status {
            Ok(Status::Ok) if output_end < plain.len() => Ok((false, produced)),
            Ok(Status::StreamEnd) if output_end == plain.len() => {
                self.used_prefix = 6 + inflater.total_in() as usize;
                self.phase = B2tPhase::Empty;
                Ok((true, produced))
            }
            _ => Err(TermError::BadArg),
        }
    }

    /// The heap size in words that `B2TDecodeInit` reserves.
    pub fn set_heap_words(&mut self, words: usize) {
        self.heap_words = Some(words);
    }

    /// Undo what the decode built, as `erts_factory_undo` does when `binary_to_term_int`
    /// fails; a no-op before `B2TDecodeInit`.
    // Port of erts/emulator/beam/external.c (dec_term error path), OTP-29.1.1.
    pub fn undo_factory(&mut self, heap: &mut ProcessHeap) {
        if let B2tPhase::Decode(dc, _) = &mut self.phase
            && let Some(mut factory) = dc.factory.take()
        {
            factory.undo(heap);
        }
    }

    /// `B2TDecodeInit` after the export decision: `u.dc.ep`, `res`, `next = &res` and
    /// `erts_factory_proc_prealloc_init(&ctx->u.dc.factory, p, ctx->heap_size)`. The context
    /// must stay at its address until the decode ends (on the stack of a call that will not
    /// trap, or in the trap's magic binary).
    // Port of erts/emulator/beam/external.c (binary_to_term_int, B2TDecodeInit), OTP-29.1.1.
    pub fn decode_init(&mut self, heap: &mut ProcessHeap) {
        let B2tPhase::Size(size) = &self.phase else {
            unreachable!("B2TDecodeInit follows the size pass");
        };
        let validation = size.validation.expect("completed size pass");
        self.phase = B2tPhase::Decode(B2tDecodeContext::default(), validation);
        let B2tPhase::Decode(dc, _) = &mut self.phase else {
            unreachable!();
        };
        dc.next = arinsal_term::raw::HeapSlotPtr::from_ptr(&mut dc.res);
        dc.factory = Some(HeapFactory::proc_prealloc_init(
            heap,
            self.heap_words.expect("completed heap size"),
        ));
        self.state = B2tState::Decode;
    }

    /// `B2TDecode*`: `dec_term(NULL, NULL, NULL, NULL, ctx, 0)`; `ctx->reds` and `ctx->state`
    /// are updated as erts does. At `B2TDone` the `used` tuple is produced on the factory and
    /// the factory is closed (`b2t_destroy_context`).
    // Port of erts/emulator/beam/external.c (binary_to_term_int, B2TDecode..B2TDone), OTP-29.1.1.
    pub fn decode(&mut self, heap: &mut ProcessHeap) -> Result<Option<Term>, TermError> {
        let bytes = external_bytes(self.plain.as_ref(), self.input.as_ref());
        let B2tPhase::Decode(dc, validation) = &mut self.phase else {
            unreachable!("B2TDecode requires the decode context");
        };
        let validated = ValidatedBytes::of(Some(*validation), bytes).ok_or(TermError::BadArg)?;
        let mut factory = dc.factory.take().expect("initialized decode factory");
        let mut fac = factory.open(heap);
        let mut flags = DecFlags {
            safe: self.safe,
            internal_nc: self.internal_nc,
            attab: None,
            binp: None,
        };
        let ep = dc.ep;
        let result = dec_term(
            &mut fac,
            validated,
            ep,
            None,
            Some(DecCtx {
                state: &mut self.state,
                reds: &mut self.reds,
                dc,
            }),
            &mut flags,
        );
        self.internal_nc = flags.internal_nc;
        match result {
            Ok(None) => {
                factory.park(fac);
                dc.factory = Some(factory);
                Ok(None)
            }
            Ok(Some(checked)) => {
                let res = arinsal_term::raw::term_from_bits(dc.res);
                let value = if self.used {
                    let used = if self.plain.is_some() {
                        self.used_prefix
                    } else {
                        self.used_prefix + checked
                    };
                    let mut builder = TermBuilder::new(&mut fac);
                    let size = builder.int_from_u64(used as u64);
                    builder.tuple(&[res, size]).map_err(map_term_build_error)
                } else {
                    Ok(res)
                };
                drop(fac);
                match value {
                    Ok(value) => Ok(Some(value)),
                    Err(error) => {
                        dc.factory = Some(factory);
                        Err(error)
                    }
                }
            }
            Err(error) => {
                drop(fac);
                dc.factory = Some(factory);
                Err(error)
            }
        }
    }
}

// Port of erts/emulator/beam/external.c:1768-1778 (binary2term_prepare), OTP-29.1.1.
fn alloc_uncompressed(input: &[u8], size: usize) -> Result<(ExtTermData, bool), TermError> {
    if size <= B2T_MAX_DIRECT_UNCOMPRESSED_SIZE
        && let Ok(plain) = ExtTermData::try_alloc(size)
    {
        return Ok((plain, false));
    }
    if compressed_uncompressed_size(input)? != size {
        return Err(TermError::BadArg);
    }
    Ok((ExtTermData::alloc(size), true))
}

/// `b2ts.extp`: input after the version byte, or the completed inflate destination.
fn external_bytes<'a>(plain: Option<&'a ExtTermData>, input: Option<&'a DecodeInput>) -> &'a [u8] {
    match plain {
        Some(plain) => plain.bytes(),
        None => &input.expect("prepared input").bytes()[1..],
    }
}

// Port of erts/emulator/beam/external.c:1719-1741 (binary2term_uncomp_size), OTP-29.1.1.
fn compressed_uncompressed_size(input: &[u8]) -> Result<usize, TermError> {
    let mut decompressor = Decompress::new(true);
    let mut output = [0; 64 * 1024];
    loop {
        let consumed = usize::try_from(decompressor.total_in()).map_err(|_| TermError::BadArg)?;
        let before_out = decompressor.total_out();
        let status = decompressor
            .decompress(
                input.get(consumed..).ok_or(TermError::BadArg)?,
                &mut output,
                FlushDecompress::None,
            )
            .map_err(|_| TermError::BadArg)?;
        if status == Status::StreamEnd {
            return usize::try_from(decompressor.total_out()).map_err(|_| TermError::BadArg);
        }
        if decompressor.total_in() == consumed as u64 && decompressor.total_out() == before_out {
            return Err(TermError::BadArg);
        }
    }
}
