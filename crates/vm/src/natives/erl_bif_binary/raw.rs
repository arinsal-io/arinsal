//! Port of erts/emulator/beam/erl_bif_binary.c (BMData, ACTrie, ACNode, create_bmdata,
//! create_acdata, ac_add_one_pattern, ac_compute_failure_functions, and the
//! `ERTS_MAGIC_BIN_DATA` reads of `ctx->pat_bin` and `ctx_bin`), OTP-29.1.1.

use super::short_needle::{self, Search};
use super::{
    ACFindAllState, ACFindFirstState, ALPHABET_SIZE, BF_FLAG_SPLIT_TRIM, BF_FLAG_SPLIT_TRIM_ALL,
    BFReturn, BMFindAllState, BMFindFirstState, BUILD_SUB_BITSTRING_HEAP_NEED,
    BinaryFindAllContext, BinaryFindContext, BinaryFindFirstContext, CopyBinState, bm_data,
    erts_make_integer, is_endianess, nbits, term_to_sint, term_to_uint,
};
use crate::natives::bif::bif_badarg;
use crate::raw::erl_bits::{ERTS_BITSTRING_HEADER_MASK, ERTS_HEAP_BITS_TAG};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free, erts_realloc};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::raw::{
    BitstringRef, copy_binary_to_buffer_raw, erts_build_sub_bitstring, erts_get_bitstring,
    erts_get_bitstring_ref, erts_get_bitstring_ref_from_header, make_boxed, make_pos_bignum_header,
};
use arinsal_term::{
    HeapFactory, HeapReservation, MagicPayload, MagicRef, Term, ZeroCountMagicBin, atoms,
    erts_extracted_bitstring_size,
};
use std::mem::{ManuallyDrop, MaybeUninit, size_of};
use std::ptr::NonNull;

// Port of erts/emulator/beam/erl_bif_binary.c (BinaryFindFirstContext.d), OTP-29.1.1.
#[repr(C)]
pub(super) union BinaryFindFirstData {
    pub(super) ac: ACFindFirstState,
    pub(super) bm: BMFindFirstState,
}

impl BinaryFindFirstData {
    #[inline(always)]
    pub(super) fn ac_mut(&mut self) -> &mut ACFindFirstState {
        // SAFETY: the AC search's callbacks only run after ac_init_find_first_match.
        unsafe { &mut self.ac }
    }

    #[inline(always)]
    pub(super) fn bm_mut(&mut self) -> &mut BMFindFirstState {
        // SAFETY: the BM search's callbacks only run after bm_init_find_first_match.
        unsafe { &mut self.bm }
    }
}

// Port of erts/emulator/beam/erl_bif_binary.c (BinaryFindAllContext.d), OTP-29.1.1.
#[repr(C)]
pub(super) union BinaryFindAllData {
    pub(super) ac: ACFindAllState,
    pub(super) bm: BMFindAllState,
}

impl BinaryFindAllData {
    #[inline(always)]
    pub(super) fn ac_mut(&mut self) -> &mut ACFindAllState {
        // SAFETY: the compiled pattern and the installed AC callbacks select this arm.
        unsafe { &mut self.ac }
    }

    #[inline(always)]
    pub(super) fn bm_mut(&mut self) -> &mut BMFindAllState {
        // SAFETY: the compiled pattern and the installed BM callbacks select this arm.
        unsafe { &mut self.bm }
    }
}

// Port of erts/emulator/beam/erl_bif_binary.c (BinaryFindContext.u), OTP-29.1.1.
#[repr(C)]
pub(super) union BinaryFindData {
    ff: ManuallyDrop<BinaryFindFirstContext>,
    fa: ManuallyDrop<BinaryFindAllContext>,
}

impl BinaryFindContext {
    pub(super) fn init_ff(&mut self, d: BinaryFindFirstData) {
        self.u.write(BinaryFindData {
            ff: ManuallyDrop::new(BinaryFindFirstContext {
                pos: MaybeUninit::uninit(),
                len: MaybeUninit::uninit(),
                d,
            }),
        });
    }

    pub(super) fn init_fa(&mut self, d: BinaryFindAllData) {
        self.u.write(BinaryFindData {
            fa: ManuallyDrop::new(BinaryFindAllContext::new(d)),
        });
    }

    #[inline(always)]
    pub(super) fn ff_mut(&mut self) -> &mut BinaryFindFirstContext {
        // SAFETY: the installed first-match callbacks initialized and select ff.
        unsafe { &mut self.u.assume_init_mut().ff }
    }

    #[inline(always)]
    pub(super) fn fa_mut(&mut self) -> &mut BinaryFindAllContext {
        // SAFETY: the installed find-all callbacks initialized and select fa.
        unsafe { &mut self.u.assume_init_mut().fa }
    }
}

impl BinaryFindFirstContext {
    // Port of erts/emulator/beam/erl_bif_binary.c (do_match_single_result,
    // do_split_single_result), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn position(&self) -> (usize, usize) {
        // SAFETY: the first-match success path sets both output words before result building.
        unsafe { (self.pos.assume_init(), self.len.assume_init()) }
    }
}

// Port of erts/emulator/beam/erl_bif_binary.c (do_match_global_result,
// do_split_global_result), OTP-29.1.1.
#[inline(always)]
pub(super) fn result_factory(factory: &mut MaybeUninit<HeapFactory>) -> &mut HeapFactory {
    // SAFETY: BFResult is entered only after erts_factory_proc_prealloc_init.
    unsafe { factory.assume_init_mut() }
}

// Port of erts/emulator/beam/erl_bif_binary.c (do_match_global_result), OTP-29.1.1.
#[inline(always)]
pub(super) fn match_result_cons(factory: &mut HeapFactory, fad: &FindallData, tail: Term) -> Term {
    let (epos, elen) = fad.terms();
    // SAFETY: the result factory reserved five words per match and the result loop
    // consumes exactly those five words for each successive initialized record.
    unsafe {
        let tuple = factory.take_preallocated(3).tuple2_at(epos, elen);
        factory.take_preallocated(2).cons_at(tuple, tail)
    }
}

// Port of erts/emulator/beam/erl_bif_binary.c (do_split_global_result), OTP-29.1.1.
#[inline(always)]
pub(super) fn split_result_cons(
    factory: &mut HeapFactory,
    source: &BitstringRef,
    offset: usize,
    size: usize,
    list: &mut Term,
) {
    // SAFETY: the non-overlapping matches bound this range in the live subject.
    // The factory reserved BUILD_SUB_BITSTRING_HEAP_NEED + 2 words per part.
    unsafe {
        let hp = factory.hp_mut();
        let extracted =
            erts_build_sub_bitstring(hp, source.br_flags, source.br, source.base, offset, size);
        *list = crate::natives::raw::cons(*hp, extracted, *list);
        *hp = (*hp).add(2);
    }
}

