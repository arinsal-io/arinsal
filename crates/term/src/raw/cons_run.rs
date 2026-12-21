//! Runs of list cells that lie next to each other in the process heap.
//!
//! A list built by `[H | T]` descends through the heap one cell at a time and a list moved by
//! the collector ascends, so the next cells are usually at a known distance. Following `CDR`
//! costs one dependent load per cell. Here the link of the cell seven places ahead is read at
//! its predicted address first; when it is as predicted, the eight cells are read together and
//! every link verified. Otherwise, and for cells outside the process's own heaps (fragments,
//! literals), the next eight cells are followed one at a time as erts does.
//!
//! Speed deviation from erts (docs/runtime/byte-list-building.md): erl_iolist.c and
//! erl_bif_lists.c follow every `CDR`.

use crate::{ProcessHeap, Term};
use std::mem::MaybeUninit;

/// Cells of one block.
const BLOCK: usize = 8;
/// Bytes of one block.
const BLOCK_BYTES: u64 = 16 * BLOCK as u64;

/// Count byte heads.
const COUNT_BYTES: u8 = 0;
/// Store byte heads as bytes.
const STORE_BYTES: u8 = 1;
/// Count cells with any head.
const COUNT_CELLS: u8 = 2;
/// Write the cells in reverse link order at ascending addresses.
const REVERSE: u8 = 3;

const fn byte_heads(kind: u8) -> bool {
    kind == COUNT_BYTES || kind == STORE_BYTES
}

/// The parts in use of the running process's young heap, old heap and newest heap fragment, which
/// holds the last result that did not fit in the heap: `[start, end)`.
#[derive(Clone, Copy)]
pub struct CellAreas {
    young: (u64, u64),
    old: (u64, u64),
    fragment: (u64, u64),
}

impl CellAreas {
    /// The areas as they are now; valid until the process allocates or collects.
    #[inline(always)]
    pub fn new(heap: &ProcessHeap) -> Self {
        let abi = &heap.abi;
        Self {
            young: (abi.heap as u64, abi.htop as u64),
            old: (abi.old_heap as u64, abi.old_htop as u64),
            fragment: heap.newest_fragment(),
        }
    }

    /// The area holding the whole block at `base`.
    #[inline(always)]
    fn holding(&self, base: u64) -> Option<(u64, u64)> {
        let inside = |(start, end)| start <= base && base.wrapping_add(BLOCK_BYTES) <= end;
        if inside(self.young) {
            Some(self.young)
        } else if inside(self.old) {
            Some(self.old)
        } else if inside(self.fragment) {
            Some(self.fragment)
        } else {
            None
        }
    }
}

/// Load a word of a proven cell or of a block inside a [`CellAreas`] area.
#[inline(always)]
fn word(address: u64) -> u64 {
    // SAFETY: callers pass a word of a live cons cell, or of a block inside the initialized part
    // of the running process's own heap; nothing writes there while the BIF or collector runs.
    unsafe { (address as *const u64).read() }
}

/// The progress of a run.
#[derive(Clone, Copy)]
struct Run {
    /// The first list term not consumed: a proven cell, or the final tail.
    list: u64,
    /// The next output position (byte or cell), unused when counting.
    out: *mut u8,
    /// Cells that may still be consumed.
    room: usize,
    /// Ticks still available: one per single cell and one per block.
    ticks: usize,
}

/// Output bytes per cell.
const fn width(kind: u8) -> usize {
    match kind {
        STORE_BYTES => 1,
        REVERSE => 16,
        _ => 0,
    }
}

/// The lowest address of the block whose first list cell is `list`.
#[inline(always)]
fn block_base<const ASC: bool>(list: u64) -> u64 {
    if ASC {
        list.wrapping_sub(1)
    } else {
        list.wrapping_sub(1 + BLOCK_BYTES - 16)
    }
}

/// The list term that follows the block at `base` when every link is as predicted.
#[inline(always)]
fn block_next<const ASC: bool>(base: u64) -> u64 {
    if ASC {
        base.wrapping_add(BLOCK_BYTES + 1)
    } else {
        base.wrapping_sub(15)
    }
}

