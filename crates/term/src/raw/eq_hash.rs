//! The `eq` entry the JIT calls and the continuation helpers shared by `eq` and `make_hash2`.
//!
//! Port of erts/emulator/beam/utils.c (`eq`) and erl_term_hashing.c (`make_hash2` array continuation), OTP-29.1.1.

use super::boxed::boxed_word;
use super::erl_map::HashMapNode;
use super::word_stack::WordStack;
use crate::cmp::Mode;
use crate::{Header, Term};
use std::marker::PhantomData;

/// `int eq(Eterm a, Eterm b)`: non-zero when the terms are exactly equal. BeamAsm calls this
/// symbol directly after its inline `is_same` / both-immediate tests, as erts' JIT calls utils.c.
// Port of erts/emulator/beam/utils.c:1125-1530 (eq), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn eq(a: Term, b: Term) -> i32 {
    crate::eq::eq_terms(a, b)
}

/// `Sint erts_cmp_compound(Eterm a, Eterm b, int exact, int eq_only)`: the order of two terms, for
/// generated code and the runtime alike. In equality mode only a zero tells something.
// Port of erts/emulator/beam/utils.c:1658 (erts_cmp_compound), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_cmp_compound(a: Term, b: Term, exact: i32, eq_only: i32) -> isize {
    crate::cmp::order_terms(
        a,
        b,
        Mode::new(exact.cast_unsigned(), eq_only.cast_unsigned()),
    )
}

/// The rests of two arrays from `eq`'s stack.
// Port of erts/emulator/beam/utils.c:1511-1519 (eq, pop_next), OTP-29.1.1.
#[inline(always)]
pub(crate) fn eq_array_words<'a>(left: u64, right: u64, count: usize) -> (&'a [u64], &'a [u64]) {
    // SAFETY: eq saves the suffixes of two live term arrays of one length, which cannot move
    // during the walk.
    let suffix = |words: u64| unsafe { std::slice::from_raw_parts(words as *const u64, count) };
    (suffix(left), suffix(right))
}

/// The ends of two arrays of one length. Two words, so that a function gets them in registers.
#[derive(Clone, Copy)]
pub(crate) struct PairEnds<'h> {
    left: *const u64,
    right: *const u64,
    heap: PhantomData<&'h [u64]>,
}

/// Two arrays of one length, walked together. The parts are visible because a function gets three
/// words in registers only as parameters of their own.
#[derive(Clone, Copy)]
pub(crate) struct WordPairs<'h> {
    pub(crate) ends: PairEnds<'h>,
    /// The index of the pair where the walk is, from the ends: -1 at the last pair, 0 behind it.
    pub(crate) at: isize,
}

impl<'h> WordPairs<'h> {
    /// No pairs, or none after the last one.
    pub(crate) const NONE: Self = Self {
        ends: PairEnds {
            left: std::ptr::null(),
            right: std::ptr::null(),
            heap: PhantomData,
        },
        at: -1,
    };

    /// At the first of `len` words of two live boxed objects, from word `first`. Both layouts
    /// have them.
    #[inline(always)]
    pub(crate) fn of_boxed(a: Term, b: Term, first: usize, len: usize) -> Self {
        let end = |term: Term| {
            let bytes = |words: usize| (words as u64).wrapping_mul(size_of::<u64>() as u64);
            term.0
                .wrapping_add(bytes(len))
                .wrapping_add(bytes(first))
                .wrapping_sub(2) as *const u64
        };
        Self {
            ends: PairEnds {
                left: end(a),
                right: end(b),
                heap: PhantomData,
            },
            at: -len.cast_signed(),
        }
    }

    /// At the heads of two live list cells.
    #[inline(always)]
    pub(crate) fn of_cells(a: Term, b: Term) -> Self {
        debug_assert!(a.0 & 3 == 1 && b.0 & 3 == 1);
        // The same addresses with the tag of a boxed object.
        let ends = Self::of_boxed(Term(a.0 + 1), Term(b.0 + 1), 0, 2).ends;
        Self { ends, at: -2 }
    }

    /// Whether no pair follows.
    #[inline(always)]
    pub(crate) fn is_last(&self) -> bool {
        self.at == -1
    }

    /// The pair where the walk is, which is not behind the last one.
    #[inline(always)]
    pub(crate) fn here(&self) -> (Term, Term) {
        debug_assert!(self.at < 0);
        // `at` is the negated distance to the end of two arrays of live words.
        let word = |end: *const u64| Term(super::load_at(end.wrapping_offset(self.at)));
        (word(self.ends.left), word(self.ends.right))
    }

