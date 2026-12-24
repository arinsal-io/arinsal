//! Words of an ETS row that lookups without a lock load while a writer may store them
//! (docs/runtime/ets-lock-free-reads.md). Each word is loaded and stored with relaxed atomic
//! accesses, so the two are no data race; which values belong together is decided by the version
//! of the row.
//!
//! Contract of every function: the addresses are word-aligned and inside live blocks for `words`
//! words, a private block is used by the caller only, and the two blocks do not overlap.

use std::sync::atomic::{AtomicU64, Ordering};

#[inline(always)]
fn shared<'a>(word: *const u64) -> &'a AtomicU64 {
    // SAFETY: an aligned live word by the contract above, which is not accessed in another way
    // while threads share it.
    unsafe { AtomicU64::from_ptr(word.cast_mut()) }
}

/// Load one word of a shared row.
#[inline(always)]
pub fn load_shared_word(from: *const u64) -> u64 {
    shared(from).load(Ordering::Relaxed)
}

/// Store one word of a shared row.
#[inline(always)]
pub fn store_shared_word(to: *mut u64, value: u64) {
    shared(to).store(value, Ordering::Relaxed);
}

/// Copy `words` words of a shared row to a private block, or of a private block to a shared row.
/// The last steps may copy some words a second time.
#[inline(always)]
pub fn copy_shared_words(from: *const u64, to: *mut u64, words: usize) {
    let end = |block: usize| {
        (
            from.wrapping_add(words - block),
            to.wrapping_add(words - block),
        )
    };
    if words > 16 {
        // AVX moves twice as much with one instruction. Its instructions need a check first, since
        // the binary also runs on processors without it.
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx") {
            return copy_blocks(from, to, words, copy_16_avx);
        }
        copy_blocks(from, to, words, copy_16);
    } else if words > 8 {
        copy_8((from, to));
        copy_8(end(8));
    } else if words > 4 {
        copy_4((from, to));
        copy_4(end(4));
    } else if words > 2 {
        copy_2((from, to));
        copy_2(end(2));
    } else {
        for at in 0..words {
            store_shared_word(to.wrapping_add(at), load_shared_word(from.wrapping_add(at)));
        }
    }
}

/// Copy more than 16 words by blocks of 16, the last one up to the end of the words.
#[inline(always)]
fn copy_blocks(
    from: *const u64,
    to: *mut u64,
    words: usize,
    block: impl Fn((*const u64, *mut u64)),
) {
    let last = words - 16;
    let mut at = 0;
    while at < last {
        block((from.wrapping_add(at), to.wrapping_add(at)));
        at += 16;
    }
    block((from.wrapping_add(last), to.wrapping_add(last)));
}

/// `copy_shared_words` of a fixed number of words with vector registers. LLVM never joins atomic
/// accesses, so the instructions are written here, where the compiler sees neither a plain access
/// nor what the block does with the values.
///
/// What the block means in the memory model: it loads each word with relaxed atomic loads, one or
/// more, takes every byte from one of them, and stores the word in the same way. That covers a
/// processor that splits a vector access at any byte. No order between the accesses is needed
/// beyond that of the fences around the copy, which on both architectures hold for vector
/// registers too.
macro_rules! vector_copy {
    ($name:ident, [$($x86:literal),+], [$($arm:literal),+], $($reg:ident),+) => {
        #[inline(always)]
        fn $name((from, to): (*const u64, *mut u64)) {
            #[cfg(target_arch = "x86_64")]
            // SAFETY: by the contract above; the block changes only the words at `to` and its own
            // registers.
            unsafe {
                std::arch::asm!(
                    $($x86),+,
                    from = in(reg) from,
                    to = in(reg) to,
                    $($reg = out(xmm_reg) _,)+
                    options(nostack, preserves_flags),
                );
            }
            #[cfg(target_arch = "aarch64")]
            // SAFETY: as above.
            unsafe {
                std::arch::asm!(
                    $($arm),+,
                    from = in(reg) from,
                    to = in(reg) to,
                    $($reg = out(vreg) _,)+
                    options(nostack, preserves_flags),
                );
            }
        }
    };
}

vector_copy!(
    copy_2,
    ["movups {a}, [{from}]", "movups [{to}], {a}"],
    ["ldr {a:q}, [{from}]", "str {a:q}, [{to}]"],
    a
);

