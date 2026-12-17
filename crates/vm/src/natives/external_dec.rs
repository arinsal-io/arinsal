//! The `B2TContext` of `binary_to_term` and `binary2term_prepare` / `B2TUncompressChunk`; the
//! `dec_term` and `decoded_size` functions live in `external_dec_term.rs` and
//! `external_dec_size.rs`.
//!
//! Port of erts/emulator/beam/external.c (`B2TContext`, `binary2term_prepare`,
//! `B2TUncompressChunk`, `decoded_size`, `dec_term`, `erts_factory_*` as used by
//! `binary_to_term_int`), OTP-29.1.1. Every length is checked against the end of the data by
//! `decoded_size`.

mod raw;

use std::mem::ManuallyDrop;

use arinsal_external::external_dec_size::{B2tSizeState, ValidatedBytes, decoded_size};
pub(crate) use arinsal_external::external_dec_term::B2tState;
use arinsal_external::external_dec_term::{
    B2tDecodeContext, B2tDecodeWalk, DecCtx, DecFlags, WordPtr, erts_decode_ext,
};
use arinsal_term::dist_ext::B2tValidation;
use arinsal_term::{HeapFactory, ProcessHeap, Term, TermBuilder, TermError, atoms};
use flate2::{Decompress, FlushDecompress, Status};
use raw::ExtTermData;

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
        let mut validation = None;
        let words = decoded_size(
            plain.as_ref().map_or(body, ExtTermData::bytes),
            &mut state,
            &mut reds,
            &mut validation,
        )
        .ok()??;
        Some((
            Self {
                body,
                plain,
                validation: validation?,
                words,
            },
            words,
        ))
    }

    /// `erts_reserve_heap(&factory, heap_size)` then `erts_binary2term_create(state, &factory)`.
    // Port of erts/emulator/beam/io.c:6103-6104 (driver_deliver_term) and external.c:1825-1838
    // (binary2term_create), OTP-29.1.1.
    pub(crate) fn create(self, factory: &mut HeapFactory) -> Option<Term> {
        let body = self.plain.as_ref().map_or(self.body, ExtTermData::bytes);
        let validated = ValidatedBytes::of(Some(self.validation), body)?;
        factory.reserve_heap(self.words);
        erts_decode_ext(factory, validated, 0).map(|(term, _)| term)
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
    let (base, offset, bits) =
        arinsal_term::raw::erts_get_bitstring(term).ok_or(TermError::BadArg)?;
    if !bits.is_multiple_of(8) {
        return Err(TermError::BadArg);
    }
    // `erts_get_aligned_binary_bytes_extra`: aligned bytes are used where they lie (heap binary,
    // refc binary or sub binary); only an unaligned sub binary is copied.
    let len = bits / 8;
    if offset.is_multiple_of(8) {
        Ok(DecodeInput::Aligned(raw::AlignedInput::new(
            base.wrapping_add(offset / 8),
            len,
        )))
    } else {
        Ok(DecodeInput::Unaligned(ExtTermData::from_bitstring(
            base, offset, len,
        )))
    }
}

/// The active member of `B2TContext.u`.
///
/// `u` is a C union: entering a state writes only the new member and nothing is released on the
/// way, so no member has drop glue; `b2t_destroy_context` ([`B2tContext`]'s `Drop`) releases the
/// member that `state` selects.
// Port of erts/emulator/beam/external.c (B2TContext.u), OTP-29.1.1.
enum B2tPhase {
    Empty,
    Uncompress(ManuallyDrop<Decompress>),
    Size(B2tSizeState),
    Decode(ManuallyDrop<B2tDecodeContext>),
}

