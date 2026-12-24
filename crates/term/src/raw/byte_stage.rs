//! The bytes an iodata walk gathers before the size of its output is known, and the output they
//! are published into.
//!
//! A [`ByteStage`] starts in an array on the caller's stack and continues in chunks of
//! `ERTS_ALC_T_BINARY`. A full chunk is never copied or resized: publication concatenates the
//! pieces and frees each chunk as it is consumed. The stage holds no terms. A walk that traps
//! parks it as a [`SavedStage`], which owns every remaining byte.
//!
//! Speed deviation from erts/emulator/beam/erl_iolist.c (docs/runtime/byte-list-building.md),
//! which sizes the output in a first walk and fills it in a second.

use super::cons_run::{BlockAreas, store_byte_run};
use super::{BinRef, boxed_word, copy_binary_to_buffer_raw, iolist_iovec_sub_bits};
use crate::{BITSTRING_TAG_MASK, HEAP_BITS, ProcessHeapHandle, Term, TermBuilder};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};
use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// Bytes of the stack array a stage starts in.
pub const STAGE_INLINE: usize = 4096;
/// The longest leaf copied into the stage; a longer one is published from where it is.
pub const STAGE_LEAF: usize = 256;
/// Bytes behind `ByteStage::end`: a heap bitstring or a block of cells always fits.
const SLACK: usize = 64;
const CHUNK_MIN: usize = 16 * 1024;
const CHUNK_MAX: usize = 256 * 1024;

/// The header of a chunk; `capacity` bytes follow it.
struct Chunk {
    next: *mut Chunk,
    len: usize,
    capacity: usize,
}

/// Exclusively owned chunks in output order.
struct ChunkList {
    first: *mut Chunk,
    last: *mut Chunk,
}

// SAFETY: the list exclusively owns its chunks, which hold plain bytes and may be freed on any
// scheduler (`ERTS_ALC_T_BINARY`).
unsafe impl Send for ChunkList {}
// SAFETY: shared access reads nothing of the chunks.
unsafe impl Sync for ChunkList {}

impl ChunkList {
    const EMPTY: Self = Self {
        first: std::ptr::null_mut(),
        last: std::ptr::null_mut(),
    };

    /// The chunk behind a non-null link of this list.
    #[inline(always)]
    fn chunk<'a>(at: *mut Chunk) -> &'a mut Chunk {
        // SAFETY: links name live chunks of the exclusively owned list, and each caller holds
        // one such reference at a time.
        unsafe { &mut *at }
    }

    /// The bytes of a chunk.
    #[inline(always)]
    fn data(at: *mut Chunk) -> *mut u8 {
        at.wrapping_add(1).cast()
    }

    fn allocate(capacity: usize) -> *mut Chunk {
        let block = erts_alloc(ErtsAlcType::BINARY, size_of::<Chunk>() + capacity);
        let chunk = block.as_ptr().cast::<Chunk>();
        let header = Chunk {
            next: std::ptr::null_mut(),
            len: 0,
            capacity,
        };
        // SAFETY: the new block is word aligned and starts with room for the header.
        unsafe { chunk.write(header) };
        chunk
    }

    fn release(chunk: *mut Chunk) {
        let block = NonNull::new(chunk.cast::<u8>()).expect("owned chunk");
        erts_free(ErtsAlcType::BINARY, block);
    }

    fn push_back(&mut self, chunk: *mut Chunk) {
        if self.last.is_null() {
            self.first = chunk;
        } else {
            Self::chunk(self.last).next = chunk;
        }
        self.last = chunk;
    }

    fn push_front(&mut self, chunk: *mut Chunk) {
        Self::chunk(chunk).next = self.first;
        self.first = chunk;
        if self.last.is_null() {
            self.last = chunk;
        }
    }

    fn pop_front(&mut self) -> *mut Chunk {
        let chunk = self.first;
        if !chunk.is_null() {
            self.first = Self::chunk(chunk).next;
            if self.first.is_null() {
                self.last = std::ptr::null_mut();
            }
        }
        chunk
    }
}

impl Drop for ChunkList {
    #[inline(always)]
    fn drop(&mut self) {
        while !self.first.is_null() {
            Self::release(self.pop_front());
        }
    }
}

/// Copy `N` bytes, a constant, between unaligned disjoint ranges.
///
/// # Safety
/// `N` bytes are readable at `from` and writable at `to`.
#[inline(always)]
unsafe fn copy_fixed<const N: usize>(to: *mut u8, from: *const u8) {
    // SAFETY: the caller's contract.
    unsafe { std::ptr::copy_nonoverlapping(from, to, N) };
}