// Port of erts/emulator/beam/erl_bif_binary.c (bf_context_export), OTP-29.1.1.
pub(super) fn bf_context_copy(src: &BinaryFindContext) -> BinaryFindContext {
    // SAFETY: the source is the stack context. Export transfers its search state to the
    // magic binary and every caller continues exclusively through the exported context.
    unsafe { std::ptr::read(src) }
}

/// `FindallData`: the result phase fills the terms after the search has saved the offsets.
#[repr(C)]
pub(super) struct FindallData {
    pub(super) pos: usize,
    pub(super) len: usize,
    epos: MaybeUninit<Term>,
    elen: MaybeUninit<Term>,
}

impl FindallData {
    // Port of erts/emulator/beam/erl_bif_binary.c (do_match_global_result), OTP-29.1.1.
    pub(super) fn set_terms(&mut self, epos: Term, elen: Term) {
        self.epos.write(epos);
        self.elen.write(elen);
    }

    // Port of erts/emulator/beam/erl_bif_binary.c (do_match_global_result), OTP-29.1.1.
    pub(super) fn terms(&self) -> (Term, Term) {
        // SAFETY: do_match_global_result finishes filling every epos/elen before its
        // second pass reads them. Split never reads these fields.
        unsafe { (self.epos.assume_init(), self.elen.assume_init()) }
    }
}

/// `FindallData *out`, owned by the active find-all state even after a trap.
#[repr(transparent)]
#[derive(Clone, Copy)]
pub(super) struct FindallDataPtr(usize);

impl FindallDataPtr {
    pub(super) const NULL: Self = Self(0);

    // Port of erts/emulator/beam/erl_bif_binary.c
    // (ac_find_all_non_overlapping, bm_find_all_non_overlapping), OTP-29.1.1.
    #[inline(never)]
    fn grow(self, allocated: usize) -> (Self, usize) {
        if allocated == 0 {
            let allocated = 10;
            let block = erts_alloc(
                ErtsAlcType::BINARY_FIND,
                allocated * size_of::<FindallData>(),
            );
            (Self(block.as_ptr() as usize), allocated)
        } else {
            let allocated = allocated * 2;
            // SAFETY: the first growth sets the nonzero capacity and the allocator's
            // nonnull result together. Both are saved together when the search traps.
            let ptr = unsafe { NonNull::new_unchecked(self.0 as *mut u8) };
            let block = erts_realloc(
                ErtsAlcType::BINARY_FIND,
                ptr,
                allocated * size_of::<FindallData>(),
            );
            (Self(block.as_ptr() as usize), allocated)
        }
    }

    // Port of erts/emulator/beam/erl_bif_binary.c
    // (ac_find_all_non_overlapping, bm_find_all_non_overlapping), OTP-29.1.1.
    pub(super) fn write(&mut self, m: usize, pos: usize, len: usize) {
        // SAFETY: the search grows out before writing whenever m reaches capacity.
        unsafe {
            (self.0 as *mut FindallData).add(m).write(FindallData {
                pos,
                len,
                epos: MaybeUninit::uninit(),
                elen: MaybeUninit::uninit(),
            });
        }
    }

    // Port of erts/emulator/beam/erl_bif_binary.c (ac_find_all_non_overlapping,
    // do_split_global_result), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn position(&self, index: usize) -> (usize, usize) {
        // SAFETY: the AC search and the split result phase read only recorded matches.
        let data = unsafe { &*(self.0 as *const FindallData).add(index) };
        (data.pos, data.len)
    }

    // Port of erts/emulator/beam/erl_bif_binary.c (do_match_global_result), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn result_entry(&mut self, index: usize) -> &mut FindallData {
        // SAFETY: the result phase owns the array; the forward and backward
        // passes visit only its recorded matches.
        unsafe { &mut *(self.0 as *mut FindallData).wrapping_add(index) }
    }

    // Port of erts/emulator/beam/erl_bif_binary.c (ac_clean_find_all, bm_clean_find_all), OTP-29.1.1.
    pub(super) fn free(self) {
        if let Some(ptr) = NonNull::new(self.0 as *mut u8) {
            erts_free(ErtsAlcType::BINARY_FIND, ptr);
        }
    }
}

/// Write the pieces of the first split into one HAlloc reservation.
// Port of erts/emulator/beam/erl_bif_binary.c:1753-1831 (do_split_single_result), OTP-29.1.1.
pub(super) fn do_split_single_result(
    p: &mut crate::CP<'_>,
    subject: Term,
    ctxp: &mut &mut BinaryFindContext,
) -> Term {
    let ctx = &mut **ctxp;
    let (pos, len) = ctx.ff_mut().position();
    let pos = nbits(pos);
    let end = pos + nbits(len);
    let source = erts_get_bitstring_ref(subject).expect("is_bitstring(subject)");

    if ctx.flags & (BF_FLAG_SPLIT_TRIM | BF_FLAG_SPLIT_TRIM_ALL) != 0 && source.size == end {
        if pos == 0 {
            return Term::NIL;
        }
        let words = erts_extracted_bitstring_size(pos) + 2;
        let mut heap = HeapReservation::new(p.heap_mut(), words);
        let mut hp = heap.cursor();
        // SAFETY: the successful search bounds pos by the subject and HAlloc reserved the
        // extracted piece and its list cell. HAlloc keeps the subject live.
        let first = unsafe {
            erts_build_sub_bitstring(
                &mut hp,
                source.br_flags,
                source.br,
                source.base,
                source.offset,
                pos,
            )
        };
        let ret = crate::natives::raw::cons(hp, first, Term::NIL);
        heap.set_cursor(hp.wrapping_add(2));
        heap.finish();
        return ret;
    }

    let mut heap = HeapReservation::new(p.heap_mut(), (BUILD_SUB_BITSTRING_HEAP_NEED + 2) * 2);
    let mut hp = heap.cursor();
    let first = if ctx.flags & BF_FLAG_SPLIT_TRIM_ALL != 0 && pos == 0 {
        Term::NIL
    } else {
        // SAFETY: the match bounds the first piece by the live subject and HAlloc reserved
        // enough words for both pieces and their cells.
        unsafe {
            erts_build_sub_bitstring(
                &mut hp,
                source.br_flags,
                source.br,
                source.base,
                source.offset,
                pos,
            )
        }
    };
    // SAFETY: the match ends inside the live subject and the reservation has room for this
    // piece after any first piece already written.
    let rest = unsafe {
        erts_build_sub_bitstring(
            &mut hp,
            source.br_flags,
            source.br,
            source.base,
            source.offset + end,
            source.size - end,
        )
    };
    let mut ret = crate::natives::raw::cons(hp, rest, Term::NIL);
    hp = hp.wrapping_add(2);
    if first != Term::NIL {
        ret = crate::natives::raw::cons(hp, first, ret);
        hp = hp.wrapping_add(2);
    }
    heap.set_cursor(hp);
    heap.finish();
    ret
}