const _: () = assert!(!std::mem::needs_drop::<B2tPhase>());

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
    /// `heap_size`: the words `decoded_size` counted for `B2TDecodeInit`.
    heap_size: usize,
    /// The proof `decoded_size` returned that `dec_term` may read the `b2ts` bytes; it
    /// belongs to the input, outside the `u.sc`/`u.dc` union.
    validation: Option<B2tValidation>,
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
            heap_size: 0,
            validation: None,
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
        self.phase = B2tPhase::Uncompress(ManuallyDrop::new(Decompress::new(true)));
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
        decoded_size(bytes, size, &mut self.reds, &mut self.validation)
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
                // `erl_zlib_inflate_finish(&ctx->u.uc.stream)`.
                if let B2tPhase::Uncompress(inflater) =
                    std::mem::replace(&mut self.phase, B2tPhase::Empty)
                {
                    drop(ManuallyDrop::into_inner(inflater));
                }
                Ok((true, produced))
            }
            _ => Err(TermError::BadArg),
        }
    }

    /// The heap size in words that `B2TDecodeInit` reserves.
    pub fn set_heap_words(&mut self, words: usize) {
        self.heap_size = words;
    }

    /// `B2TDecodeInit` after the export decision: `u.dc.ep`, `res`, `next = &res` and
    /// `erts_factory_proc_prealloc_init(&ctx->u.dc.factory, p, ctx->heap_size)`. The context
    /// must stay at its address until the decode ends (on the stack of a call that will not
    /// trap, or in the trap's magic binary).
    // Port of erts/emulator/beam/external.c (binary_to_term_int, B2TDecodeInit), OTP-29.1.1.
    pub fn decode_init(&mut self, heap: &mut ProcessHeap) {
        debug_assert!(
            matches!(self.phase, B2tPhase::Size(_)),
            "B2TDecodeInit follows the size pass"
        );
        // `ctx->u.dc.*` set once: the factory by `erts_factory_proc_prealloc_init`, `ep`,
        // `res`, `map_array.pstart`; then `next = &res` at the context's final address.
        let factory = HeapFactory::proc_prealloc_init(heap, self.heap_size);
        self.phase = B2tPhase::Decode(ManuallyDrop::new(B2tDecodeContext {
            factory,
            walk: B2tDecodeWalk::default(),
        }));
        let B2tPhase::Decode(dc) = &mut self.phase else {
            unreachable!();
        };
        dc.walk.next = WordPtr::from_ptr((&raw mut dc.walk.res).cast());
        self.state = B2tState::Decode;
    }

    /// `B2TDecode*`: `dec_term(NULL, NULL, NULL, NULL, ctx, 0)`; `ctx->reds` and `ctx->state`
    /// are updated as erts does. At `B2TDone` the `used` tuple is produced on the factory and
    /// the factory is closed (`b2t_destroy_context`).
    // Port of erts/emulator/beam/external.c (binary_to_term_int, B2TDecode..B2TDone), OTP-29.1.1.
    pub fn decode(&mut self) -> Result<(), TermError> {
        let bytes = external_bytes(self.plain.as_ref(), self.input.as_ref());
        let validated =
            ValidatedBytes::of(self.validation, bytes).expect("input accepted by the size pass");
        let B2tPhase::Decode(dc) = &mut self.phase else {
            unreachable!("B2TDecode requires the decode context");
        };
        let B2tDecodeContext { factory, walk } = &mut **dc;
        let mut flags = DecFlags {
            safe: self.safe,
            internal_nc: self.internal_nc,
            attab: None,
            binp: None,
        };
        let result = DecCtx {
            state: &mut self.state,
            reds: &mut self.reds,
            dc: walk,
        }
        .dec_term(factory, validated, &mut flags);
        self.internal_nc = flags.internal_nc;
        let Some(checked) = result? else {
            return Ok(());
        };
        if self.used {
            let used = if self.plain.is_some() {
                self.used_prefix
            } else {
                self.used_prefix + checked
            } as u64;
            let mut builder = TermBuilder::new(&mut *factory);
            let size = builder.int_from_u64(used);
            walk.res = builder.tuple2(walk.res, size);
        }
        factory.erts_factory_close();
        Ok(())
    }

    // Port of erts/emulator/beam/external.c:2120 (binary_to_term_int, B2TDone), OTP-29.1.1.
    pub(super) fn result(&self) -> Term {
        let B2tPhase::Decode(dc) = &self.phase else {
            unreachable!("B2TDone follows decoding");
        };
        dc.walk.res
    }
}

/// `b2t_destroy_context`: release the member of `u` that `state` selects; the input buffers
/// (`aligned_alloc`, `b2ts`) are released by their own fields.
// Port of erts/emulator/beam/external.c (b2t_destroy_context), OTP-29.1.1.
impl Drop for B2tContext {
    fn drop(&mut self) {
        match self.state {
            // `erl_zlib_inflate_finish(&context->u.uc.stream)`; before `uncompress_init` the
            // member is not set yet.
            B2tState::UncompressChunk => {
                if let B2tPhase::Uncompress(inflater) =
                    std::mem::replace(&mut self.phase, B2tPhase::Empty)
                {
                    drop(ManuallyDrop::into_inner(inflater));
                }
            }
            // `u.dc.map_array.pstart` (and the factory's fragments).
            B2tState::Decode
            | B2tState::DecodeList
            | B2tState::DecodeTuple
            | B2tState::DecodeString
            | B2tState::DecodeBinary => {
                if let B2tPhase::Decode(dc) = std::mem::replace(&mut self.phase, B2tPhase::Empty) {
                    drop(ManuallyDrop::into_inner(dc));
                }
            }
            _ => {}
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
