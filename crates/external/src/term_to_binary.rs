//! `erts_term_to_binary_int`: the size, encode and compress states of one `term_to_binary` or
//! `term_to_iovec` call, the one-go path for small results, and the I/O vector result.
//!
//! Port of erts/emulator/beam/external.c (erts_term_to_binary_int, erts_term_to_binary_simple,
//! enc_term, erts_encode_ext), OTP-29.1.1.

use arinsal_term::{HeapAlloc, RefcBinary, Term, TermBuilder};
use flate2::{Compress, Compression, FlushCompress, Status};

use crate::dist;
use crate::encode_error::EncodeError;
use crate::encode_pass::enc_term_int;
use crate::encode_size::{encode_size_struct_int, erts_encode_ext_size};
use crate::ext_format::{
    COMPRESSED, ERL_ONHEAP_BINARY_LIMIT, TERM_TO_BINARY_DFLAGS, VERSION_MAGIC,
};
use crate::raw;
use crate::raw::Ep;
use crate::ttb_context::{EncodeCtx, T2bVec, TtbCompressContext, TtbContext, TtbState};

/// `TERM_TO_BINARY_LOOP_FACTOR`: bytes of encoding per reduction.
pub const TERM_TO_BINARY_LOOP_FACTOR: usize = 32;
const TERM_TO_BINARY_COMPRESS_CHUNK: usize = 1 << 18;
const CONTEXT_REDS: usize = 4000;

/// What one pass of `erts_term_to_binary_int` produced.
pub enum TtbStep {
    /// The result and the reductions to bump (`BUMP_REDS`).
    Done(Term, usize),
    /// The context ran out of reductions and must be exported.
    Yield,
    /// `THE_NON_VALUE` (SYSTEM_LIMIT or an encode error), with the reductions to bump.
    Failed(EncodeError, usize),
}