/// Extract a byte interval after validating its bounds and direction.
// Port of erts/emulator/beam/erl_bif_binary.c:1954-2012 (erts_binary_part), OTP-29.1.1.
pub(crate) fn erts_binary_part(
    c_p: *mut ProcessHeader,
    binary: Term,
    epos: Term,
    elen: Term,
) -> Term {
    let Some(header) = binary.header() else {
        return bif_badarg(c_p);
    };
    if header & ERTS_BITSTRING_HEADER_MASK != ERTS_HEAP_BITS_TAG {
        return bif_badarg(c_p);
    }
    let Some(mut pos) = term_to_uint(epos) else {
        return bif_badarg(c_p);
    };
    let Some(mut len) = term_to_sint(elen) else {
        return bif_badarg(c_p);
    };
    if len < 0 {
        len = len.wrapping_neg();
        if len < 0 || len as usize > pos {
            return bif_badarg(c_p);
        }
        pos -= len as usize;
    }
    let len = len as usize;
    let end = pos.wrapping_add(len);
    if end < pos || (len > 0 && end == pos) {
        return bif_badarg(c_p);
    }
    // SAFETY: the live argument carries the bitstring header checked before conversion.
    let source = unsafe { erts_get_bitstring_ref_from_header(binary, header) };
    if !source.size.is_multiple_of(8) || source.size / 8 < end {
        return bif_badarg(c_p);
    }

    let offset = source.offset + nbits(pos);
    let size = nbits(len);
    let p = &mut crate::CP::bif_p(c_p);
    let heap = p.heap_mut();
    let mut hp = heap.heap_fragment_with_extra(BUILD_SUB_BITSTRING_HEAP_NEED, 512);
    let hp_end = hp.wrapping_add(BUILD_SUB_BITSTRING_HEAP_NEED);
    let result = crate::raw::erl_bits::erts_build_sub_bitstring(
        &mut hp,
        source.br_flags,
        source.br,
        source.base,
        offset as u64,
        size as u64,
    );
    heap.hrelease(hp_end, hp);
    result
}

/// The unsigned integer in the `size` bytes at `bytes`, 1 to 8 of them.
///
/// Speed deviation from do_decode_unsigned, which shifts in one byte after the other: two loads
/// that overlap in the middle cover every size (docs/runtime/decode-unsigned.md).
///
/// # Safety
/// `size` bytes at `bytes` must be readable.
#[inline(always)]
unsafe fn small_word(bytes: *const u8, size: usize, big: bool) -> u64 {
    debug_assert!((1..=size_of::<u64>()).contains(&size));
    macro_rules! ends {
        ($part:ty) => {{
            let rest = size - size_of::<$part>();
            // SAFETY: both parts lie within the `size` bytes.
            let [first, last] = unsafe {
                [bytes, bytes.add(rest)].map(|part| part.cast::<$part>().read_unaligned())
            };
            if big {
                (u64::from(<$part>::from_be(first)) << (8 * rest))
                    | u64::from(<$part>::from_be(last))
            } else {
                (u64::from(<$part>::from_le(last)) << (8 * rest))
                    | u64::from(<$part>::from_le(first))
            }
        }};
    }
    match size {
        4.. => ends!(u32),
        2.. => ends!(u16),
        _ => ends!(u8),
    }
}

// Port of erts/emulator/beam/erl_bif_binary.c:2649 (do_decode_unsigned), OTP-29.1.1.
#[inline(always)]
pub(super) fn do_decode_unsigned(c_p: *mut ProcessHeader, uns: Term, endianess: Term) -> Term {
    if !is_endianess(endianess) {
        return bif_badarg(c_p);
    }
    let Some((base, offset, size)) = erts_get_bitstring(uns) else {
        return bif_badarg(c_p);
    };
    if !size.is_multiple_of(8) {
        return bif_badarg(c_p);
    }
    let big = endianess == Term::atom(atoms::BIG);
    let mut bytes = base.wrapping_add(offset / 8);
    let bitoffs = offset % 8;
    let mut size = size / 8;

    // SAFETY: the validated bitstring owns size bytes at bytes plus a final partial
    // byte if bitoffs is nonzero. Rolling reads stay in that range after trimming.
    // The HAlloc below reserves the header and every digit written by roll_digits.
    unsafe {
        let unaligned_byte = |p: *const u8| {
            ((u64::from(p.read()) << bitoffs) | (u64::from(p.add(1).read()) >> (8 - bitoffs)))
                & 0xFF
        };
        if bitoffs != 0 {
            if big {
                while size != 0 && unaligned_byte(bytes) == 0 {
                    bytes = bytes.add(1);
                    size -= 1;
                }
            } else {
                while size != 0 && unaligned_byte(bytes.add(size - 1)) == 0 {
                    size -= 1;
                }
            }
        } else if big {
            while size != 0 && bytes.read() == 0 {
                bytes = bytes.add(1);
                size -= 1;
            }
        } else {
            while size != 0 && bytes.add(size - 1).read() == 0 {
                size -= 1;
            }
        }
        if size == 0 {
            return Term::make_small(0);
        }

        const DIGIT_BYTES: usize = size_of::<u64>();
        if size <= DIGIT_BYTES {
            let word = if bitoffs == 0 {
                small_word(bytes, size, big)
            } else {
                let next = |word, i| (word << 8) | unaligned_byte(bytes.add(i));
                if big {
                    (0..size).fold(0, next)
                } else {
                    (0..size).rev().fold(0, next)
                }
            };
            return erts_make_integer(word as usize, c_p);
        }

        let num_parts = size.div_ceil(DIGIT_BYTES);
        let p = &mut crate::CP::bif_p(c_p);
        let (_, bigp) = p.heap_mut().halloc(1 + num_parts).into_words();
        bigp.write(make_pos_bignum_header(num_parts));
        let mut digit = bigp.add(num_parts);
        digit.write(0);

        macro_rules! roll_digits {
            ($i:ident = $first:expr, $step:expr, $finished:expr, $byte:expr) => {{
                let mut remaining = size;
                let mut $i = $first;
                loop {
                    digit.write((digit.read() << 8) | $byte(bytes.offset($i)));
                    $i += $step;
                    if $finished {
                        break;
                    }
                    remaining -= 1;
                    if remaining.is_multiple_of(DIGIT_BYTES) {
                        digit = digit.sub(1);
                        digit.write(0);
                    }
                }
            }};
        }
        let aligned_byte = |p: *const u8| u64::from(p.read());
        match (big, bitoffs != 0) {
            (true, true) => roll_digits!(i = 0, 1, i as usize >= size, unaligned_byte),
            (true, false) => roll_digits!(i = 0, 1, i as usize >= size, aligned_byte),
            (false, true) => roll_digits!(i = size as isize - 1, -1, i < 0, unaligned_byte),
            (false, false) => roll_digits!(i = size as isize - 1, -1, i < 0, aligned_byte),
        }
        make_boxed(bigp)
    }
}

