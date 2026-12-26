//! Runs of list cells that lie next to each other in the process heap.
//!
//! A list built by `[H | T]` descends through the heap one cell at a time and a list moved by
//! the collector ascends, so the next cells are usually at a known distance. Following `CDR`
//! costs one dependent load per cell. Here the link of the cell seven places ahead is read at
//! its predicted address first; when it is as predicted, the eight cells are read together and
//! every link verified. Otherwise, and for cells outside the process's own heaps (fragments,
//! literals), the next sixteen cells are followed one at a time as erts does.
//!
//! Speed deviation from erts (docs/runtime/byte-list-building.md): erl_iolist.c and
//! erl_bif_lists.c follow every `CDR`.

use crate::{ProcessHeap, Term};
use std::mem::MaybeUninit;

/// Cells of one block.
pub(crate) const BLOCK: usize = 8;
/// Cells followed singly before the first look ahead.
const FEW: usize = 2 * BLOCK;
/// Cells `lists:reverse` follows singly before the first look ahead.
pub const FEW_REVERSED: usize = FEW + 1;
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

    /// The part `young` of the collected young heap and the old heap `old` of a full sweep.
    pub(crate) fn from_space(young: (u64, u64), old: (u64, u64)) -> Self {
        Self {
            young,
            old,
            fragment: (0, 0),
        }
    }
}

/// Finds the area of the running process that holds a whole block.
pub trait BlockAreas: Copy {
    /// The area holding the `bytes` bytes at `base`.
    fn holding(self, base: u64, bytes: u64) -> Option<(u64, u64)>;
}

/// The first of `areas` that holds the `bytes` bytes at `base`.
#[inline(always)]
fn holding<const N: usize>(
    base: u64,
    bytes: u64,
    areas: [&dyn Fn() -> (u64, u64); N],
) -> Option<(u64, u64)> {
    areas
        .into_iter()
        .map(|area| area())
        .find(|&(start, end)| start <= base && base.wrapping_add(bytes) <= end)
}

impl BlockAreas for &CellAreas {
    #[inline(always)]
    fn holding(self, base: u64, bytes: u64) -> Option<(u64, u64)> {
        holding(
            base,
            bytes,
            [&|| self.young, &|| self.old, &|| self.fragment],
        )
    }
}