/// Copy `n < 32` bytes with at most two overlapping moves per width instead of a
/// variable-length library call.
///
/// # Safety
/// `n` bytes are readable at `from` and writable at `to`, and the ranges are disjoint.
#[inline(always)]
unsafe fn copy_short(to: *mut u8, from: *const u8, n: usize) {
    debug_assert!(n < 32);
    macro_rules! ends {
        ($width:literal) => {{
            let last = n - $width;
            // SAFETY: `n >= width`, so both moves stay inside the ranges.
            unsafe { copy_fixed::<$width>(to, from) };
            // SAFETY: as above.
            unsafe { copy_fixed::<$width>(to.wrapping_add(last), from.wrapping_add(last)) };
        }};
    }
    if n >= 16 {
        ends!(16)
    } else if n >= 8 {
        ends!(8)
    } else if n >= 4 {
        ends!(4)
    } else if n >= 2 {
        ends!(2)
    } else if n == 1 {
        // SAFETY: one byte is readable and writable.
        unsafe { copy_fixed::<1>(to, from) };
    }
}

/// Copy a heap bitstring of `n <= 64` bytes as whole payload words.
///
/// # Safety
/// `from` is the payload of a live heap bitstring of `n` bytes, and 64 bytes are writable at
/// `to`.
#[inline(always)]
unsafe fn copy_payload_words(to: *mut u8, from: *const u8, n: usize) {
    debug_assert!(n <= 64);
    if n > 16 {
        // Two moves from the start and two that end with the last payload word.
        let last = (n.div_ceil(8) * 8) - 16;
        // SAFETY: the payload has at least three words.
        unsafe { copy_fixed::<16>(to, from) };
        if n > 32 {
            // SAFETY: the payload has at least five words.
            unsafe { copy_fixed::<16>(to.wrapping_add(16), from.wrapping_add(16)) };
            let middle = last - 16;
            // SAFETY: `middle` is at least 8 and ends 16 bytes before the payload does.
            unsafe { copy_fixed::<16>(to.wrapping_add(middle), from.wrapping_add(middle)) };
        }
        // SAFETY: the move ends with the last payload word.
        unsafe { copy_fixed::<16>(to.wrapping_add(last), from.wrapping_add(last)) };
    } else if n > 8 {
        // SAFETY: the payload has two words.
        unsafe { copy_fixed::<16>(to, from) };
    } else if n != 0 {
        // SAFETY: the payload has one word.
        unsafe { copy_fixed::<8>(to, from) };
    }
}

/// What [`ByteStage::push_leaf`] did with a list element or tail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StagedLeaf {
    /// The term is no bitstring.
    NotBitstring,
    /// The leaf's bytes are staged.
    Staged,
    /// The leaf is longer than [`STAGE_LEAF`] or no whole number of bytes: `(start_bit, bits)`.
    Large(usize, usize),
}

/// Output bytes in visiting order; see the module documentation.
pub struct ByteStage<'a> {
    /// The next byte to write.
    out: *mut u8,
    /// `out <= end` leaves room for [`SLACK`] bytes.
    end: *mut u8,
    // Apart from the cursor, so that the cold calls which take it do not force the cursor
    // out of registers.
    pieces: Pieces,
    array: PhantomData<&'a mut [MaybeUninit<u8>; STAGE_INLINE]>,
}

/// The pieces of a stage.
struct Pieces {
    /// The start of the piece being written.
    start: *mut u8,
    /// Bytes in the pieces before it.
    sealed: usize,
    /// The caller's array and the bytes used in it once the stage has left it.
    inline: (*const u8, usize),
    chunks: ChunkList,
}

impl Pieces {
    /// Record that the current piece ends at `out`.
    #[inline(always)]
    fn seal(&mut self, out: *mut u8) {
        let used = out as usize - self.start as usize;
        self.sealed += used;
        if self.chunks.last.is_null() {
            self.inline.1 = used;
        } else {
            ChunkList::chunk(self.chunks.last).len = used;
        }
    }

    /// The cursor at the end of the last chunk.
    fn enter_last(&mut self) -> (*mut u8, *mut u8) {
        let last = self.chunks.last;
        let Chunk { len, capacity, .. } = *ChunkList::chunk(last);
        self.start = ChunkList::data(last);
        let end = self.start.wrapping_add(capacity - SLACK);
        (self.start.wrapping_add(len), end)
    }