/// Copy the next reduction-bounded interval of a repeated binary.
// Port of erts/emulator/beam/erl_bif_binary.c:2377-2398 (binary_copy_loop), OTP-29.1.1.
#[inline(always)]
pub(super) fn binary_copy_loop(cbs: &mut CopyBinState, trap_offset: usize) {
    while cbs.copied_bits < trap_offset {
        let copy_offset = cbs.copied_bits % cbs.source_size;
        let copy_stride = (trap_offset - cbs.copied_bits).min(cbs.source_size - copy_offset);
        // SAFETY: sizing reserved the destination through trap_offset. Each copy stays within
        // the disjoint live source and the destination has been initialized up to copied_bits.
        unsafe {
            copy_binary_to_buffer_raw(
                cbs.target_bytes as *mut u8,
                cbs.copied_bits,
                cbs.source_bytes,
                cbs.source_offset + copy_offset,
                copy_stride,
            )
        };
        cbs.copied_bits += copy_stride;
    }
    debug_assert_eq!(cbs.copied_bits, trap_offset);
}

/// BMData: the needle and the shift tables follow this header in the magic binary.
#[repr(C)]
pub(super) struct BoyerMoore {
    /// `x`.
    needle: usize,
    /// `len`.
    len: usize,
    /// `badshift`.
    bad_shift: usize,
    /// `goodshift`.
    good_shift: usize,
}

arinsal_term::magic_payload!(BoyerMoore => cleanup_my_data_bm);

impl BoyerMoore {
    #[inline(always)]
    fn needle(&self) -> &[u8] {
        // SAFETY: `create` copied `len` bytes behind the header, where they stay unchanged as
        // long as the pattern lives.
        unsafe { std::slice::from_raw_parts(self.needle as *const u8, self.len) }
    }

    /// Whether the needle is one for `short_needle`.
    #[inline(always)]
    pub(super) fn is_short(&self) -> bool {
        (2..=short_needle::LONGEST).contains(&self.len)
    }

    /// `create_bmdata`: `BM_SIZE_SINGLE()` or `BM_SIZE_MULTI(len)` bytes, the needle copied,
    /// then `compute_badshifts` and `compute_goodshifts` for a needle Boyer-Moore searches for.
    // Port of erts/emulator/beam/erl_bif_binary.c (create_bmdata), OTP-29.1.1.
    pub(super) fn create(x: &[u8]) -> ZeroCountMagicBin {
        let len = x.len();
        let needle_bytes = len.next_multiple_of(8);
        let shifts = if len > 1 { len + ALPHABET_SIZE } else { 0 };
        // `short_needle` does not use the tables; the block has erts' size all the same, which
        // `process_info(Pid, binary)` shows.
        let has_tables = len > short_needle::LONGEST;
        let (bin, head, data) = allocate(
            Self {
                needle: 0,
                len,
                bad_shift: 0,
                good_shift: 0,
            },
            needle_bytes + shifts * size_of::<isize>(),
        );
        // SAFETY: the allocation is still private. The needle and the shift tables are
        // disjoint, aligned ranges in its tail; the header's pointers are set before publish.
        let (needle, tables) = unsafe {
            data.copy_from_nonoverlapping(x.as_ptr(), len);
            (*head).needle = data as usize;
            if has_tables {
                let good = data.add(needle_bytes).cast::<MaybeUninit<isize>>();
                let bad = good.add(len);
                (*head).good_shift = good as usize;
                (*head).bad_shift = bad as usize;
                (
                    std::slice::from_raw_parts(data, len),
                    Some((
                        std::slice::from_raw_parts_mut(good, len),
                        std::slice::from_raw_parts_mut(bad, ALPHABET_SIZE),
                    )),
                )
            } else {
                (std::slice::from_raw_parts(data, len), None)
            }
        };
        if let Some((goodshift, badshift)) = tables {
            compute_badshifts(needle, badshift);
            compute_goodshifts(needle, goodshift);
        }
        bin
    }
}

/// `MC_LOOP_FACTOR`: the bytes `memchr` scans per reduction.
const MC_LOOP_FACTOR: usize = 8;

/// Search for a needle for `short_needle` from `from` on: `memchr` for its last byte, as
/// `bm_find_first_match` and `bm_find_all_non_overlapping` start, then blocks from the first
/// place it finds. A last byte that is rare or missing is found, or not, faster by `memchr`.
#[inline(always)]
fn short_search(
    scope: &[u8],
    from: usize,
    needle: &[u8],
    reds: &mut usize,
    on_match: impl FnMut(usize) -> bool,
) -> Search {
    let needle_last = needle.len() - 1;
    let Some(positions) = scope
        .get(from + needle_last..)
        .filter(|left| !left.is_empty())
    else {
        return Search::Done;
    };
    // Leaves at least one reduction, as erts does.
    let limit = 1 + (*reds - 1) * MC_LOOP_FACTOR;
    let mem_read = positions.len().min(limit);
    // SAFETY: `mem_read` bytes of the live slice `positions`.
    let found = unsafe {
        libc::memchr(
            positions.as_ptr().cast(),
            needle[needle_last].into(),
            mem_read,
        )
    };
    let skipped = if found.is_null() {
        mem_read
    } else {
        found.addr() - positions.as_ptr().addr()
    };
    *reds -= skipped / MC_LOOP_FACTOR;
    if !found.is_null() {
        short_needle::search(scope, from + skipped, needle, reds, on_match)
    } else if skipped == positions.len() {
        Search::Done
    } else {
        Search::Restart(from + skipped)
    }
}

/// The first match of a needle for `short_needle`.
pub(super) fn short_find_first_match(ctx: &mut BinaryFindContext, haystack: &[u8]) -> BFReturn {
    let needle = bm_data(ctx.pat_bin).needle();
    let mut reds = ctx.reds;
    let state = ctx.ff_mut().d.bm_mut();
    let scope = &haystack[..state.len as usize];
    let mut found = 0;
    let end = short_search(scope, state.pos as usize, needle, &mut reds, |at| {
        found = at;
        false
    });
    if let Search::Restart(at) = end {
        state.pos = at as isize;
        return BFReturn::Restart;
    }
    ctx.reds = reds;
    if end == Search::Done {
        return BFReturn::NotFound;
    }
    let ff = ctx.ff_mut();
    ff.pos.write(found);
    ff.len.write(needle.len());
    BFReturn::Ok
}