/// Whether the last cell of the block at `base` (list order) links on as predicted and has a
/// head the run accepts: a cheap test that the run probably covers the block.
#[inline(always)]
fn probe<const KIND: u8, const ASC: bool>(base: u64) -> bool {
    let last = if ASC { base + BLOCK_BYTES - 16 } else { base };
    word(last + 8) == block_next::<ASC>(base) && (!byte_heads(KIND) || word(last) & !0xff0 == 0xf)
}

/// One implementation of the eight-cell block.
trait BlockOps {
    /// Whether all links and heads of the block at `base` are as predicted; if so its output
    /// is written. Otherwise `out` holds unspecified bytes up to the block's output size.
    ///
    /// # Safety
    /// `[base, base + 128)` is initialized process heap. When `KIND` stores, `out` has room for
    /// eight cells of output, disjoint from the block.
    unsafe fn block<const KIND: u8, const ASC: bool>(base: u64, out: *mut u8) -> bool;

    /// Move the block at `base` as eight `move_cons` (erl_gc.h) when all links are as predicted
    /// and all heads are immediates: the cells go to `to` in list order, each linking to the
    /// next one, and the sources become forwarding cells. Otherwise nothing is written.
    ///
    /// # Safety
    /// `[base, base + 128)` is initialized from-space and `to` addresses 128 writable bytes of
    /// to-space, both exclusively owned by the collector.
    unsafe fn move_block<const ASC: bool>(base: u64, to: u64) -> bool;
}

struct Portable;

impl BlockOps for Portable {
    #[inline(always)]
    unsafe fn block<const KIND: u8, const ASC: bool>(base: u64, out: *mut u8) -> bool {
        let (first, step) = if ASC {
            (base, 16u64)
        } else {
            (base + BLOCK_BYTES - 16, 16u64.wrapping_neg())
        };
        let mut bad = 0;
        let mut i = 0;
        while i < BLOCK {
            let cell = first.wrapping_add(step.wrapping_mul(i as u64));
            let head = word(cell);
            bad |= word(cell + 8) ^ cell.wrapping_add(step).wrapping_add(1);
            if byte_heads(KIND) {
                bad |= (head & !0xff0) ^ 0xf;
            }
            if KIND == STORE_BYTES {
                // SAFETY: the caller reserved eight bytes at `out`.
                unsafe { out.wrapping_add(i).write((head >> 4 & 0xff) as u8) };
            }
            if KIND == REVERSE {
                // SAFETY: the caller reserved eight cells at `out`.
                unsafe { put_reversed(out.wrapping_add(16 * i), head) };
            }
            i += 1;
        }
        bad == 0
    }

    #[inline(always)]
    unsafe fn move_block<const ASC: bool>(base: u64, to: u64) -> bool {
        let (first, step) = if ASC {
            (base, 16u64)
        } else {
            (base + BLOCK_BYTES - 16, 16u64.wrapping_neg())
        };
        let mut bad = 0;
        let mut i = 0;
        while i < BLOCK as u64 {
            let cell = first.wrapping_add(step.wrapping_mul(i));
            bad |= word(cell + 8) ^ cell.wrapping_add(step).wrapping_add(1);
            bad |= !word(cell) & 3;
            i += 1;
        }
        if bad != 0 {
            return false;
        }
        let mut i = 0;
        while i < BLOCK as u64 {
            let cell = first.wrapping_add(step.wrapping_mul(i));
            let moved = to + 16 * i;
            // SAFETY: the caller owns the to-space block, disjoint from the source.
            unsafe { put_cell(moved, word(cell), moved + 17) };
            // SAFETY: the caller owns the source block.
            unsafe { put_cell(cell, crate::THE_NON_VALUE, moved + 1) };
            i += 1;
        }
        true
    }
}

/// Write the cell `[head | tail]` at `cell`.
///
/// # Safety
/// `cell` addresses two writable words.
#[inline(always)]
unsafe fn put_cell(cell: u64, head: u64, tail: u64) {
    // SAFETY: the caller owns the first word.
    unsafe { (cell as *mut u64).write(head) };
    // SAFETY: the caller owns the second word.
    unsafe { ((cell + 8) as *mut u64).write(tail) };
}