/// The areas as they are now.
impl BlockAreas for &ProcessHeap {
    #[inline(always)]
    fn holding(self, base: u64, bytes: u64) -> Option<(u64, u64)> {
        let abi = &self.abi;
        holding(
            base,
            bytes,
            [
                &|| (abi.heap as u64, abi.htop as u64),
                &|| (abi.old_heap as u64, abi.old_htop as u64),
                &|| self.newest_fragment(),
            ],
        )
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
                unsafe { put_reversed(out as u64 + 16 * i as u64, head) };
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
    // SAFETY: the caller's contract.
    unsafe { (cell as *mut [u64; 2]).write([head, tail]) };
}

/// Write the cell `[head | the cell below out]` at `out`.
///
/// # Safety
/// `out` addresses two writable words.
#[inline(always)]
unsafe fn put_reversed(out: u64, head: u64) {
    // SAFETY: the caller's contract.
    unsafe { put_cell(out, head, out - 15) };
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

/// The distance from the cell `list` to the term it links to.
#[inline(always)]
fn link_distance(list: u64) -> i64 {
    word(list + 7).wrapping_sub(list).cast_signed()
}

/// Read blocks from the cell `list` inside the area `(low, high)`, at most `most`, while they
/// match and the probe finds the next one. Returns the blocks taken.
///
/// # Safety
/// `list` is a cell of the running process whose block at `block_base` lies inside the
/// initialized heap area, and `most != 0`. When `KIND` stores, `out` has room for the output of
/// `most` blocks.
#[inline(always)]
unsafe fn blocks<const KIND: u8, const ASC: bool, B: BlockOps>(
    list: u64,
    (low, high): (u64, u64),
    mut out: *mut u8,
    most: usize,
) -> usize {
    let last = high - low - BLOCK_BYTES;
    let mut base = block_base::<ASC>(list);
    let mut left = most;
    // SAFETY: the block is inside the area; its first cell is `list` or was linked to by the
    // previous block's last cell; `left` blocks of output remain.
    while unsafe { B::block::<KIND, ASC>(base, out) } {
        left -= 1;
        out = out.wrapping_add(BLOCK * width(KIND));
        base = block_base::<ASC>(block_next::<ASC>(base));
        if left == 0 || base.wrapping_sub(low) > last || !probe::<KIND, ASC>(base) {
            break;
        }
    }
    most - left
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline(never)]
unsafe fn blocks_avx2<const KIND: u8, const ASC: bool>(
    list: u64,
    area: (u64, u64),
    out: *mut u8,
    most: usize,
) -> usize {
    // SAFETY: the caller's contract is that of `blocks`.
    unsafe { blocks::<KIND, ASC, Avx2>(list, area, out, most) }
}

#[inline(never)]
unsafe fn blocks_portable<const KIND: u8, const ASC: bool>(
    list: u64,
    area: (u64, u64),
    out: *mut u8,
    most: usize,
) -> usize {
    // SAFETY: the caller's contract is that of `blocks`.
    unsafe { blocks::<KIND, ASC, Portable>(list, area, out, most) }
}

/// [`blocks`] with the implementation of this CPU, chosen as the JIT chooses its instructions.
///
/// # Safety
/// That of [`blocks`].
#[inline(always)]
unsafe fn blocks_of_this_cpu<const KIND: u8, const ASC: bool>(
    list: u64,
    area: (u64, u64),
    out: *mut u8,
    most: usize,
) -> usize {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 is present, and the caller's contract.
        return unsafe { blocks_avx2::<KIND, ASC>(list, area, out, most) };
    }
    // SAFETY: the caller's contract.
    unsafe { blocks_portable::<KIND, ASC>(list, area, out, most) }
}

/// The area to read blocks in from the cell `list` on when it holds two of them and the second
/// passes the probe: a run of two blocks repays the call that reads them.
#[inline(always)]
fn two_ahead<const KIND: u8, const ASC: bool>(
    areas: impl BlockAreas,
    list: u64,
) -> Option<(u64, u64)> {
    let first = block_base::<ASC>(list);
    let second = block_base::<ASC>(block_next::<ASC>(first));
    let area = areas.holding(if ASC { first } else { second }, 2 * BLOCK_BYTES)?;
    probe::<KIND, ASC>(second).then_some(area)
}

/// Whether there are [`two_ahead`] of the cell `list` in either direction, and room for them.
#[inline(always)]
fn blocks_ahead<const KIND: u8>(areas: impl BlockAreas, list: u64, room: usize) -> bool {
    room >= 2 * BLOCK
        && match link_distance(list) {
            16 => two_ahead::<KIND, true>(areas, list).is_some(),
            -16 => two_ahead::<KIND, false>(areas, list).is_some(),
            _ => false,
        }
}

/// Consume blocks from the cell `run.list` when there are [`two_ahead`].
///
/// # Safety
/// As [`drive`]; `run.list` is a cell, `run.room >= 2 * BLOCK` and `run.ticks != 0`.
#[inline(always)]
unsafe fn try_blocks<const KIND: u8, const ASC: bool>(areas: impl BlockAreas, run: &mut Run) {
    let Some(area) = two_ahead::<KIND, ASC>(areas, run.list) else {
        return;
    };
    let most = (run.room / BLOCK).min(run.ticks);
    // SAFETY: the block is inside `area` and the output holds `room` cells.
    let done = unsafe { blocks_of_this_cpu::<KIND, ASC>(run.list, area, run.out, most) };
    let bytes = done as u64 * BLOCK_BYTES;
    run.list = if ASC {
        run.list.wrapping_add(bytes)
    } else {
        run.list.wrapping_sub(bytes)
    };
    run.out = run.out.wrapping_add(done * BLOCK * width(KIND));
    run.room -= BLOCK * done;
    run.ticks -= done;
}

/// Consume at most `MOST` cells one at a time. Returns whether the run ended.
///
/// # Safety
/// As [`drive`].
#[inline(always)]
unsafe fn singles<const KIND: u8, const MOST: usize>(run: &mut Run) -> bool {
    let most = MOST.min(run.room).min(run.ticks);
    if KIND == REVERSE {
        let start = run.out.cast::<u64>();
        let end = start.wrapping_add(2 * most);
        let (top, list, _) = reverse_singly(start, end, Term(run.list), Term(start as u64 - 15));
        let done = (top as usize - start as usize) / 16;
        run.list = list.0;
        run.out = top.cast();
        run.room -= done;
        run.ticks -= done;
        return most == 0 || list.0 & 2 != 0;
    }
    let mut done = 0;
    'cells: {
        // Two cells a turn, for one test of the count.
        while done + 2 <= most {
            for _ in 0..2 {
                // SAFETY: `done < most <= room`.
                if !unsafe {
                    single::<KIND>(&mut run.list, run.out.wrapping_add(width(KIND) * done))
                } {
                    break 'cells;
                }
                done += 1;
            }
        }
        if done < most {
            // SAFETY: as above.
            let taken =
                unsafe { single::<KIND>(&mut run.list, run.out.wrapping_add(width(KIND) * done)) };
            done += usize::from(taken);
        }
    }
    run.out = run.out.wrapping_add(width(KIND) * done);
    run.room -= done;
    run.ticks -= done;
    done != most || most == 0 || run.list & 2 != 0
}