/// The `for (;;) switch (context->state)` loop of `erts_term_to_binary_int`: runs the passes
/// of the context with `chunk` units of work until the result is built or the work runs out.
// Port of erts/emulator/beam/external.c (erts_term_to_binary_int), OTP-29.1.1.
pub fn erts_term_to_binary_int<H: HeapAlloc>(
    heap: &mut H,
    term: Term,
    context: &mut TtbContext,
    reds: i64,
) -> TtbStep {
    // `Sint reds = ERTS_BIF_REDS_LEFT(p) * TERM_TO_BINARY_LOOP_FACTOR; initial_reds = reds;`:
    // one counter that the passes decrement; the caller bumps what they used.
    let initial_reds = reds;
    let mut reds = reds;
    // `BUMP_REDS(p, (initial_reds - reds) / TERM_TO_BINARY_LOOP_FACTOR)`.
    macro_rules! used_reds {
        () => {
            ((initial_reds - reds) / TERM_TO_BINARY_LOOP_FACTOR as i64) as usize
        };
    }
    loop {
        match &mut context.state {
            TtbState::Size => {
                let dflags = context.size.dflags;
                let size = match encode_size_struct_int(
                    Some(&mut context.size),
                    None,
                    term,
                    dflags,
                    reds,
                    1, // VERSION_MAGIC
                ) {
                    Ok(pass) if pass.done => {
                        reds = pass.reds;
                        pass.result
                    }
                    Ok(_) => return TtbStep::Yield,
                    Err(error) => return TtbStep::Failed(error, used_reds!()),
                };
                // The LOCAL_EXT headers of nested fun encodes come on top of the sized result.
                let total = size + context.size.local_headers;
                let level = context.level;
                let vlen = context.size.vlen;
                let fragment_size = context.size.fragment_size;
                let mut fragments = 1;
                if vlen >= 0 {
                    let total_size = total + context.size.extra_size;
                    fragments = (total_size - 1) / fragment_size + 1;
                } else if size <= ERL_ONHEAP_BINARY_LIMIT {
                    // Finish in one go, BUMP_REDS(p, 1).
                    return match erts_term_to_binary_simple(heap, term, total, level, dflags) {
                        Ok(value) => TtbStep::Done(value, 1),
                        Err(error) => TtbStep::Failed(error, used_reds!()),
                    };
                }
                // erts_bin_nrml_alloc(size): the encode pass writes into orig_bytes.
                let mut result_bin = RefcBinary::new_uninit(total);
                // `result_bin->orig_bytes[0] = (byte)VERSION_MAGIC`.
                Ep::from_word(result_bin.orig_bytes() as u64).put_int8(VERSION_MAGIC);
                if vlen >= 0 {
                    let vlen = vlen as usize + 3 * fragments;
                    let sz = dist::erts_ttb_iov_size(true, vlen, fragments);
                    let data = result_bin.orig_bytes() as usize;
                    // `ctx->cptr = &result_bin->orig_bytes[0]`.
                    context.iov = Some(Box::new(T2bVec {
                        block: raw::T2bVecBlock::alloc(sz, vlen),
                        ec: dist::TtbDistEncodeContext::new(0, true, vlen, fragment_size, data),
                    }));
                }
                // Next state immediately, no need to export context.
                context.state = TtbState::Encode(result_bin);
            }
            TtbState::Encode(result_bin) => {
                let bytes = result_bin.orig_bytes();
                let data = bytes as usize..bytes as usize + result_bin.len();
                let bytes = Ep::from_word(bytes as u64);
                let dflags = context.dflags;
                let mut ec = EncodeCtx {
                    ec: &mut context.encode,
                    iov: context.iov.as_deref_mut().map(|vec| dist::DistIovSink {
                        ctx: &mut vec.ec,
                        meta: vec.block.meta(data),
                        base: bytes,
                    }),
                };
                let endp =
                    match enc_term_int(Some(&mut ec), None, term, bytes.add(1), dflags, None, reds)
                    {
                        Ok(pass) if pass.done => {
                            reds = pass.reds;
                            pass.ep
                        }
                        Ok(_) => return TtbStep::Yield,
                        Err(error) => return TtbStep::Failed(error, used_reds!()),
                    };
                let real_size = endp.offset_from(bytes);
                debug_assert!(real_size <= result_bin.len());
                let tmp = result_bin.bytes().as_ptr() as usize;
                result_bin.realloc(real_size);
                let realloc_offset = (result_bin.bytes().as_ptr() as usize).wrapping_sub(tmp);
                let level = context.level;
                let bump = used_reds!();
                if level == 0 || real_size < 6 {
                    // return_normal: `context->s.ec.result_bin = NULL`.
                    let TtbState::Encode(result_bin) =
                        std::mem::replace(&mut context.state, TtbState::Size)
                    else {
                        unreachable!("TTBEncode owns the result binary")
                    };
                    if let Some(vec) = context.iov.take() {
                        // `ctx->iov`.
                        let value = return_normal_iov(heap, *vec, result_bin, realloc_offset);
                        return TtbStep::Done(value, bump);
                    }
                    let bit_len = result_bin.len() * 8;
                    let value = TermBuilder::new(heap).refc_binary(result_bin, bit_len);
                    return TtbStep::Done(value, bump);
                }
                // Continue with compression...
                let TtbState::Encode(source) =
                    std::mem::replace(&mut context.state, TtbState::Size)
                else {
                    unreachable!("TTBEncode owns the result binary")
                };
                let stream = Compress::new(Compression::new(u32::from(level)), true);
                let mut destination = RefcBinary::new_uninit(real_size);
                destination.bytes_mut_unique().expect("private destination")[0] = 131;
                context.state = TtbState::Compress(TtbCompressContext {
                    stream,
                    source,
                    destination,
                });
            }
            TtbState::Compress(compress) => {
                let encode_reds = used_reds!();
                let reds_left = (initial_reds as usize / TERM_TO_BINARY_LOOP_FACTOR)
                    .saturating_sub(encode_reds);
                let max = reds_left * TERM_TO_BINARY_COMPRESS_CHUNK / CONTEXT_REDS;
                let TtbCompressContext {
                    stream,
                    source,
                    destination,
                } = compress;
                let input = &source.bytes()[1..];
                let output = destination.bytes_mut_unique().expect("private destination");
                let input_at = stream.total_in() as usize;
                let output_at = 6 + stream.total_out() as usize;
                let mut count = (output.len() - output_at).min(TERM_TO_BINARY_COMPRESS_CHUNK);
                if max < count {
                    count = max + 1;
                }
                let status = stream.compress(
                    &input[input_at..],
                    &mut output[output_at..output_at + count],
                    FlushCompress::Finish,
                );
                let end = 6 + stream.total_out() as usize;
                let compressed = match status {
                    Ok(Status::StreamEnd) => {
                        output[1] = 80;
                        output[2..6].copy_from_slice(&(input.len() as u32).to_be_bytes());
                        true
                    }
                    Ok(Status::Ok) if end < output.len() => return TtbStep::Yield,
                    _ => false,
                };
                let bump =
                    encode_reds + (end - output_at) * CONTEXT_REDS / TERM_TO_BINARY_COMPRESS_CHUNK;
                let TtbState::Compress(TtbCompressContext {
                    stream,
                    source,
                    mut destination,
                }) = std::mem::replace(&mut context.state, TtbState::Size)
                else {
                    unreachable!("TTBCompress owns both binaries");
                };
                drop(stream);
                context.iov = None;
                let binary = if compressed {
                    destination.realloc(end);
                    drop(source);
                    destination
                } else {
                    drop(destination);
                    source
                };
                let bit_len = binary.len() * 8;
                let value = TermBuilder::new(heap).refc_binary(binary, bit_len);
                return TtbStep::Done(value, bump);
            }
        }
    }
}