/// Write the cell `[head | the cell below out]` at `out`.
///
/// # Safety
/// `out` addresses two writable words.
#[inline(always)]
unsafe fn put_reversed(out: *mut u8, head: u64) {
    // SAFETY: the caller's contract.
    unsafe { put_cell(out as u64, head, out as u64 - 15) };
}

#[cfg(target_arch = "x86_64")]
struct Avx2;

/// AVX2 registers hold two cells each in memory order: `[head, tail, head, tail]`.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::*;
    use std::arch::x86_64::*;

    /// `[head, first, head, second]` with the link `first` in the lower cell.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn cells(head: i64, first: i64, second: i64) -> __m256i {
        _mm256_set_epi64x(second, head, first, head)
    }

    /// `address` in both tails.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn tails(address: u64) -> __m256i {
        _mm256_and_si256(_mm256_set1_epi64x(address.cast_signed()), cells(0, -1, -1))
    }

    /// The four registers of the block at `base`.
    ///
    /// # Safety
    /// The 128 bytes at `base` are initialized heap of the running process.
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn load(base: u64) -> [__m256i; 4] {
        let at = |k: u64| {
            // SAFETY: the 32 bytes are part of the block.
            unsafe { _mm256_loadu_si256((base + 32 * k) as *const __m256i) }
        };
        [at(0), at(1), at(2), at(3)]
    }

    /// Store two cells at `address`.
    ///
    /// # Safety
    /// The 32 bytes at `address` are writable.
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn store(address: u64, pair: __m256i) {
        // SAFETY: the caller's contract.
        unsafe { _mm256_storeu_si256(address as *mut __m256i, pair) };
    }

    /// The cells of a block XOR their expected words: `head` and the predicted links.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn differences<const ASC: bool>(base: u64, block: [__m256i; 4], head: i64) -> [__m256i; 4] {
        let at = tails(base);
        let link = if ASC { 17 } else { -15 };
        let differ = |k: i64, pair| {
            let expected = _mm256_add_epi64(at, cells(head, 32 * k + link, 32 * k + 16 + link));
            _mm256_xor_si256(pair, expected)
        };
        let [a, b, c, d] = block;
        [differ(0, a), differ(1, b), differ(2, c), differ(3, d)]
    }

    /// Whether no difference is left in the tails and in the bits `head_mask` of the heads.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn as_expected([a, b, c, d]: [__m256i; 4], head_mask: i64) -> bool {
        let any = _mm256_or_si256(_mm256_or_si256(a, b), _mm256_or_si256(c, d));
        _mm256_testz_si256(any, cells(head_mask, -1, -1)) != 0
    }

    /// Two cells with their links replaced; the cells swap places when the source descends.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn relink<const ASC: bool>(pair: __m256i, links: __m256i) -> __m256i {
        let pair = if ASC {
            pair
        } else {
            _mm256_permute4x64_epi64::<0b01_00_11_10>(pair)
        };
        _mm256_blend_epi32::<0b1100_1100>(pair, links)
    }

    /// The registers of a block in list order.
    fn in_list_order<const ASC: bool>([a, b, c, d]: [__m256i; 4]) -> [__m256i; 4] {
        if ASC { [a, b, c, d] } else { [d, c, b, a] }
    }

    /// The bytes of eight heads in list order: every head holds its byte in bits 4 to 11 and
    /// zeros elsewhere, and every tail is zero.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn head_bytes<const ASC: bool>([a, b, c, d]: [__m256i; 4]) -> u64 {
        let words = _mm256_or_si256(
            _mm256_or_si256(_mm256_srli_epi64::<4>(a), _mm256_slli_epi64::<12>(b)),
            _mm256_or_si256(_mm256_slli_epi64::<28>(c), _mm256_slli_epi64::<44>(d)),
        );
        let even = _mm256_castsi256_si128(words);
        let odd = _mm256_extracti128_si256::<1>(words);
        let bytes = _mm_cvtsi128_si64(_mm_or_si128(even, _mm_slli_epi64::<8>(odd)));
        if ASC {
            bytes.cast_unsigned()
        } else {
            bytes.cast_unsigned().swap_bytes()
        }
    }

    impl BlockOps for Avx2 {
        #[target_feature(enable = "avx2")]
        #[inline]
        unsafe fn block<const KIND: u8, const ASC: bool>(base: u64, out: *mut u8) -> bool {
            // SAFETY: the caller passes a readable block.
            let block = unsafe { load(base) };
            let (head, mask) = if byte_heads(KIND) {
                (0xf, !0xff0)
            } else {
                (0, 0)
            };
            let differences = differences::<ASC>(base, block, head);
            if !as_expected(differences, mask) {
                return false;
            }
            if KIND == STORE_BYTES {
                let bytes = head_bytes::<ASC>(differences);
                // SAFETY: the caller reserved eight bytes at `out`.
                unsafe { out.cast::<u64>().write_unaligned(bytes) };
            }
            if KIND == REVERSE {
                let to = tails(out as u64);
                let [a, b, c, d] = in_list_order::<ASC>(block);
                let put = |k: u32, pair| {
                    let at = 32 * i64::from(k);
                    let links = _mm256_add_epi64(to, cells(0, at - 15, at + 1));
                    let pair = relink::<ASC>(pair, links);
                    // SAFETY: the caller reserved eight cells at `out`.
                    unsafe { store(out as u64 + 32 * u64::from(k), pair) };
                };
                put(0, a);
                put(1, b);
                put(2, c);
                put(3, d);
            }
            true
        }

        #[target_feature(enable = "avx2")]
        #[inline]
        unsafe fn move_block<const ASC: bool>(base: u64, to: u64) -> bool {
            const {
                assert!(
                    crate::THE_NON_VALUE == 0,
                    "forwarding heads are written as zero"
                );
            };
            // SAFETY: the caller passes a readable block.
            let block = unsafe { load(base) };
            if !as_expected(differences::<ASC>(base, block, 3), 3) {
                return false;
            }
            let moved = tails(to);
            let [a, b, c, d] = in_list_order::<ASC>(block);
            let put = |k: u32, pair| {
                let at = 32 * i64::from(k);
                let links = _mm256_add_epi64(moved, cells(0, at + 17, at + 33));
                let pair = relink::<ASC>(pair, links);
                // SAFETY: the caller owns the to-space block.
                unsafe { store(to + 32 * u64::from(k), pair) };
                let (source, forward) = if ASC {
                    (k, cells(0, at + 1, at + 17))
                } else {
                    (3 - k, cells(0, at + 17, at + 1))
                };
                let forward = _mm256_add_epi64(moved, forward);
                // SAFETY: the caller owns the source block, which is loaded already.
                unsafe { store(base + 32 * u64::from(source), forward) };
            };
            put(0, a);
            put(1, b);
            put(2, c);
            put(3, d);
            true
        }
    }
}