/// Consume the term `*list` if it is a cell whose head the run accepts.
///
/// # Safety
/// `*list` is a list term of the running process, and `out` has room for one byte when `KIND`
/// stores bytes.
#[inline(always)]
unsafe fn single<const KIND: u8>(list: &mut u64, out: *mut u8) -> bool {
    if *list & 2 != 0 {
        return false;
    }
    if KIND == STORE_BYTES {
        // The byte of a byte head, and more than a byte of every other term.
        let byte = word(*list - 1).wrapping_sub(0xf).rotate_right(4);
        if byte > 0xff {
            return false;
        }
        // SAFETY: the caller's contract.
        unsafe { out.write(byte.to_le_bytes()[0]) };
    } else if KIND == COUNT_BYTES && word(*list - 1) & !0xff0 != 0xf {
        return false;
    }
    *list = word(*list + 7);
    true
}

/// Continue the run at the cell `run.list` to its end: blocks where the probe finds them and
/// single cells elsewhere.
///
/// # Safety
/// As [`drive`].
#[inline(always)]
unsafe fn rest<const KIND: u8>(areas: impl BlockAreas, mut run: Run) -> Run {
    loop {
        if run.room >= 2 * BLOCK && run.ticks != 0 {
            match link_distance(run.list) {
                // SAFETY: the conditions just tested and the caller's contract.
                16 => unsafe { try_blocks::<KIND, true>(areas, &mut run) },
                // SAFETY: as above.
                -16 => unsafe { try_blocks::<KIND, false>(areas, &mut run) },
                _ => {}
            }
        }
        // A failed probe means that the run breaks within the next two blocks.
        // SAFETY: the caller's contract.
        if unsafe { singles::<KIND, FEW>(&mut run) } {
            return run;
        }
    }
}

/// [`rest`] apart from a caller that keeps its variables in registers. The list goes in and out
/// by value: every load of the run waits for it, and a pass through memory would add to that.
#[inline(never)]
unsafe fn rest_apart<const KIND: u8>(areas: impl BlockAreas, list: u64, run: &mut Run) -> u64 {
    // SAFETY: the caller's contract is that of `rest`.
    *run = unsafe { rest::<KIND>(areas, Run { list, ..*run }) };
    run.list
}

/// Consume cells from `run.list`. Most lists are short: the first cells go without a look
/// ahead, and only a longer run pays for a call.
///
/// # Safety
/// `run.list` is a list term of the running process. When `KIND` stores, `run.out` has room for
/// `run.room` output cells; for `REVERSE` the cell below `run.out` is the tail of the first one
/// written.
#[inline(always)]
unsafe fn drive<const KIND: u8>(areas: impl BlockAreas, run: &mut Run) {
    let mut few = *run;
    loop {
        // SAFETY: the caller's contract.
        if unsafe { singles::<KIND, FEW>(&mut few) } {
            *run = few;
            return;
        }
        if blocks_ahead::<KIND>(areas, few.list, few.room) {
            break;
        }
    }
    *run = few;
    // SAFETY: the caller's contract.
    run.list = unsafe { rest_apart::<KIND>(areas, few.list, run) };
}

/// Consume the byte-headed cells from `*list` for at most `cells` cells and `ticks` ticks: one
/// per cell followed singly and one per block of eight. Returns the cells and ticks used;
/// `*list` is the first cell not consumed or the final tail.
///
/// Contract: `*list` is a list term reached by the running process and `areas`
/// gives the current areas, read only when a block may follow.
#[inline(always)]
pub fn count_byte_run(
    areas: impl BlockAreas,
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
    // SAFETY: `*list` is a live list term; counting writes nothing.
    unsafe { drive::<COUNT_BYTES>(areas, &mut run) };
    *list = Term(run.list);
    (cells - run.room, ticks - run.ticks)
}

