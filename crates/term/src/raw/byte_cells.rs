//! Bytes to the cells of a list.
//!
//! Both words of every cell are known before the first one is written: the cells lie one after
//! another, and each links to the one below it. So eight cells are made at a time.
//!
//! Speed deviation from erts (docs/runtime/byte-list-building.md): `erts_bin_bytes_to_list`
//! (erts/emulator/beam/binary.c) and `buf_to_intlist` (utils.c) write one cell a turn.

use crate::Term;

/// Bytes, and cells, of one block.
const BLOCK: usize = 8;

/// The list of the `size` bytes at `bytes` in front of `tail`, in the cells at `hp`. The last byte
/// is in the first cell.
///
/// Contract: `bytes` addresses `size` readable bytes and `hp` `2 * size` heap words the caller has
/// reserved.
// Port of erts/emulator/beam/binary.c:58-65 (erts_bin_bytes_to_list, bitoffs == 0), OTP-29.1.1.
#[inline(always)]
pub(crate) fn byte_cells(tail: Term, hp: usize, bytes: usize, size: usize) -> Term {
    if size >= 2 * BLOCK {
        return many_byte_cells(tail, hp, bytes, size);
    }
    single_byte_cells(tail, hp, bytes, size)
}

/// [`byte_cells`] one at a time, as erts does.
#[inline(always)]
fn single_byte_cells(mut tail: Term, hp: usize, bytes: usize, mut size: usize) -> Term {
    let mut hp = hp as *mut [u64; 2];
    let bytes = bytes as *const u8;
    while size != 0 {
        size -= 1;
        // SAFETY: `size` indexes the remaining readable bytes.
        let byte = unsafe { *bytes.wrapping_add(size) };
        let car = u64::from((u32::from(byte) << 4) | 0x0f);
        // SAFETY: the caller reserved one writable cell per byte.
        unsafe { hp.write([car, tail.0]) };
        // `make_list(hp) = (Uint)hp + TAG_PRIMARY_LIST` (erl_term.h:219).
        tail = Term((hp as u64).wrapping_add(1));
        hp = hp.wrapping_add(1);
    }
    tail
}

/// [`byte_cells`] of at least two blocks.
#[inline(never)]
fn many_byte_cells(tail: Term, hp: usize, bytes: usize, size: usize) -> Term {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2") {
        let (blocks, rest) = (size / BLOCK, size % BLOCK);
        let last = hp + 16 * BLOCK * blocks - 16;
        // SAFETY: the CPU has AVX2; the contract covers the last `blocks` blocks of bytes and as
        // many of cells.
        unsafe {
            blocks_avx2(
                tail,
                hp as *mut [u64; 2],
                (bytes + rest) as *const u8,
                blocks,
            )
        };
        return single_byte_cells(Term(last as u64 + 1), last + 16, bytes, rest);
    }
    single_byte_cells(tail, hp, bytes, size)
}

/// The cells of `blocks` blocks of bytes, the last byte first.
///
/// # Safety
/// `blocks` is not 0, `bytes` addresses that many readable blocks and `hp` as many blocks of
/// writable cells.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn blocks_avx2(tail: Term, hp: *mut [u64; 2], bytes: *const u8, blocks: usize) {
    use std::arch::x86_64::*;
    // `[head, tail, head, tail]`: the tags of two heads, and the tails of the first two cells.
    let tags = _mm256_set_epi64x(0, 0xf, 0, 0xf);
    let first = (hp as u64).wrapping_add(1).cast_signed();
    let mut tails = _mm256_set_epi64x(first, 0, first.wrapping_sub(16), 0);
    let two_cells = _mm256_set_epi64x(32, 0, 32, 0);
    // Picks the bytes `high` and `high - 1` of a block into the two heads.
    let pick = |high: i64| {
        let nothing = 0x80_80_80_80_80_80_80_80u64.cast_signed();
        let only = |byte: i64| nothing & !0xff | byte;
        _mm256_set_epi64x(nothing, only(high - 1), nothing, only(high))
    };
    let picks = [pick(7), pick(5), pick(3), pick(1)];
    let mut to = hp.cast::<__m256i>();
    for block in (0..blocks).rev() {
        // SAFETY: the contract: a readable block.
        let block = unsafe {
            bytes
                .wrapping_add(BLOCK * block)
                .cast::<i64>()
                .read_unaligned()
        };
        let block = _mm256_set1_epi64x(block);
        for pick in picks {
            let heads = _mm256_slli_epi64::<4>(_mm256_shuffle_epi8(block, pick));
            let cells = _mm256_or_si256(_mm256_or_si256(heads, tags), tails);
            // SAFETY: the contract: four pairs of writable cells for every block.
            unsafe { _mm256_storeu_si256(to, cells) };
            to = to.wrapping_add(1);
            tails = _mm256_add_epi64(tails, two_cells);
        }
    }
    // SAFETY: the first cell of the first block.
    unsafe { (*hp)[1] = tail.0 };
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn every_size_and_place() {
        let bytes: Vec<u8> = (0..200u8).map(|i| i.wrapping_mul(37)).collect();
        for tail in [Term::NIL, Term::small(300).unwrap()] {
            for size in 0..100 {
                for from in 0..9 {
                    let bytes = &bytes[from..from + size];
                    let mut words = vec![0u64; 2 * size + 4];
                    let start = 1 + from % 2;
                    let hp = words[start..].as_mut_ptr() as usize;
                    let base = hp as u64;
                    let list = byte_cells(tail, hp, bytes.as_ptr() as usize, size);
                    let mut expected = vec![0u64; 2 * size + 4];
                    let mut previous = tail.0;
                    for (i, &byte) in bytes.iter().rev().enumerate() {
                        expected[start + 2 * i] = u64::from(byte) << 4 | 0xf;
                        expected[start + 2 * i + 1] = previous;
                        previous = base + 16 * i as u64 + 1;
                    }
                    assert_eq!(words, expected, "{size} bytes");
                    assert_eq!(list.0, previous);
                }
            }
        }
    }
}