/// The area to read blocks in, when the cell `list` follows `prev` at the block stride and the
/// block ahead lies in one of the areas and passes the probe.
#[inline(always)]
fn ahead<const KIND: u8, const ASC: bool>(areas: &CellAreas, list: u64) -> Option<(u64, u64)> {
    let base = block_base::<ASC>(list);
    areas.holding(base).filter(|_| probe::<KIND, ASC>(base))
}

/// Whether the second block ahead of the cell `list` passes the probe: a run of two blocks
/// repays the call that reads them.
#[inline(always)]
fn far_ahead<const KIND: u8, const ASC: bool>(areas: &CellAreas, list: u64) -> bool {
    let next = block_next::<ASC>(block_base::<ASC>(list));
    ahead::<KIND, ASC>(areas, next).is_some()
}

/// Consume whole blocks from `run.list` inside the area `[low, high)` while probes succeed.
///
/// # Safety
/// `run.list` is a cell of the running process whose block at `block_base` lies inside the
/// initialized heap area; `run.room >= 8` and `run.ticks != 0`. When `KIND` stores, `run.out`
/// has room for `run.room` output cells.
#[inline(always)]
unsafe fn blocks<const KIND: u8, const ASC: bool, B: BlockOps>(
    run: &mut Run,
    (low, high): (u64, u64),
) {
    let last = high - low - BLOCK_BYTES;
    let mut base = block_base::<ASC>(run.list);
    let whole = (run.room / BLOCK).min(run.ticks);
    let mut left = whole;
    let mut out = run.out;
    loop {
        // SAFETY: the block is inside the area; its first cell is `run.list` or was linked to
        // by the previous block's last cell; `left` blocks of output remain.
        if !unsafe { B::block::<KIND, ASC>(base, out) } {
            break;
        }
        left -= 1;
        out = out.wrapping_add(BLOCK * width(KIND));
        base = block_base::<ASC>(block_next::<ASC>(base));
        if left == 0 || base.wrapping_sub(low) > last || !probe::<KIND, ASC>(base) {
            break;
        }
    }
    let done = whole - left;
    run.list = if ASC {
        base + 1
    } else {
        base.wrapping_add(BLOCK_BYTES - 15)
    };
    run.out = out;
    run.room -= BLOCK * done;
    run.ticks -= done;
}