    /// End the current piece at `out` and continue in a new chunk with room for more than
    /// [`STAGE_LEAF`] bytes.
    #[cold]
    #[inline(never)]
    fn grow(&mut self, out: *mut u8) -> (*mut u8, *mut u8) {
        self.seal(out);
        let capacity = if self.chunks.last.is_null() {
            CHUNK_MIN
        } else {
            let last = ChunkList::chunk(self.chunks.last).capacity;
            (4 * last).clamp(CHUNK_MIN, CHUNK_MAX)
        };
        self.chunks.push_back(ChunkList::allocate(capacity));
        self.enter_last()
    }
}

impl<'a> ByteStage<'a> {
    /// An empty stage in the caller's array.
    #[inline(always)]
    pub fn new(array: &'a mut [MaybeUninit<u8>; STAGE_INLINE]) -> Self {
        let start = array.as_mut_ptr().cast::<u8>();
        Self {
            out: start,
            end: start.wrapping_add(STAGE_INLINE - SLACK),
            pieces: Pieces {
                start,
                sealed: 0,
                inline: (start, 0),
                chunks: ChunkList::EMPTY,
            },
            array: PhantomData,
        }
    }

    /// Continue a parked, nonempty stage in its last chunk.
    pub fn resume(saved: SavedStage) -> ByteStage<'static> {
        debug_assert_eq!(saved.skip, 0, "a walk resumes a stage that was not read");
        assert!(!saved.is_empty());
        let mut pieces = Pieces {
            start: std::ptr::null_mut(),
            sealed: 0,
            inline: (std::ptr::null(), 0),
            chunks: saved.chunks,
        };
        let (out, end) = pieces.enter_last();
        pieces.sealed = saved.len - (out as usize - pieces.start as usize);
        ByteStage {
            out,
            end,
            pieces,
            array: PhantomData,
        }
    }

    /// Staged bytes.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.pieces.sealed + (self.out as usize - self.pieces.start as usize)
    }

    /// Whether nothing is staged.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    fn grow(&mut self) {
        (self.out, self.end) = self.pieces.grow(self.out);
    }

    /// Append the byte of a head for which `is_byte` holds.
    #[inline(always)]
    pub fn push_byte(&mut self, head: Term) {
        if self.out > self.end {
            self.grow();
        }
        // SAFETY: `out <= end` leaves room for `SLACK` bytes.
        unsafe { self.out.write(((head.0 >> 4) & 0xff) as u8) };
        self.out = self.out.wrapping_add(1);
    }

    /// Append at most `most` byte heads from `*list` for at most
    /// `ticks` ticks. Returns the cells and ticks used; `*list` is the first cell not consumed
    /// or the final tail.
    ///
    /// Contract: that of [`store_byte_run`].
    #[inline(always)]
    pub fn push_run(
        &mut self,
        areas: impl BlockAreas,
        list: &mut Term,
        most: usize,
        ticks: usize,
    ) -> (usize, usize) {
        let room = most.min((self.end as usize + SLACK) - self.out as usize);
        // SAFETY: the current piece ends `SLACK` bytes behind `end` and is exclusively borrowed.
        let out = unsafe { std::slice::from_raw_parts_mut(self.out.cast(), room) };
        let (cells, used) = store_byte_run(areas, list, out, ticks);
        self.out = self.out.wrapping_add(cells);
        (cells, used)
    }

    /// Append a bitstring leaf of whole bytes up to [`STAGE_LEAF`].
    ///
    /// Contract: `leaf` is a live term of the running process, and no writable append runs on
    /// its owner meanwhile.
    #[inline(always)]
    pub fn push_leaf(&mut self, leaf: Term) -> StagedLeaf {
        // A live term cannot have the header tag, so bit 0 distinguishes boxed terms.
        if leaf.0 & 1 != 0 {
            return StagedLeaf::NotBitstring;
        }
        let header = boxed_word(leaf, 0);
        if header & 63 == HEAP_BITS {
            let bits = boxed_word(leaf, 1);
            if bits & 7 != 0 {
                return StagedLeaf::Large(0, usize::try_from(bits).unwrap());
            }
            if self.out > self.end {
                self.grow();
            }
            let n = usize::try_from(bits / 8).unwrap();
            // SAFETY: a heap bitstring holds at most 64 bytes in whole payload words behind its
            // two-word header, and `out <= end` leaves room for 64.
            unsafe { copy_payload_words(self.out, (leaf.0 + 14) as *const u8, n) };
            self.out = self.out.wrapping_add(n);
            return StagedLeaf::Staged;
        }
        if header & BITSTRING_TAG_MASK != HEAP_BITS {
            return StagedLeaf::NotBitstring;
        }
        let view = BinRef::from_header(leaf, header);
        let (start, bits) = (view.start_bit(), view.bit_len());
        if bits % 8 != 0 || bits / 8 > STAGE_LEAF {
            return StagedLeaf::Large(start, bits);
        }
        let n = bits / 8;
        if self.end as usize + SLACK < self.out as usize + n {
            self.grow();
        }
        let from = view.base as *const u8;
        if start % 8 == 0 {
            let from = from.wrapping_add(start / 8);
            if n < 32 {
                // SAFETY: the live leaf has `n` bytes, disjoint from the stage's `n` free ones.
                unsafe { copy_short(self.out, from, n) };
            } else {
                // SAFETY: as above.
                unsafe { std::ptr::copy_nonoverlapping(from, self.out, n) };
            }
        } else {
            // SAFETY: as above; the destination starts at a byte and gets whole bytes.
            unsafe { copy_binary_to_buffer_raw(self.out, 0, from, start, bits) };
        }
        self.out = self.out.wrapping_add(n);
        StagedLeaf::Staged
    }

    /// End the walk: the staged bytes from the first.
    #[inline(always)]
    pub fn finish(mut self) -> StagedBytes<'a> {
        self.pieces.seal(self.out);
        let Pieces {
            sealed,
            inline: (at, left),
            chunks,
            ..
        } = self.pieces;
        StagedBytes {
            at,
            left,
            len: sealed,
            current: std::ptr::null_mut(),
            rest: chunks,
            array: PhantomData,
        }
    }

    /// Park the stage of a walk that traps.
    pub fn save(self) -> SavedStage {
        self.finish().save()
    }
}