/// [`count_byte_run`] storing the bytes into `out`, at most `out.len()` cells.
#[inline(always)]
pub fn store_byte_run(
    areas: impl BlockAreas,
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
    // SAFETY: `*list` is a live list term; `out` is exclusively borrowed for
    // `out.len()` bytes.
    unsafe { drive::<STORE_BYTES>(areas, &mut run) };
    *list = Term(run.list);
    (out.len() - run.room, ticks - run.ticks)
}

/// The cells of the list `list`, at most `limit`, and the first term not counted.
#[inline(always)]
pub fn count_cells(areas: impl BlockAreas, list: Term, limit: usize) -> (usize, Term) {
    let mut run = Run {
        list: list.0,
        out: std::ptr::null_mut(),
        room: limit,
        ticks: usize::MAX,
    };
    // SAFETY: `list` is a live list term; counting writes nothing.
    unsafe { drive::<COUNT_CELLS>(areas, &mut run) };
    (limit - run.room, Term(run.list))
}

/// Prepend the heads of `list` to `tail` one cell at a time in cells written from
/// `start` up to `end`. Returns the end of the written cells, the first term not consumed and
/// the new list.
///
/// Contract: the running process allocated `[start, end)` and has not published it. A cell is
/// written while its start is below `end`: when the number of words is odd, the word at `end`
/// is writable as well.
// Port of erts/emulator/beam/erl_bif_lists.c (lists_reverse_onheap, the loop), OTP-29.1.1.
#[inline(always)]
pub fn reverse_singly(
    start: *mut u64,
    end: *mut u64,
    list: Term,
    tail: Term,
) -> (*mut u64, Term, Term) {
    let (mut top, end, mut list) = (start as u64, end as u64, list.0);
    if list & 2 != 0 || top >= end {
        return (start, Term(list), tail);
    }
    // SAFETY: `top` is below `end`, so the cell is writable.
    unsafe { put_cell(top, word(list - 1), tail.0) };
    list = word(list + 7);
    top += 16;
    // Two cells a turn, for one test of the end.
    while list & 2 == 0 && top + 32 <= end {
        // SAFETY: two cells are writable at `top`.
        unsafe { put_reversed(top, word(list - 1)) };
        list = word(list + 7);
        if list & 2 != 0 {
            return ((top + 16) as *mut u64, Term(list), Term(top + 1));
        }
        // SAFETY: as above.
        unsafe { put_reversed(top + 16, word(list - 1)) };
        list = word(list + 7);
        top += 32;
    }
    if list & 2 == 0 && top < end {
        // SAFETY: the last cell is writable.
        unsafe { put_reversed(top, word(list - 1)) };
        list = word(list + 7);
        top += 16;
    }
    (top as *mut u64, Term(list), Term(top - 15))
}

/// Whether [`reverse_rest`] would read blocks from the cons `list` on, with room for `cells`.
#[inline(always)]
pub fn reverse_ahead(areas: impl BlockAreas, list: Term, cells: usize) -> bool {
    blocks_ahead::<REVERSE>(areas, list.0, cells)
}

/// Continue [`reverse_singly`], which wrote the cell below `top`, at the cons `list` up to
/// `end`; the results are the same.
///
/// Contract: that of [`reverse_singly`], and the areas do not reach into `[top, end)` nor to the
/// word at an odd `end`.
#[inline(always)]
pub fn reverse_rest(
    areas: impl BlockAreas,
    top: *mut u64,
    end: *mut u64,
    list: Term,
) -> (*mut u64, Term, Term) {
    let run = Run {
        list: list.0,
        out: top.cast(),
        // Rounded up: a cell that starts one word below `end` counts.
        room: (end as usize - top as usize + 8) / 16,
        ticks: usize::MAX,
    };
    // SAFETY: the run continues at the live cons `list` and writes the `room` cells that start
    // below `end`, disjoint from the source.
    let run = unsafe { rest::<REVERSE>(areas, run) };
    let top = run.out.cast::<u64>();
    (top, Term(run.list), Term(top as u64 - 15))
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
    let Some(area) = areas.holding(base, BLOCK_BYTES) else {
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