/// Every match of a needle for `short_needle`.
pub(super) fn short_find_all_non_overlapping(
    ctx: &mut BinaryFindContext,
    haystack: &[u8],
) -> BFReturn {
    let needle = bm_data(ctx.pat_bin).needle();
    let mut reds = ctx.reds;
    let state = ctx.fa_mut().d.bm_mut();
    let scope = &haystack[..state.len as usize];
    let (mut m, mut allocated, mut out) = (state.m, state.allocated, state.out);
    let end = short_search(scope, state.pos as usize, needle, &mut reds, |at| {
        if m >= allocated {
            (out, allocated) = out.grow(allocated);
        }
        out.write(m, at, needle.len());
        m += 1;
        true
    });
    (state.m, state.allocated, state.out) = (m, allocated, out);
    if let Search::Restart(at) = end {
        state.pos = at as isize;
        return BFReturn::Restart;
    }
    ctx.reds = reds;
    if m == 0 {
        BFReturn::NotFound
    } else {
        BFReturn::Ok
    }
}

/// Search for the first Boyer–Moore match inside the validated scope.
// Port of erts/emulator/beam/erl_bif_binary.c (bm_find_first_match), OTP-29.1.1.
pub(super) fn bm_find_first_match(ctx: &mut BinaryFindContext, haystack: &[u8]) -> BFReturn {
    let bmd = bm_data(ctx.pat_bin);
    let mut reds = ctx.reds;
    let ff = ctx.ff_mut();
    let state = ff.d.bm_mut();
    let blen = bmd.len as isize;
    let len = state.len;
    let gs = bmd.good_shift as *const isize;
    let bs = bmd.bad_shift as *const isize;
    let needle = bmd.needle as *const u8;
    let haystack = haystack.as_ptr();
    let mut j = state.pos;
    let needle_last = blen - 1;
    let mut mem_read = len - needle_last - j;

    if mem_read <= 0 {
        return BFReturn::NotFound;
    }

    // Save at least one reduction for the loop below.
    let mem_read_limit = 1usize.wrapping_add(reds.wrapping_sub(1).wrapping_mul(MC_LOOP_FACTOR));
    mem_read = (mem_read as usize).min(mem_read_limit) as isize;

    // SAFETY: the live pattern owns blen > 0 initialized needle bytes. The option parser
    // bounds len by the subject size, and mem_read bounds memchr by len. Each comparison
    // window ends at or before len, and i is within the needle until the match branch.
    // For a one-byte needle a successful memchr is a match. On failure it exhausts
    // either the remaining windows or the reductions, so only longer needles use gs/bs.
    unsafe {
        let pos_pointer = libc::memchr(
            haystack.offset(j + needle_last).cast(),
            needle.offset(needle_last).read().into(),
            mem_read as usize,
        )
        .cast::<u8>();
        if pos_pointer.is_null() {
            reds = reds.wrapping_sub(mem_read as usize / MC_LOOP_FACTOR);
            j += mem_read;
        } else {
            reds = reds.wrapping_sub(
                pos_pointer.offset_from(haystack.offset(j)) as usize / MC_LOOP_FACTOR,
            );
            j = pos_pointer.offset_from(haystack) - needle_last;
        }

        'candidate: loop {
            if j > len - blen {
                ctx.reds = reds;
                return BFReturn::NotFound;
            }
            reds = reds.wrapping_sub(1);
            if reds == 0 {
                state.pos = j;
                return BFReturn::Restart;
            }
            let mut i = needle_last;
            loop {
                let byte = haystack.offset(i + j).read();
                if needle.offset(i).read() != byte {
                    j += gs
                        .offset(i)
                        .read()
                        .max(bs.add(byte as usize).read() - blen + 1 + i);
                    continue 'candidate;
                }
                i -= 1;
                if i < 0 {
                    ff.pos.write(j as usize);
                    ff.len.write(blen as usize);
                    ctx.reds = reds;
                    return BFReturn::Ok;
                }
            }
        }
    }
}

/// Record every non-overlapping Boyer–Moore match inside the validated scope.
// Port of erts/emulator/beam/erl_bif_binary.c (bm_find_all_non_overlapping), OTP-29.1.1.
pub(super) fn bm_find_all_non_overlapping(
    ctx: &mut BinaryFindContext,
    haystack: &[u8],
) -> BFReturn {
    let bmd = bm_data(ctx.pat_bin);
    let mut reds = ctx.reds;
    let state = ctx.fa_mut().d.bm_mut();
    let blen = bmd.len as isize;
    let len = state.len;
    let gs = bmd.good_shift as *const isize;
    let bs = bmd.bad_shift as *const isize;
    let needle = bmd.needle as *const u8;
    let haystack = haystack.as_ptr();
    let mut j = state.pos;
    let mut m = state.m;
    let mut allocated = state.allocated;
    let mut out = state.out;
    let needle_last = blen - 1;

    // SAFETY: memchr uses only the validated scope; the candidate-window check then bounds
    // every haystack read. The live pattern provides blen > 0 initialized needle bytes.
    // If blen is one, memchr either finds the byte or exhausts the scope or reductions
    // before comparing. Therefore only longer needles can mismatch and use the shift tables.
    unsafe {
        'scan: loop {
            // Use memchr at entry and after a match.
            let mut mem_read = len - needle_last - j;
            if mem_read <= 0 {
                break;
            }
            // Save at least one reduction for the candidate comparison.
            let mem_read_limit =
                1usize.wrapping_add(reds.wrapping_sub(1).wrapping_mul(MC_LOOP_FACTOR));
            mem_read = (mem_read as usize).min(mem_read_limit) as isize;
            let pos_pointer = libc::memchr(
                haystack.offset(j + needle_last).cast(),
                needle.offset(needle_last).read().into(),
                mem_read as usize,
            )
            .cast::<u8>();
            if pos_pointer.is_null() {
                reds = reds.wrapping_sub(mem_read as usize / MC_LOOP_FACTOR);
                j += mem_read;
            } else {
                reds = reds.wrapping_sub(
                    pos_pointer.offset_from(haystack.offset(j)) as usize / MC_LOOP_FACTOR,
                );
                j = pos_pointer.offset_from(haystack) - needle_last;
            }

            'candidate: loop {
                if j > len - blen {
                    break 'scan;
                }
                reds = reds.wrapping_sub(1);
                if reds == 0 {
                    state.pos = j;
                    state.m = m;
                    state.allocated = allocated;
                    state.out = out;
                    return BFReturn::Restart;
                }
                let mut i = needle_last;
                loop {
                    let byte = haystack.offset(i + j).read();
                    if needle.offset(i).read() != byte {
                        j += gs
                            .offset(i)
                            .read()
                            .max(bs.add(byte as usize).read() - blen + 1 + i);
                        continue 'candidate;
                    }
                    i -= 1;
                    if i < 0 {
                        break;
                    }
                }
                if m >= allocated {
                    (out, allocated) = out.grow(allocated);
                }
                out.write(m, j as usize, blen as usize);
                m += 1;
                j += blen;
                break;
            }
        }
    }
    state.m = m;
    state.out = out;
    ctx.reds = reds;
    if m == 0 {
        BFReturn::NotFound
    } else {
        BFReturn::Ok
    }
}