vector_copy!(
    copy_4,
    [
        "movups {a}, [{from}]",
        "movups {b}, [{from} + 16]",
        "movups [{to}], {a}",
        "movups [{to} + 16], {b}"
    ],
    ["ldp {a:q}, {b:q}, [{from}]", "stp {a:q}, {b:q}, [{to}]"],
    a,
    b
);

vector_copy!(
    copy_8,
    [
        "movups {a}, [{from}]",
        "movups {b}, [{from} + 16]",
        "movups {c}, [{from} + 32]",
        "movups {d}, [{from} + 48]",
        "movups [{to}], {a}",
        "movups [{to} + 16], {b}",
        "movups [{to} + 32], {c}",
        "movups [{to} + 48], {d}"
    ],
    [
        "ldp {a:q}, {b:q}, [{from}]",
        "ldp {c:q}, {d:q}, [{from}, #32]",
        "stp {a:q}, {b:q}, [{to}]",
        "stp {c:q}, {d:q}, [{to}, #32]"
    ],
    a,
    b,
    c,
    d
);

vector_copy!(
    copy_16,
    [
        "movups {a}, [{from}]",
        "movups {b}, [{from} + 16]",
        "movups {c}, [{from} + 32]",
        "movups {d}, [{from} + 48]",
        "movups {e}, [{from} + 64]",
        "movups {f}, [{from} + 80]",
        "movups {g}, [{from} + 96]",
        "movups {h}, [{from} + 112]",
        "movups [{to}], {a}",
        "movups [{to} + 16], {b}",
        "movups [{to} + 32], {c}",
        "movups [{to} + 48], {d}",
        "movups [{to} + 64], {e}",
        "movups [{to} + 80], {f}",
        "movups [{to} + 96], {g}",
        "movups [{to} + 112], {h}"
    ],
    [
        "ldp {a:q}, {b:q}, [{from}]",
        "ldp {c:q}, {d:q}, [{from}, #32]",
        "ldp {e:q}, {f:q}, [{from}, #64]",
        "ldp {g:q}, {h:q}, [{from}, #96]",
        "stp {a:q}, {b:q}, [{to}]",
        "stp {c:q}, {d:q}, [{to}, #32]",
        "stp {e:q}, {f:q}, [{to}, #64]",
        "stp {g:q}, {h:q}, [{to}, #96]"
    ],
    a,
    b,
    c,
    d,
    e,
    f,
    g,
    h
);

/// [`copy_16`] on a processor with AVX.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn copy_16_avx((from, to): (*const u64, *mut u64)) {
    // SAFETY: as in `vector_copy`; the caller checked for AVX.
    unsafe {
        std::arch::asm!(
            "vmovups {a:y}, [{from}]",
            "vmovups {b:y}, [{from} + 32]",
            "vmovups {c:y}, [{from} + 64]",
            "vmovups {d:y}, [{from} + 96]",
            "vmovups [{to}], {a:y}",
            "vmovups [{to} + 32], {b:y}",
            "vmovups [{to} + 64], {c:y}",
            "vmovups [{to} + 96], {d:y}",
            "vzeroupper",
            from = in(reg) from,
            to = in(reg) to,
            a = out(xmm_reg) _,
            b = out(xmm_reg) _,
            c = out(xmm_reg) _,
            d = out(xmm_reg) _,
            options(nostack, preserves_flags),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every length copies its words and no other, also with the blocks that this processor
    /// would not choose.
    #[test]
    fn exactly_the_words_are_copied() {
        type Copy = fn(*const u64, *mut u64, usize);
        let copies: [(usize, Copy); 2] = [
            (0, |from, to, words| copy_shared_words(from, to, words)),
            (17, |from, to, words| copy_blocks(from, to, words, copy_16)),
        ];
        for (least, copy) in copies {
            for words in least..150 {
                let from: Vec<u64> = (1..=words as u64)
                    .map(|word| word << 32 | !word & 0xffff)
                    .collect();
                let mut to = vec![u64::MAX; words + 2];
                copy(from.as_ptr(), to[1..].as_mut_ptr(), words);
                assert_eq!(to[1..=words], from[..]);
                assert_eq!((to[0], to[words + 1]), (u64::MAX, u64::MAX));
            }
        }
    }
}