/// Consume at most `MOST` cells one at a time. Returns the last one and whether the run ended.
///
/// # Safety
/// As [`drive`].
#[inline(always)]
unsafe fn singles<const KIND: u8, const MOST: usize>(run: &mut Run, mut prev: u64) -> (u64, bool) {
    let most = MOST.min(run.room).min(run.ticks);
    let mut left = most;
    let mut ended = left == 0;
    while left != 0 {
        if run.list & 2 != 0 {
            ended = true;
            break;
        }
        let head = word(run.list - 1);
        if byte_heads(KIND) && head & !0xff0 != 0xf {
            ended = true;
            break;
        }
        if KIND == STORE_BYTES {
            // SAFETY: `left <= room`, so the output holds this byte.
            unsafe { run.out.write((head >> 4 & 0xff) as u8) };
        }
        if KIND == REVERSE {
            // SAFETY: `left <= room`, so the output holds this cell.
            unsafe { put_reversed(run.out, head) };
        }
        run.out = run.out.wrapping_add(width(KIND));
        prev = run.list;
        run.list = word(run.list + 7);
        left -= 1;
    }
    run.room -= most - left;
    run.ticks -= most - left;
    (prev, ended)
}

/// Blocks where the probe finds them and single cells elsewhere, to the end of the run.
///
/// # Safety
/// As [`drive`].
#[inline(always)]
unsafe fn long<const KIND: u8, B: BlockOps>(areas: &CellAreas, mut run: Run, mut prev: u64) -> Run {
    loop {
        if run.list & 2 == 0 && run.room >= BLOCK && run.ticks != 0 {
            match run.list.wrapping_sub(prev).cast_signed() {
                16 => {
                    if let Some(area) = ahead::<KIND, true>(areas, run.list) {
                        // SAFETY: the conditions just tested and the caller's contract.
                        unsafe { blocks::<KIND, true, B>(&mut run, area) };
                    }
                }
                -16 => {
                    if let Some(area) = ahead::<KIND, false>(areas, run.list) {
                        // SAFETY: the conditions just tested and the caller's contract.
                        unsafe { blocks::<KIND, false, B>(&mut run, area) };
                    }
                }
                _ => {}
            }
        }
        // A failed probe or block means the run breaks within the next eight cells.
        // SAFETY: the caller's contract.
        let (last, ended) = unsafe { singles::<KIND, BLOCK>(&mut run, prev) };
        if ended {
            return run;
        }
        prev = last;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline(never)]
unsafe fn long_avx2<const KIND: u8>(areas: &CellAreas, run: &mut Run, prev: u64) {
    // SAFETY: the caller's contract is that of `long`.
    unsafe { *run = long::<KIND, Avx2>(areas, *run, prev) }
}

#[inline(never)]
unsafe fn long_portable<const KIND: u8>(areas: &CellAreas, run: &mut Run, prev: u64) {
    // SAFETY: the caller's contract is that of `long`.
    unsafe { *run = long::<KIND, Portable>(areas, *run, prev) }
}

/// Consume cells from `run.list`, whose predecessor in the list is `prev` (0: none). Runs of a
/// few cells finish inline; [`long`] continues the others with the implementation of this CPU,
/// chosen as the JIT chooses its instructions.
///
/// # Safety
/// `run.list` is a list term of the running process and `prev` 0 or the cell linking to it.
/// When `KIND` stores, `run.out` has room for `run.room` output cells; for `REVERSE` the cell
/// below `run.out` is the tail of the first one written.
#[inline(always)]
unsafe fn drive<const KIND: u8>(areas: impl Fn() -> CellAreas, run: &mut Run, prev: u64) {
    // Most lists are short: the first cells go without a look ahead.
    let mut few = *run;
    // SAFETY: the caller's contract.
    let (mut prev, ended) = unsafe { singles::<KIND, { 2 * BLOCK }>(&mut few, prev) };
    if ended || few.list & 2 != 0 {
        *run = few;
        return;
    }
    let blocks = match few.list.wrapping_sub(prev).cast_signed() {
        16 => far_ahead::<KIND, true>(&areas(), few.list),
        -16 => far_ahead::<KIND, false>(&areas(), few.list),
        _ => false,
    };
    if !blocks {
        // SAFETY: the caller's contract.
        let (last, ended) = unsafe { singles::<KIND, { 2 * BLOCK }>(&mut few, prev) };
        if ended || few.list & 2 != 0 {
            *run = few;
            return;
        }
        prev = last;
    }
    *run = few;
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 is present; the caller's contract is that of `long`.
        return unsafe { long_avx2::<KIND>(&areas(), run, prev) };
    }
    // SAFETY: the caller's contract is that of `long`.
    unsafe { long_portable::<KIND>(&areas(), run, prev) }
}