// Port of erts/emulator/beam/erl_bif_binary.c (compute_badshifts), OTP-29.1.1.
fn compute_badshifts(x: &[u8], badshift: &mut [MaybeUninit<isize>]) {
    let m = x.len() as isize;
    badshift.fill(MaybeUninit::new(m));
    for (i, &byte) in x[..x.len() - 1].iter().enumerate() {
        badshift[byte as usize].write(m - i as isize - 1);
    }
}

// Port of erts/emulator/beam/erl_bif_binary.c (compute_suffixes), OTP-29.1.1.
fn compute_suffixes(x: &[u8], suffixes: NonNull<isize>) {
    let m = x.len() as isize;
    let x = x.as_ptr();
    let suffixes = suffixes.as_ptr();
    let mut f = 0;
    let mut g = m - 1;
    let mut i = m - 2;
    // SAFETY: compute_goodshifts allocated m slots for the needle of length m > 1.
    // When i > g, f was set by an earlier iteration, so i + m - 1 - f is in
    // (i, m) and its suffix is initialized. The byte comparison uses 0 <= g <= f.
    unsafe {
        suffixes.offset(m - 1).write(m);
        while i >= 0 {
            if i > g && suffixes.offset(i + m - 1 - f).read() < i - g {
                suffixes
                    .offset(i)
                    .write(suffixes.offset(i + m - 1 - f).read());
            } else {
                if i < g {
                    g = i;
                }
                f = i;
                while g >= 0 && x.offset(g).read() == x.offset(g + m - 1 - f).read() {
                    g -= 1;
                }
                suffixes.offset(i).write(f - g);
            }
            i -= 1;
        }
    }
}

// Port of erts/emulator/beam/erl_bif_binary.c (compute_goodshifts), OTP-29.1.1.
fn compute_goodshifts(x: &[u8], goodshift: &mut [MaybeUninit<isize>]) {
    let m = x.len() as isize;
    let block = erts_alloc(ErtsAlcType::TMP, size_of_val(goodshift));
    let suffixes = block.cast::<isize>();
    compute_suffixes(x, suffixes);
    let suffixes = suffixes.as_ptr();
    goodshift.fill(MaybeUninit::new(m));
    let goodshift = goodshift.as_mut_ptr().cast::<isize>();
    let mut j = 0;
    let mut i = m - 1;
    // SAFETY: both tables hold m initialized entries. The first loop reads suffixes
    // only for i >= 0 and never lets j reach m before reading. In the second loop
    // i < m - 1, so suffixes[i] is in 0..m and m - 1 - suffixes[i] is a valid slot.
    unsafe {
        while i >= -1 {
            if i == -1 || suffixes.offset(i).read() == i + 1 {
                while j < m - 1 - i {
                    if goodshift.offset(j).read() == m {
                        goodshift.offset(j).write(m - 1 - i);
                    }
                    j += 1;
                }
            }
            i -= 1;
        }
        for i in 0..m - 1 {
            goodshift
                .offset(m - 1 - suffixes.offset(i).read())
                .write(m - 1 - i);
        }
    }
    erts_free(ErtsAlcType::TMP, block);
}

/// ACTrie: the nodes follow the header in the same magic binary, with edges between them.
#[repr(C)]
pub(super) struct AhoCorasick {
    /// `counter`.
    counter: u32,
    /// `root`.
    root: NodePtr,
}

arinsal_term::magic_payload!(AhoCorasick => cleanup_my_data_ac);

/// ACNode.
#[repr(C)]
struct Node {
    /// `d`.
    depth: u32,
    /// `final`.
    final_pattern: i32,
    /// `h`, null until `ac_compute_failure_functions`.
    failure: NodePtr,
    /// `g`.
    edges: [NodePtr; ALPHABET_SIZE],
}

/// A node of a trie under construction, by its position among the nodes: the edge that leads to
/// it, and its links in the list of its parent's children and in the breadth-first queue.
/// 0 is the root, which is nobody's child, so it ends a list. A trie of 2^32 nodes would
/// take 8 TB.
struct TrieEdge {
    c: u8,
    child: u32,
    sibling: u32,
    queue: u32,
}

impl TrieEdge {
    const NONE: u32 = 0;

    fn to(c: u8) -> Self {
        Self {
            c,
            child: Self::NONE,
            sibling: Self::NONE,
            queue: Self::NONE,
        }
    }
}

// Port of erts/emulator/beam/erl_bif_binary.c:456-459, 541-544 (ACNode initialization),
// OTP-29.1.1.
#[inline(always)]
unsafe fn init_ac_node(node: *mut Node, depth: u32, failure: NodePtr) {
    // SAFETY: the caller reserves one aligned Node in the private magic binary. Each field is
    // written without reading the allocation. The node stays private until all edges are null.
    unsafe {
        (&raw mut (*node).depth).write(depth);
        (&raw mut (*node).final_pattern).write(0);
        (&raw mut (*node).failure).write(failure);
        let edges = (&raw mut (*node).edges).cast::<NodePtr>();
        #[cfg(target_arch = "x86_64")]
        // OTP's x86 build inlines the fixed-size sys_memset as forward quadword stores.
        std::arch::asm!(
            "rep stosq",
            inout("rdi") edges => _,
            inout("rcx") ALPHABET_SIZE => _,
            in("rax") 0usize,
            options(nostack, preserves_flags),
        );
        #[cfg(not(target_arch = "x86_64"))]
        edges.write_bytes(0, ALPHABET_SIZE);
    }
}

const _: () = {
    assert!(size_of::<BoyerMoore>() == 32);
    assert!(size_of::<AhoCorasick>() == 16);
    assert!(size_of::<Node>() == 2064);
};

/// An `ACNode *` into a live compiled pattern; 0 is `NULL`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct NodePtr(usize);

impl NodePtr {
    /// `NULL`.
    pub(super) const NULL: Self = Self(0);

    #[inline(always)]
    fn node(self) -> &'static Node {
        debug_assert!(self != Self::NULL);
        // SAFETY: a non-null node pointer is only read while a search holds the pattern binary
        // live (`ctx->pat_bin`); the compiler alone wrote the nodes, before publishing it.
        unsafe { &*(self.0 as *const Node) }
    }

    /// `q->d`.
    #[inline(always)]
    pub(super) fn depth(self) -> usize {
        self.node().depth as usize
    }

    /// `q->final`.
    #[inline(always)]
    pub(super) fn final_pattern(self) -> i32 {
        self.node().final_pattern
    }

    /// `q->g[c]`.
    #[inline(always)]
    fn edge(self, c: u8) -> Self {
        self.node().edges[c as usize]
    }

    /// `q->h`.
    #[inline(always)]
    pub(super) fn failure(self) -> Self {
        self.node().failure
    }
}