    /// Goes on, if need be, to a pair of different words.
    // Port of erts/emulator/beam/utils.c (eq, label term_array), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn unlike(&mut self) -> Option<(Term, Term)> {
        if self.at == 0 {
            return None;
        }
        loop {
            let (left, right) = self.here();
            if left != right {
                return Some((left, right));
            }
            self.at += 1;
            if self.at == 0 {
                return None;
            }
        }
    }

    /// Goes on to the next pair of different words after this one.
    #[inline(always)]
    pub(crate) fn next_unlike(&mut self) -> Option<(Term, Term)> {
        self.at += 1;
        self.unlike()
    }

    /// At the first pair of two arrays of one length.
    #[inline(always)]
    pub(crate) fn of_slices(left: &'h [u64], right: &'h [u64]) -> Self {
        debug_assert_eq!(left.len(), right.len());
        Self {
            ends: PairEnds {
                left: left.as_ptr_range().end,
                right: right.as_ptr_range().end,
                heap: PhantomData,
            },
            at: -left.len().cast_signed(),
        }
    }

    /// Before the pair where the walk is, which is then the next one.
    #[inline(always)]
    pub(crate) fn before(self) -> Self {
        Self {
            at: self.at - 1,
            ..self
        }
    }

    /// The words for a stack. The last one is an address, which is even.
    #[inline(always)]
    pub(crate) fn to_words(self) -> [u64; 3] {
        let at = self.at.cast_unsigned() as u64;
        [at, self.ends.right as u64, self.ends.left as u64]
    }

    /// The pairs with these words, in the order in which a stack returns them.
    #[inline(always)]
    pub(crate) fn from_words([left, right, at]: [u64; 3]) -> Self {
        let ends = PairEnds {
            left: left as *const u64,
            right: right as *const u64,
            heap: PhantomData,
        };
        let at = isize::try_from(at.cast_signed()).unwrap();
        Self { ends, at }
    }

    /// `WSTACK_PUSH3` of the pairs that follow.
    #[inline(always)]
    pub(crate) fn push(self, stack: &mut WordStack<'_>) {
        let [at, right, left] = self.to_words();
        stack.push3(at, right, left);
    }

    /// The pairs of the last [`push`](Self::push), on a stack that holds nothing else.
    // Port of erts/emulator/beam/utils.c (eq, label pop_next), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn pop(stack: &mut WordStack<'_>) -> Option<Self> {
        let left = stack.pop()?;
        Some(Self::from_words([left, stack.pop_word(), stack.pop_word()]))
    }
}

/// `(half + other) * 5`, the end of `IHASH_MIX_ALPHA` and `IHASH_MIX_BETA`. Each mix waits for
/// `other`, the result of the one before, so the length of a hash is the time from `other` to the
/// result. The compiler would move the constant in `half` behind the multiplication, into that
/// path.
// Port of erts/emulator/beam/erl_term_hashing.c (IHASH_MIX_ALPHA, IHASH_MIX_BETA), OTP-29.1.1.
#[inline(always)]
pub(crate) fn ihash_mix_end(half: u64, other: u64) -> u64 {
    let mixed: u64;
    // SAFETY: two instructions on registers; no memory, stack or flags are assumed or kept.
    unsafe {
        core::arch::asm!(
            #[cfg(target_arch = "x86_64")]
            "add {mixed}, {other}",
            #[cfg(target_arch = "x86_64")]
            "lea {mixed}, [{mixed} + {mixed} * 4]",
            #[cfg(target_arch = "aarch64")]
            "add {mixed}, {mixed}, {other}",
            #[cfg(target_arch = "aarch64")]
            "add {mixed}, {mixed}, {mixed}, lsl #2",
            mixed = inlateout(reg) half => mixed,
            other = in(reg) other,
            options(pure, nomem, nostack),
        );
    }
    mixed
}

/// The keys tuple and the values of two small maps, if they have the same size.
// Port of erts/emulator/beam/utils.c:1446-1486 (eq, MAP_SUBTAG, flatmaps), OTP-29.1.1.
#[inline(always)]
pub(crate) fn flatmap_pairs<'h>(left: Term, right: Term) -> Option<WordPairs<'h>> {
    let size = boxed_word(left, 1);
    (boxed_word(right, 1) == size)
        .then(|| WordPairs::of_boxed(left, right, 2, usize::try_from(size).unwrap() + 1))
}

/// The children of two nodes of large maps, if the maps have the same size.
// Port of erts/emulator/beam/utils.c:1446-1486 (eq, MAP_SUBTAG, hashmaps), OTP-29.1.1.
#[inline(always)]
pub(crate) fn hashmap_pairs<'h>(left: Term, right: Term, header: Header) -> Option<WordPairs<'h>> {
    let a = HashMapNode::from_header(left, header);
    let b = HashMapNode::from_header(right, header);
    if a.map_size() != b.map_size() {
        return None;
    }
    let range = a.child_range();
    Some(WordPairs::of_boxed(left, right, range.start, range.len()))
}