/// The `ctx->iov` branch of `return_normal`: a list with one bitstring per used element,
/// the referenced input bitstrings reused or shrunk, the own elements sub bitstrings of one
/// speculative BinRef to `result_bin`, which is linked only when one of them uses it.
// Port of erts/emulator/beam/external.c (erts_term_to_binary_int, return_normal), OTP-29.1.1.
fn return_normal_iov<H: HeapAlloc>(
    heap: &mut H,
    vec: T2bVec,
    result_bin: RefcBinary,
    realloc_offset: usize,
) -> Term {
    let T2bVec { block, ec, .. } = vec;
    let vlen = ec.vlen();
    let fragments = ec.fragments();
    debug_assert!(vlen >= 3 * fragments);
    let orig = result_bin.bytes().as_ptr() as usize;
    let mut builder = TermBuilder::new(heap);
    builder.iovec_list(
        result_bin,
        (2..vlen).rev().filter_map(|ix| {
            let (base, len, term) = block.slot(ix);
            // An empty slot for a header.
            (base != 0).then(|| {
                if term.is_non_value() {
                    arinsal_term::IovecSegment::Own {
                        offset: base.wrapping_add(realloc_offset) - orig,
                        len,
                    }
                } else {
                    arinsal_term::IovecSegment::Term { term, len }
                }
            })
        }),
        vlen - 2 * fragments,
    )
}

/// `erts_term_to_binary_simple`: the whole encoding fits an on-heap binary, so it is encoded
/// in one go into a binary allocated with the sized length and shrunk to the bytes written.
// Port of erts/emulator/beam/external.c (erts_term_to_binary_simple), OTP-29.1.1.
fn erts_term_to_binary_simple<H: HeapAlloc>(
    heap: &mut H,
    term: Term,
    size: usize,
    level: u8,
    dflags: u64,
) -> Result<Term, EncodeError> {
    if level != 0 {
        let mut buf = [0u8; 256];
        let mut tmp;
        let bytes: &mut [u8] = if buf.len() < size {
            tmp = vec![0u8; size];
            &mut tmp
        } else {
            &mut buf
        };
        let base = Ep::new(bytes, 0);
        let endp = enc_term(None, term, base, dflags, None)?;
        let real_size = endp.offset_from(base);
        assert!(
            real_size <= size,
            "erts_term_to_binary_simple: buffer overflow: {} byte(s)",
            real_size - size
        );
        // Don't compress if compression actually increases the size: zlib gets no more out
        // buffer than the uncompressed format minus the 5 bytes of the COMPRESSED tag.
        let dest_len = real_size.saturating_sub(5);
        let (bin, out_bytes) = raw::erts_new_binary_bytes(heap, real_size + 1);
        out_bytes[0] = VERSION_MAGIC;
        let mut compressor = Compress::new(Compression::new(u32::from(level)), true);
        let compressed = out_bytes.get_mut(6..6 + dest_len).is_some_and(|dest| {
            matches!(
                compressor.compress(&bytes[..real_size], dest, FlushCompress::Finish),
                Ok(Status::StreamEnd)
            )
        });
        let final_size = if compressed {
            out_bytes[1] = COMPRESSED;
            out_bytes[2..6].copy_from_slice(&(real_size as u32).to_be_bytes());
            compressor.total_out() as usize + 6
        } else {
            out_bytes[1..=real_size].copy_from_slice(&bytes[..real_size]);
            real_size + 1
        };
        return Ok(raw::shrink_binary_term(bin, final_size));
    }
    let (bin, bytes) = raw::erts_new_binary(heap, size);
    let endp = enc_term(None, term, bytes.put_int8(VERSION_MAGIC), dflags, None)?;
    let real_size = endp.offset_from(bytes);
    assert!(
        real_size <= size,
        "erts_term_to_binary_simple: buffer overflow: {} byte(s)",
        real_size - size
    );
    Ok(raw::shrink_binary_term(bin, real_size))
}

/// `enc_term`: `enc_term_int` without a context, which writes the `LOCAL_EXT` header and its
/// hash over the encoded term in one go.
// Port of erts/emulator/beam/external.c (enc_term), OTP-29.1.1.
#[inline(always)]
fn enc_term(
    acmp: Option<&dist::ErtsAtomCacheMap>,
    obj: Term,
    ep: Ep,
    dflags: u64,
    off_heap: Option<&mut usize>,
) -> Result<Ep, EncodeError> {
    let pass = enc_term_int(None, acmp, obj, ep, dflags, off_heap, i64::MAX)?;
    debug_assert!(pass.done);
    Ok(pass.ep)
}

/// Encode one term with the default `term_to_binary/1` options without running its BIF body.
///
/// Port of erts/emulator/beam/external.c (`erts_encode_ext`, `erts_encode_ext_size`), OTP-29.1.1.
pub fn encode_term_to_binary(term: Term) -> Result<Vec<u8>, EncodeError> {
    let size = erts_encode_ext_size(term)?;
    let mut out = vec![0u8; size];
    let base = Ep::new(&mut out, 0);
    let endp = enc_term(
        None,
        term,
        base.put_int8(VERSION_MAGIC),
        TERM_TO_BINARY_DFLAGS,
        None,
    )?;
    let written = endp.offset_from(base);
    out.truncate(written);
    Ok(out)
}