/// Return the leftmost Aho–Corasick match, extending it if a longer pattern starts there.
// Port of erts/emulator/beam/erl_bif_binary.c (ac_find_first_match), OTP-29.1.1.
pub(super) fn ac_find_first_match(ctx: &mut BinaryFindContext, haystack: &[u8]) -> BFReturn {
    let mut reds = ctx.reds;
    let ff = ctx.ff_mut();
    let state = ff.d.ac_mut();
    let mut q = state.q;
    let mut i = state.pos;
    let len = state.len;
    let mut candidate = state.candidate;
    let mut candidate_start = state.candidate_start;
    let haystack = haystack.as_ptr();

    while i < len {
        if reds == 0 {
            state.q = q;
            state.pos = i;
            state.len = len;
            state.candidate = candidate;
            state.candidate_start = candidate_start;
            return BFReturn::Restart;
        }
        reds -= 1;
        // SAFETY: the option parser bounds len by the subject size, including after a trap.
        let c = unsafe { haystack.add(i).read() };
        while q.edge(c) == NodePtr::NULL && q.failure() != q {
            q = q.failure();
        }
        let g = q.edge(c);
        if g != NodePtr::NULL {
            q = g;
        }
        i += 1;
        if candidate != NodePtr::NULL && (i - q.depth()) > candidate_start {
            break;
        }
        if q.final_pattern() != 0 {
            let mut r = q;
            while r.final_pattern() < 0 {
                r = r.failure();
            }
            let rstart = i - r.depth();
            if candidate == NodePtr::NULL
                || rstart < candidate_start
                || (rstart == candidate_start && candidate.depth() < q.depth())
            {
                candidate_start = rstart;
                candidate = r;
            }
        }
    }

    if candidate == NodePtr::NULL {
        ctx.reds = reds;
        return BFReturn::NotFound;
    }
    ff.pos.write(candidate_start);
    ff.len.write(candidate.depth());
    ctx.reds = reds;
    BFReturn::Ok
}

/// Record every non-overlapping Aho–Corasick match inside the validated scope.
// Port of erts/emulator/beam/erl_bif_binary.c (ac_find_all_non_overlapping), OTP-29.1.1.
pub(super) fn ac_find_all_non_overlapping(
    ctx: &mut BinaryFindContext,
    haystack: &[u8],
) -> BFReturn {
    let mut reds = ctx.reds;
    let state = ctx.fa_mut().d.ac_mut();
    let mut q = state.q;
    let mut i = state.pos;
    let len = state.len;
    let mut m = state.m;
    let mut allocated = state.allocated;
    let mut out = state.out;
    let haystack = haystack.as_ptr();

    while i < len {
        reds = reds.wrapping_sub(1);
        if reds == 0 {
            state.q = q;
            state.pos = i;
            state.len = len;
            state.m = m;
            state.allocated = allocated;
            state.out = out;
            return BFReturn::Restart;
        }
        // SAFETY: the option parser bounds len by the subject size, including after a trap.
        let c = unsafe { haystack.add(i).read() };
        while q.edge(c) == NodePtr::NULL && q.failure() != q {
            q = q.failure();
        }
        let g = q.edge(c);
        if g != NodePtr::NULL {
            q = g;
        }
        i += 1;
        let mut final_pattern = q.final_pattern();
        if final_pattern == 0 {
            continue;
        }
        let mut r = q;
        loop {
            while final_pattern < 0 {
                r = r.failure();
                final_pattern = r.final_pattern();
            }
            let rstart = i - r.depth();
            let save_m = m;
            while m > 0 && {
                let (pos, len) = out.position(m - 1);
                pos > rstart || (pos == rstart && len < r.depth())
            } {
                m -= 1;
            }
            if m == 0 || {
                let (pos, len) = out.position(m - 1);
                pos + len <= rstart
            } {
                if m >= allocated {
                    (out, allocated) = out.grow(allocated);
                }
                out.write(m, rstart, r.depth());
                m += 1;
            } else {
                m = save_m;
            }
            r = r.failure();
            final_pattern = r.final_pattern();
            if final_pattern == 0 {
                break;
            }
        }
    }
    state.m = m;
    state.out = out;
    ctx.reds = reds;
    if m == 0 {
        BFReturn::NotFound
    } else {
        BFReturn::Ok
    }
}

impl AhoCorasick {
    /// `create_acdata(&my, characters, &qbuff, &bin)`, `ac_add_one_pattern` for each binary of
    /// `patterns`, then `ac_compute_failure_functions`.
    // Port of erts/emulator/beam/erl_bif_binary.c (do_binary_match_compile, create_acdata,
    // ac_add_one_pattern, ac_compute_failure_functions), OTP-29.1.1.
    pub(super) fn create(characters: usize, patterns: Term) -> ZeroCountMagicBin {
        let (bin, act, nodes) = allocate(
            Self {
                counter: 0,
                root: NodePtr::NULL,
            },
            (characters + 1) * size_of::<Node>(),
        );
        // SAFETY: this binary is private until compilation ends. The root and each new node
        // (at most one per input byte) occupy distinct aligned slots of its tail, written
        // before any edge or failure pointer names them.
        unsafe {
            let nodes = nodes.cast::<Node>();
            let root = NodePtr(nodes as usize);
            (*act).root = root;
            init_ac_node(nodes, 0, NodePtr::NULL);
            // `qbuff`: the edges of the trie as lists, so that the pass over it visits its nodes
            // and not the 256 slots of each.
            let queue = erts_alloc(ErtsAlcType::TMP, (characters + 1) * size_of::<TrieEdge>());
            let edges = queue.cast::<TrieEdge>().as_ptr();
            edges.write(TrieEdge::to(0));
            let mut count = 1_u32;
            // ac_add_one_pattern
            let mut t = patterns;
            while let Ok(cell) = arinsal_term::raw::Cons::try_from(t) {
                let (b, tail) = cell.pair();
                t = tail;
                arinsal_term::erl_bits::with_aligned_bytes(b, |x| {
                    // Always increase the counter, even for a duplicate.
                    (*act).counter += 1;
                    let n = (*act).counter;
                    let mut acn = nodes;
                    for (i, &c) in x.iter().enumerate() {
                        let g = (*acn).edges[c as usize];
                        if g != NodePtr::NULL {
                            acn = g.0 as *mut Node;
                        } else {
                            let next = nodes.add(count as usize);
                            init_ac_node(next, (i + 1) as u32, root);
                            (*acn).edges[c as usize] = NodePtr(next as usize);
                            let parent = edges.add(acn.offset_from_unsigned(nodes));
                            edges.add(count as usize).write(TrieEdge {
                                sibling: (*parent).child,
                                ..TrieEdge::to(c)
                            });
                            (*parent).child = count;
                            acn = next;
                            count += 1;
                        }
                    }
                    if (*acn).final_pattern == 0 {
                        (*acn).final_pattern = n as i32;
                    }
                })
                .expect("ASSERT(bytes)");
            }
            // ac_compute_failure_functions, breadth first. The children of the root keep the
            // root as failure function. The order inside a level does not matter: a failure
            // function always leads to a level above, which is complete.
            let mut tail = 0_u32;
            let mut qh = 0_u32;
            loop {
                let parent = nodes.add(qh as usize);
                let mut at = (*edges.add(qh as usize)).child;
                while at != TrieEdge::NONE {
                    (*edges.add(tail as usize)).queue = at;
                    tail = at;
                    let child = nodes.add(at as usize);
                    let edge = &*edges.add(at as usize);
                    at = edge.sibling;
                    let i = edge.c as usize;
                    let mut r = (*parent).failure;
                    if r == NodePtr::NULL {
                        continue;
                    }
                    while r != NodePtr::NULL && (*(r.0 as *const Node)).edges[i] == NodePtr::NULL {
                        r = (*(r.0 as *const Node)).failure;
                    }
                    if r != NodePtr::NULL {
                        (*child).failure = (*(r.0 as *const Node)).edges[i];
                        if (*child).final_pattern == 0
                            && (*((*child).failure.0 as *const Node)).final_pattern != 0
                        {
                            (*child).final_pattern = -1;
                        }
                    }
                }
                qh = (*edges.add(qh as usize)).queue;
                if qh == TrieEdge::NONE {
                    break;
                }
            }
            (*nodes).failure = root;
            erts_free(ErtsAlcType::TMP, queue);
        }
        bin
    }