/// The unread bytes of a finished stage.
pub struct StagedBytes<'a> {
    /// The unread part of the current piece.
    at: *const u8,
    left: usize,
    /// Unread bytes in all pieces.
    len: usize,
    /// The chunk `at` is in, null for the caller's array.
    current: *mut Chunk,
    rest: ChunkList,
    array: PhantomData<&'a [MaybeUninit<u8>; STAGE_INLINE]>,
}

impl StagedBytes<'_> {
    /// Unread bytes.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether every byte was read.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Free the current chunk and enter the next one.
    fn next_piece(&mut self) {
        self.free_current();
        self.current = self.rest.pop_front();
        self.at = ChunkList::data(self.current);
        self.left = ChunkList::chunk(self.current).len;
    }

    #[inline(always)]
    fn free_current(&mut self) {
        if !self.current.is_null() {
            ChunkList::release(std::mem::replace(&mut self.current, std::ptr::null_mut()));
        }
    }

    /// Take at most `most` bytes of the current piece.
    #[inline(always)]
    fn take(&mut self, most: usize) -> (*const u8, usize) {
        debug_assert!(most <= self.len);
        while self.left == 0 && most != 0 {
            self.next_piece();
        }
        let (from, n) = (self.at, self.left.min(most));
        self.at = from.wrapping_add(n);
        self.left -= n;
        self.len -= n;
        (from, n)
    }

    /// Park the unread bytes: those in the caller's array move to a chunk of their own.
    pub fn save(mut self) -> SavedStage {
        let mut chunks = std::mem::replace(&mut self.rest, ChunkList::EMPTY);
        let mut skip = 0;
        if !self.current.is_null() {
            let chunk = std::mem::replace(&mut self.current, std::ptr::null_mut());
            skip = ChunkList::chunk(chunk).len - self.left;
            chunks.push_front(chunk);
        } else if self.left != 0 {
            let chunk = ChunkList::allocate(self.left.max(CHUNK_MIN));
            // SAFETY: the array holds `left` unread bytes and the new chunk room for them.
            unsafe { std::ptr::copy_nonoverlapping(self.at, ChunkList::data(chunk), self.left) };
            ChunkList::chunk(chunk).len = self.left;
            chunks.push_front(chunk);
        }
        SavedStage {
            chunks,
            skip,
            len: self.len,
        }
    }
}

impl Drop for StagedBytes<'_> {
    #[inline(always)]
    fn drop(&mut self) {
        self.free_current();
    }
}

/// A parked stage. Dropping it frees the bytes.
pub struct SavedStage {
    chunks: ChunkList,
    /// Bytes already read from the first chunk.
    skip: usize,
    /// Unread bytes.
    len: usize,
}

impl SavedStage {
    /// No bytes.
    pub const EMPTY: Self = Self {
        chunks: ChunkList::EMPTY,
        skip: 0,
        len: 0,
    };