/// Consume the byte-headed cells from `*list`, the tail of the cell `prev`, for at most `ticks`
/// ticks (one per cell followed singly, one per block of eight) and `cells` cells. Returns the
/// cells and ticks used; `*list` is the first cell not consumed or the final tail.
///
/// Contract: `*list` is a list term reached by the running process and `areas`
/// gives the current areas, read only when a block may follow.
#[inline(always)]
pub fn count_byte_run(
    areas: impl Fn() -> CellAreas,
    prev: Term,
    list: &mut Term,
    cells: usize,
    ticks: usize,
) -> (usize, usize) {
    let mut run = Run {
        list: list.0,
        out: std::ptr::null_mut(),
        room: cells,
        ticks,
    };
    // SAFETY: `*list` is a live list term linked from `prev`; counting writes nothing.
    unsafe { drive::<COUNT_BYTES>(areas, &mut run, prev.0) };
    *list = Term(run.list);
    (cells - run.room, ticks - run.ticks)
}

/// [`count_byte_run`] storing the bytes into `out`, at most `out.len()` cells.
#[inline(always)]
pub fn store_byte_run(
    areas: impl Fn() -> CellAreas,
    prev: Term,
    list: &mut Term,
    out: &mut [MaybeUninit<u8>],
    ticks: usize,
) -> (usize, usize) {
    let mut run = Run {
        list: list.0,
        out: out.as_mut_ptr().cast(),
        room: out.len(),
        ticks,
    };
    // SAFETY: `*list` is a live list term linked from `prev`; `out` is exclusively borrowed for
    // `out.len()` bytes.
    unsafe { drive::<STORE_BYTES>(areas, &mut run, prev.0) };
    *list = Term(run.list);
    (out.len() - run.room, ticks - run.ticks)
}

/// The cells of the list `list`, at most `limit`, and the first term not counted.
#[inline(always)]
pub fn count_cells(areas: impl Fn() -> CellAreas, list: Term, limit: usize) -> (usize, Term) {
    let mut run = Run {
        list: list.0,
        out: std::ptr::null_mut(),
        room: limit,
        ticks: usize::MAX,
    };
    // SAFETY: `list` is a live list term; counting writes nothing.
    unsafe { drive::<COUNT_CELLS>(areas, &mut run, 0) };
    (limit - run.room, Term(run.list))
}