    /// `act->root`.
    pub(super) fn root(&self) -> NodePtr {
        self.root
    }
}

/// `erts_create_magic_binary(datasize, destructor)` and `init_my_allocator`: the header `T`
/// at `ERTS_MAGIC_BIN_DATA`, then `trailing` bytes for `my_alloc`.
// Port of erts/emulator/beam/erl_bif_binary.c (create_bmdata, create_acdata), OTP-29.1.1.
fn allocate<T: MagicPayload>(header: T, trailing: usize) -> (ZeroCountMagicBin, *mut T, *mut u8) {
    let (bin, head) = ZeroCountMagicBin::create(header, trailing);
    let head = head.as_ptr();
    (bin, head, head.wrapping_add(1).cast())
}

/// `erts_magic_ref2bin(term)` of an internal magic reference held in a live BIF argument or
/// trap register.
// Port of erts/emulator/beam/erl_bif_binary.c (maybe_binary_match_compile, binary_find_trap),
// OTP-29.1.1.
pub(super) fn magic_ref<'a>(term: Term) -> Option<&'a MagicRef> {
    // SAFETY: the BIF keeps the magic reference on its live process heap during the borrow.
    unsafe { term.magic_ref() }
}

/// `ERTS_MAGIC_BIN_DATA(ctx->pat_bin)`: the `BMData` or `ACTrie` of the pattern binary at
/// address `pat_bin`, if it holds a `T`.
///
/// Contract: `pat_bin` is a live magic binary for the call: either the `{bm|ac, Ref}` argument
/// or trap argument 3 holds it, or the BIF still holds the count `do_binary_match_compile`
/// created.
// Port of erts/emulator/beam/erl_binary.h (ERTS_MAGIC_BIN_DATA), OTP-29.1.1.
#[inline(always)]
pub(super) fn pat_bin_data<'a, T: MagicPayload>(pat_bin: usize) -> &'a T {
    // SAFETY: the active search selects T from the tag set by compilation or checked
    // by maybe_binary_match_compile. The live magic binary stores T after its header.
    unsafe { &*(pat_bin as *const MagicRef).add(1).cast::<T>() }
}

/// The count of a pattern binary `do_binary_match_compile` created, taken back from the
/// Take the unpublished binary for `erts_mk_magic_ref` or `erts_bin_free`.
// Port of erts/emulator/beam/erl_bif_binary.c (bf_context_export, binary_match), OTP-29.1.1.
pub(super) fn pat_bin_take(pat_bin: usize) -> ZeroCountMagicBin {
    // SAFETY: callers take the sole disposal authority only for their own new pattern,
    // before it is exported and while it still has no reference.
    unsafe { ZeroCountMagicBin::from_raw(NonNull::new(pat_bin as *mut MagicRef).unwrap()) }
}

/// `*binp = bin` of `do_binary_match_compile`: the zero-count `Binary *`.
pub(super) fn pat_bin_give(bin: ZeroCountMagicBin) -> usize {
    bin.into_raw().as_ptr() as usize
}

/// `ERTS_MAGIC_BIN_DATA(ctx_bin)` of the trap term `bf_context_export` made.
///
/// Contract: `trap_term` is the live magic reference of a `BinaryFindContext` in this
/// process's registers or heap; the returned context is the only reference to it while used.
// Port of erts/emulator/beam/erl_binary.h (ERTS_MAGIC_BIN_DATA), OTP-29.1.1.
pub(super) fn bf_context_data<'a>(trap_term: Term) -> &'a mut BinaryFindContext {
    let ctx = trap_term
        .with_magic_payload_mut(|ctx: &mut BinaryFindContext| std::ptr::from_mut(ctx))
        .expect("ERTS_MAGIC_BIN_DESTRUCTOR(ctx_bin) == bf_context_destructor");
    // SAFETY: the contract above; the payload lives inline in the binary the term holds.
    unsafe { &mut *ctx }
}

/// The `len` bytes at `bytes`: `ERTS_GET_BITSTRING`'s `base` plus a byte offset, read as erts
/// reads `base[i]`.
///
/// Contract: the range lies inside the storage of a bitstring the running BIF holds as an
/// argument (or keeps in a trap argument); the storage stays live and is not written by
/// anyone else while the slice is used.
// Port of erts/emulator/beam/erl_bits.h (ERTS_GET_BITSTRING: `base`), OTP-29.1.1.
#[inline(always)]
pub(super) fn bitstring_bytes<'a>(bytes: *const u8, len: usize) -> &'a [u8] {
    if len == 0 {
        return &[];
    }
    // SAFETY: the contract above.
    unsafe { std::slice::from_raw_parts(bytes, len) }
}

/// The `len` bytes at `bytes` of a bitstring this BIF allocated (`erts_new_binary` /
/// `erts_new_bitstring`'s `to_base`) or owns unshared (`binary_copy_trap`'s target).
///
/// Contract: the range lies inside the payload of a bitstring created by this BIF call or a
/// previous call of its trap, not yet visible to any other process; nothing else reads or
/// writes it while the slice is used.
// Port of erts/emulator/beam/erl_bits.c (erts_new_bitstring: `*data`), OTP-29.1.1.
#[inline(always)]
pub(super) fn bitstring_bytes_mut<'a>(bytes: usize, len: usize) -> &'a mut [u8] {
    if len == 0 {
        return &mut [];
    }
    // SAFETY: the contract above.
    unsafe { std::slice::from_raw_parts_mut(bytes as *mut u8, len) }
}