    /// Whether nothing is staged.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Continue reading.
    pub fn into_bytes(self) -> StagedBytes<'static> {
        let mut bytes = StagedBytes {
            at: std::ptr::null(),
            left: 0,
            len: self.len,
            current: std::ptr::null_mut(),
            rest: self.chunks,
            array: PhantomData,
        };
        if !bytes.rest.first.is_null() {
            bytes.next_piece();
            bytes.at = bytes.at.wrapping_add(self.skip);
            bytes.left -= self.skip;
        }
        bytes
    }
}

/// The payload of a result being filled from its first bit.
///
/// Contract of the constructors: the returned term keeps the payload alive and in place, so
/// the process does not collect while the output is in use.
pub struct Output {
    base: *mut u8,
    bits: usize,
    filled: usize,
}

// SAFETY: the output names the payload of a term of the process that owns it, which only the
// running process writes.
unsafe impl Send for Output {}
// SAFETY: shared access reads only the cursor.
unsafe impl Sync for Output {}

impl Output {
    /// A new bitstring of `bits` bits: on the heap up to 64 bytes, else reference counted.
    #[inline(always)]
    pub fn bitstring(heap: &mut ProcessHeapHandle<'_>, bits: usize) -> (Term, Self) {
        let (term, address) = TermBuilder::new(heap).bitstring_with_address(bits);
        (term, Self::at(address, bits))
    }

    /// The common binary of `iolist_to_iovec/1` with `bytes` bytes, as its `BinRef`.
    pub fn iovec_binary(heap: &mut ProcessHeapHandle<'_>, bytes: usize) -> (Term, Self) {
        let (term, address) = TermBuilder::new(heap).iolist_iovec_bin_ref(bytes);
        (term, Self::at(address, 8 * bytes))
    }

    fn at(address: usize, bits: usize) -> Self {
        Self {
            base: address as *mut u8,
            bits,
            filled: 0,
        }
    }

    /// Bits written.
    #[inline(always)]
    pub fn filled(&self) -> usize {
        self.filled
    }

    /// Append the next `n` staged bytes.
    #[inline(always)]
    pub fn append_staged(&mut self, bytes: &mut StagedBytes<'_>, mut n: usize) {
        assert!(n <= bytes.len() && 8 * n <= self.bits - self.filled);
        while n != 0 {
            let (from, taken) = bytes.take(n);
            if self.filled.is_multiple_of(8) {
                let to = self.base.wrapping_add(self.filled / 8);
                if taken < 32 {
                    // SAFETY: the payload has room for `n` more bytes, and the stage is disjoint.
                    unsafe { copy_short(to, from, taken) };
                } else {
                    // SAFETY: as above.
                    unsafe { std::ptr::copy_nonoverlapping(from, to, taken) };
                }
            } else {
                // SAFETY: as above; the partial byte before `filled` is written.
                unsafe { copy_binary_to_buffer_raw(self.base, self.filled, from, 0, 8 * taken) };
            }
            self.filled += 8 * taken;
            n -= taken;
        }
    }

    /// Append at most `most` bits of the bitstring `leaf` from its bit `first`; returns the
    /// bits appended and the bits left of the leaf.
    ///
    /// Contract: as [`ByteStage::push_leaf`].
    #[inline(always)]
    pub fn append_leaf(
        &mut self,
        leaf: Term,
        (start, bits): (usize, usize),
        first: usize,
        most: usize,
    ) -> (usize, usize) {
        let from = BinRef::from_header(leaf, boxed_word(leaf, 0)).base as *const u8;
        assert!(first <= bits);
        let rest = bits - first;
        let n = rest.min(most);
        assert!(n <= self.bits - self.filled);
        let start = start + first;
        if (start | n | self.filled).is_multiple_of(8) {
            let from = from.wrapping_add(start / 8);
            let to = self.base.wrapping_add(self.filled / 8);
            // SAFETY: the live leaf has `n` bits at `start` and the payload room for them; the
            // new payload is disjoint from every older term.
            unsafe { std::ptr::copy_nonoverlapping(from, to, n / 8) };
        } else {
            // SAFETY: as above; the payload is written front to back.
            unsafe { copy_binary_to_buffer_raw(self.base, self.filled, from, start, n) };
        }
        self.filled += n;
        (n, rest - n)
    }

    /// The bits written since `first` as a sub-binary of the common binary `bin_ref`.
    pub fn filled_since(
        &self,
        heap: &mut ProcessHeapHandle<'_>,
        bin_ref: Term,
        first: usize,
    ) -> Term {
        assert!(first <= self.filled);
        let base = self.base as usize;
        // SAFETY: `bin_ref` owns the payload at `base` and the interval is written.
        unsafe { iolist_iovec_sub_bits(heap, bin_ref, base, first, self.filled - first) }
    }
}