/// Prepend the heads of the cons `list` to `tail` in cells written from `start` up to `end`.
/// Returns the end of the written cells, the first term not consumed and the new list.
///
/// Contract: `[start, end)` is an even number of writable words the running process allocated
/// and has not published; the areas do not reach into it.
#[inline(always)]
pub fn reverse_cells(
    areas: impl Fn() -> CellAreas,
    start: *mut u64,
    end: *mut u64,
    list: Term,
    tail: Term,
) -> (*mut u64, Term, Term) {
    // SAFETY: `start` begins a writable cell. The first cell links to `tail`; every later one
    // links to the cell below it.
    unsafe { put_cell(start as u64, word(list.0 - 1), tail.0) };
    let mut run = Run {
        list: word(list.0 + 7),
        out: start.wrapping_add(2).cast(),
        room: (end as usize - start as usize) / 16 - 1,
        ticks: usize::MAX,
    };
    // SAFETY: the run continues the live cons `list` and writes `room` cells below `end`,
    // disjoint from the source.
    unsafe { drive::<REVERSE>(areas, &mut run, list.0) };
    let top = run.out.cast::<u64>();
    (top, Term(run.list), Term(top as u64 - 15))
}

impl CellAreas {
    /// The part `young` of the collected young heap, the old heap `old` of a full sweep, and the
    /// newest heap fragment.
    pub(crate) fn from_space(young: (u64, u64), old: (u64, u64), fragment: (u64, u64)) -> Self {
        Self {
            young,
            old,
            fragment,
        }
    }
}

/// Move whole blocks of the list `list`, the tail of the source cell `prev`, to `top` when the
/// probe finds one. Returns the first list term not moved and the new top. The link of the last
/// moved cell names the new top; the caller stores the returned term there.
///
/// Contract: `list` is a list term in from-space, `areas` holds only from-space the collector
/// moves to `top`, and `top` has room for every live cell.
#[inline(always)]
pub(crate) fn move_run(areas: &CellAreas, prev: u64, list: u64, top: u64) -> (u64, u64) {
    match list.wrapping_sub(prev).cast_signed() {
        16 => try_move::<true>(areas, list, top),
        -16 => try_move::<false>(areas, list, top),
        _ => (list, top),
    }
}

#[inline(always)]
fn try_move<const ASC: bool>(areas: &CellAreas, list: u64, top: u64) -> (u64, u64) {
    let base = block_base::<ASC>(list);
    let Some(area) = areas.holding(base) else {
        return (list, top);
    };
    let last = if ASC { base + BLOCK_BYTES - 16 } else { base };
    if word(last + 8) != block_next::<ASC>(base) || word(last) & 3 != 3 {
        return (list, top);
    }
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 is present; the block at `base` is inside `area`.
        return unsafe { move_blocks_avx2::<ASC>(base, area, top) };
    }
    // SAFETY: the block at `base` is inside `area`.
    unsafe { move_blocks_portable::<ASC>(base, area, top) }
}

/// Move blocks from `base` while they verify and lie inside `[low, high)`.
///
/// # Safety
/// The block at `base` is in the from-space area `[low, high)`, which the collector owns, and
/// `top` has room for every live cell.
#[inline(always)]
unsafe fn move_blocks<const ASC: bool, B: BlockOps>(
    mut base: u64,
    (low, high): (u64, u64),
    mut top: u64,
) -> (u64, u64) {
    let last = high - low - BLOCK_BYTES;
    // SAFETY: each block is inside the area and only live cells move.
    while base.wrapping_sub(low) <= last && unsafe { B::move_block::<ASC>(base, top) } {
        top += BLOCK_BYTES;
        base = block_base::<ASC>(block_next::<ASC>(base));
    }
    let list = if ASC {
        base + 1
    } else {
        base.wrapping_add(BLOCK_BYTES - 15)
    };
    (list, top)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline(never)]
unsafe fn move_blocks_avx2<const ASC: bool>(base: u64, area: (u64, u64), top: u64) -> (u64, u64) {
    // SAFETY: the caller's contract is that of `move_blocks`.
    unsafe { move_blocks::<ASC, Avx2>(base, area, top) }
}

#[inline(never)]
unsafe fn move_blocks_portable<const ASC: bool>(
    base: u64,
    area: (u64, u64),
    top: u64,
) -> (u64, u64) {
    // SAFETY: the caller's contract is that of `move_blocks`.
    unsafe { move_blocks::<ASC, Portable>(base, area, top) }
}

#[cfg(test)]
mod tests;
