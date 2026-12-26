//! The order of terms.
//!
//! [`erts_cmp_compound`](crate::raw::erts_cmp_compound) scans both terms for the first two elements
//! that are not the same word, as [`eq`](crate::eq) does. If both are small integers or atoms, they
//! decide; otherwise it continues in them. The elements that follow stay in registers, so there is
//! no work stack until elements follow at two levels at once. Then [`cmp_walk`] goes on.
// Port of erts/emulator/beam/utils.c (erts_cmp_compound), OTP-29.1.1.
mod number;
mod stack;

use crate::raw::{
    BinRef, PairEnds, WordPairs, boxed_header, boxed_word, cons_word, external_thing_node,
};
use crate::{
    ARITY, Atom, FLOAT, HEAP_BITS, REF, REF_THING_HEADER, Term, TermKind, global_atoms,
    is_magic_ref_thing_with_hdr, this_node,
};
pub use number::integer_magnitude_cmp;
use number::{float_cmp, number_cmp, sign2, sign3};
use stack::CmpStack;

/// Order of flatmap keys (`erts_cmp_flatmap_keys`), also the order of record fields.
// Port of erts/emulator/beam/erl_utils.h:267-271 (erts_cmp_flatmap_keys), OTP-29.1.1.
#[inline]
pub fn flat_key_cmp(a: Term, b: Term) -> isize {
    erts_cmp_flatmap_keys::<true>(a, b, a.as_atom().is_some() && b.as_atom().is_some())
}

/// Compare flatmap keys after checking whether both operands are atoms.
///
/// `MAY_BE_FLOAT` permits the inline float comparison when neither operand rules it out.
// Port of erts/emulator/beam/erl_utils.h:238-271 (erts_cmp_flatmap_keys), OTP-29.1.1.
#[inline(always)]
pub fn erts_cmp_flatmap_keys<const MAY_BE_FLOAT: bool>(
    a: Term,
    b: Term,
    both_atoms: bool,
) -> isize {
    if both_atoms {
        isize::try_from(a.bits().wrapping_sub(b.bits()).cast_signed()).unwrap()
    } else {
        cmp_nonatoms::<MAY_BE_FLOAT>(a, b, true)
    }
}

/// Compare Erlang terms in term order. Port of `utils.c:1654` (`erts_cmp`),
/// OTP-29.1.1, for the implemented term classes.
#[inline]
pub fn cmp(a: Term, b: Term) -> isize {
    // Port of erts/emulator/beam/erl_utils.h (erts_cmp), OTP-29.1.1: atoms and small integers
    // are compared inline; everything else goes to the out-of-line erts_cmp_compound.
    if let Some(x) = a.as_atom()
        && let Some(y) = b.as_atom()
    {
        return if a == b {
            0
        } else {
            global_atoms().cmp_atoms(x, y)
        };
    }
    cmp_nonatoms::<true>(a, b, false)
}
/// Compare Erlang terms using exact numeric ordering, including nested terms.
///
/// This is the ordering used by `erts_internal:cmp_term/2` and map keys.
// Port of erts/emulator/beam/erl_utils.h:238-262 (erts_cmp), OTP-29.1.1.
#[inline]
pub fn cmp_exact(a: Term, b: Term) -> isize {
    // Keep the same immediate path as cmp before constructing the compound work stack.
    if let Some(left) = a.as_atom()
        && let Some(right) = b.as_atom()
    {
        return global_atoms().cmp_atoms(left, right);
    }
    cmp_nonatoms::<true>(a, b, true)
}

// Port of erts/emulator/beam/erl_utils.h:242-262 (erts_cmp), OTP-29.1.1.
// The flatmap and term-order callers already tested the pair for atoms.
#[inline]
fn cmp_nonatoms<const MAY_BE_FLOAT: bool>(a: Term, b: Term, exact: bool) -> isize {
    if (a.bits() & b.bits() & 15) == 15 {
        return isize::try_from((a.bits() as i64 >> 4) - (b.bits() as i64 >> 4)).unwrap();
    }
    if MAY_BE_FLOAT
        && let Some(left) = a.float_value()
        && let Some(right) = b.float_value()
    {
        return float_cmp(left, right, exact);
    }
    cmp_compound(a, b, exact, false)
}

/// Compares compound terms. In equality mode, only the distinction from `Equal` matters.
#[inline(always)]
pub fn cmp_compound(a: Term, b: Term, exact: bool, eq_only: bool) -> isize {
    crate::raw::erts_cmp_compound(a, b, i32::from(exact), i32::from(eq_only))
}

/// The last two parameters of `erts_cmp_compound`, each 0 or 1, in one register.
#[derive(Clone, Copy)]
pub(crate) struct Mode(u32);

impl Mode {
    #[inline(always)]
    pub(crate) fn new(exact: u32, eq_only: u32) -> Self {
        debug_assert!(exact <= 1 && eq_only <= 1);
        Self(exact | eq_only << 1)
    }

    /// Integers are less than floats, whatever their values are.
    #[inline(always)]
    fn exact(self) -> bool {
        self.0 & 1 != 0
    }

    /// Only a zero tells something.
    #[inline(always)]
    fn eq_only(self) -> bool {
        self.0 & 2 != 0
    }

    #[inline(always)]
    fn set_exact(&mut self, exact: bool) {
        self.0 = self.0 & 2 | u32::from(exact);
    }

    #[inline(always)]
    fn with(self, at: isize) -> ModeAnd {
        ModeAnd(at << 2 | self.0 as isize)
    }
}

/// A [`Mode`] and the index of [`WordPairs`] in one register. With one more value alive
/// [`order_terms`] would save registers, and [`cmp_walk`] would get a parameter on the stack.
#[derive(Clone, Copy)]
struct ModeAnd(isize);

impl ModeAnd {
    #[inline(always)]
    fn mode(self) -> Mode {
        Mode(u32::from(self.0 & 1 != 0) | u32::from(self.0 & 2 != 0) << 1)
    }

    #[inline(always)]
    fn at(self) -> isize {
        self.0 >> 2
    }

    /// Whether the index is that of the last pair.
    #[inline(always)]
    fn is_last(self) -> bool {
        self.0 >= -4
    }
}

/// Two different words.
enum Pair<'h> {
    /// The first two of these words that are different terms decide.
    Words(WordPairs<'h>),
    /// The same, and the walk is at the first two that are not the same word.
    Cells(WordPairs<'h>),
    /// These two terms decide, which are not the same word.
    Last(Term, Term),
    /// The order.
    Settled(isize),
    /// Terms of other kinds, or of different kinds.
    Other,
}

/// The order of two small integers, or of two atoms, that are not the same.
// Port of erts/emulator/beam/utils.c:1723-1739 (erts_cmp_compound, tailrecur_ne), OTP-29.1.1.
#[inline(always)]
fn cmp_immediates(a: Term, b: Term) -> Option<isize> {
    if a.0 & b.0 & 15 == 15 {
        // The tags are the same.
        return Some(sign2(a.0.cast_signed(), b.0.cast_signed()));
    }
    let (a, b) = (a.as_atom()?, b.as_atom()?);
    Some(global_atoms().cmp_atoms(a, b))
}

/// Looks into two lists or two tuples.
// Port of erts/emulator/beam/utils.c:1827-1877 (erts_cmp_compound, TAG_PRIMARY_LIST and
// ARITYVAL), OTP-29.1.1.
#[inline(always)]
fn open_pair<'h>(mut a: Term, mut b: Term) -> Pair<'h> {
    if (a.0 ^ b.0) & 3 != 0 || a.is_immed() {
        return Pair::Other;
    }
    if a.0 & 3 == 1 {
        loop {
            if cons_word(a, 0) != cons_word(b, 0) {
                return Pair::Cells(WordPairs::of_cells(a, b));
            }
            (a, b) = (Term(cons_word(a, 1)), Term(cons_word(b, 1)));
            if a == b {
                return Pair::Settled(0);
            }
            // On to the next cells, as long as there are two.
            if (a.0 | b.0) & 2 != 0 {
                return Pair::Last(a, b);
            }
        }
    }
    let (header, other) = (boxed_word(a, 0), boxed_word(b, 0));
    if (header | other) & 63 != ARITY {
        return Pair::Other;
    }
    if header != other {
        // The arity is the upper part of the header.
        return Pair::Settled(sign2(header, other));
    }
    Pair::Words(WordPairs::of_boxed(a, b, 1, (header >> 6) as usize))
}

/// The order of two bitstrings that are objects of their own: by the bits that both have, then by
/// the size.
// Port of erts/emulator/beam/utils.c:2309-2336 (erts_cmp_compound, bitstrings), OTP-29.1.1.
#[inline(always)]
fn cmp_heap_bits(a: Term, b: Term) -> isize {
    let (a_size, b_size) = (boxed_word(a, 1), boxed_word(b, 1));
    let common = a_size.min(b_size);
    let mut data = WordPairs::of_boxed(a, b, 2, (common.wrapping_add(63) >> 6) as usize);
    if let Some((x, y)) = data.unlike() {
        // The first bit is the uppermost one of the first byte.
        let (x, y) = (u64::from_be(x.0), u64::from_be(y.0));
        if !data.is_last() || (x ^ y) >> (common.wrapping_neg() & 63) != 0 {
            return sign2(x, y);
        }
    }
    sign3(a_size, b_size)
}

/// The kinds of the headers of two boxed objects.
#[inline(always)]
fn boxed_kinds(a: Term, b: Term) -> Option<[u64; 2]> {
    let boxed = a.is_boxed() && b.is_boxed();
    boxed.then(|| [a, b].map(|term| boxed_word(term, 0) & 63))
}

#[inline(always)]
fn cmp_floats(a: Term, b: Term, mode: Mode) -> isize {
    let value = |term| f64::from_bits(boxed_word(term, 1));
    float_cmp(value(a), value(b), mode.exact())
}

/// The order of two terms that [`open_pair`] leaves, unless it is up to terms in them.
#[inline(always)]
fn cmp_leaves(a: Term, b: Term, mode: Mode) -> Option<isize> {
    match boxed_kinds(a, b) {
        Some([HEAP_BITS, HEAP_BITS]) => return Some(cmp_heap_bits(a, b)),
        Some([FLOAT, FLOAT]) => return Some(cmp_floats(a, b, mode)),
        _ => {}
    }
    let (kind, other) = (a.classify(), b.classify());
    if kind != other {
        return Some(kind as isize - other as isize);
    }
    match kind {
        TermKind::Map | TermKind::Record | TermKind::Fun => None,
        _ => Some(cmp_kind(kind, a, b, mode)),
    }
}

/// The order of two terms of one kind that have no terms in them.
#[inline(never)]
fn cmp_kind(kind: TermKind, a: Term, b: Term, mode: Mode) -> isize {
    match kind {
        TermKind::Number => number_cmp(a, b, mode.exact()),
        TermKind::Atom => global_atoms().cmp_atoms(a.as_atom().unwrap(), b.as_atom().unwrap()),
        TermKind::Pid => cmp_pids(a, b),
        TermKind::Port => cmp_ports(a, b),
        TermKind::Ref => cmp_refs(a, b),
        TermKind::Bitstring => {
            let headers = [a, b].map(|term| boxed_word(term, 0));
            if headers.map(|header| header & 63) == [HEAP_BITS; 2] {
                return cmp_heap_bits(a, b);
            }
            let bits = |term, header| BinRef::from_header(term, header);
            bits_cmp(bits(a, headers[0]), bits(b, headers[1]), mode.eq_only())
        }
        _ => unreachable!("not a term without terms: {kind:?}"),
    }
}

/// `CMP_NODES`: the nodes of two pids, ports or references, by the name, then the creation.
// Port of erts/emulator/beam/utils.c (CMP_NODES), OTP-29.1.1.
fn cmp_nodes(a: Term, b: Term) -> isize {
    let external = |term: Term| boxed_header(term).is_some_and(|header| header & 63 != REF);
    if external(a) && external(b) && boxed_word(a, 1) == boxed_word(b, 1) {
        // One entry of the table of nodes.
        return 0;
    }
    // `erts_this_node` or `external_thing_ptr(term)->node`.
    let node = |term: Term| -> (Atom, u32) {
        if external(term) {
            let node = external_thing_node(term);
            (node.sysname(), node.creation())
        } else {
            this_node()
        }
    };
    let ((a_name, a_creation), (b_name, b_creation)) = (node(a), node(b));
    if a_name != b_name {
        return global_atoms().cmp_atoms(a_name, b_name);
    }
    sign3(a_creation, b_creation)
}

// Port of erts/emulator/beam/utils.c (erts_cmp_compound, pid_common), OTP-29.1.1.
fn cmp_pids(a: Term, b: Term) -> isize {
    let (a_data, b_data) = (a.as_pid_data(), b.as_pid_data());
    if let (Some(a), Some(b)) = (a_data, b_data) {
        return sign3(a, b);
    }
    // The serial, then the number.
    let numbers = |term: Term| {
        let (number, serial) = term
            .as_pid()
            .unwrap_or_else(|| term.external_pid_number_serial());
        (serial, number)
    };
    let order = sign3(numbers(a), numbers(b));
    if order == 0 { cmp_nodes(a, b) } else { order }
}

// Port of erts/emulator/beam/utils.c (erts_cmp_compound, _TAG_IMMED1_PORT and
// EXTERNAL_PORT), OTP-29.1.1.
fn cmp_ports(a: Term, b: Term) -> isize {
    if let (Some(a), Some(b)) = (a.as_port(), b.as_port()) {
        return sign3(a, b);
    }
    let order = cmp_nodes(a, b);
    if order != 0 {
        return order;
    }
    let number = |term: Term| {
        term.as_port()
            .unwrap_or_else(|| term.external_port_number())
    };
    sign3(number(a), number(b))
}

/// References of one node by the last of the numbers that are different. Those that one of them
/// has not are zero.
// Port of erts/emulator/beam/utils.c (erts_cmp_compound, ref_common), OTP-29.1.1.
fn cmp_refs(a: Term, b: Term) -> isize {
    let headers = [a, b].map(|term| boxed_word(term, 0));
    let plain = |header, term| {
        header == REF_THING_HEADER && !is_magic_ref_thing_with_hdr(header, boxed_word(term, 1))
    };
    if plain(headers[0], a) && plain(headers[1], b) {
        // The third and the second number, then the first one, under it the same mark.
        let last = (boxed_word(a, 2), boxed_word(b, 2));
        if last.0 != last.1 {
            return sign2(last.0, last.1);
        }
        return sign3(boxed_word(a, 1), boxed_word(b, 1));
    }
    if headers.map(|header| header & 63) != [REF; 2] {
        let order = cmp_nodes(a, b);
        if order != 0 {
            return order;
        }
    }
    let numbers = |term: Term, header: u64| {
        if header & 63 == REF {
            term.internal_ref_numbers_n().0
        } else {
            term.external_ref_numbers_n().0
        }
    };
    let (a, b) = (numbers(a, headers[0]), numbers(b, headers[1]));
    match (0..a.len()).rev().find(|&i| a[i] != b[i]) {
        Some(i) => sign2(a[i], b[i]),
        None => 0,
    }
}

// Port of erts/emulator/beam/erl_bits.h:560 (erts_cmp_bits) and erl_bits.c:2293 (erts_cmp_bits__),
// OTP-29.1.1, as the bits-then-length order of erts_cmp_compound's bitstring case. The offsets
// belong to the compared bitstrings, including SUB_BITS views over a byte-aligned literal or
// reference binary.
fn bits_cmp(a: BinRef<'_>, b: BinRef<'_>, eq_only: bool) -> isize {
    let a_size = a.bit_len();
    let b_size = b.bit_len();
    if !eq_only || a_size == b_size {
        let order = crate::raw::erts_cmp_bits(a, b, a_size.min(b_size));
        if order != 0 {
            return order;
        }
    }
    sign3(a_size, b_size)
}

/// The body of `erts_cmp_compound`, as long as elements follow at one level only.
#[inline(always)]
pub(crate) fn order_terms(mut a: Term, mut b: Term, mode: Mode) -> isize {
    if a == b {
        return 0;
    }
    // The elements after the two terms.
    let WordPairs { mut ends, at } = WordPairs::NONE;
    let mut rest = mode.with(at);
    loop {
        // The first two unlike elements.
        let inner = match open_pair(a, b) {
            Pair::Words(mut words) => words.unlike().map(|pair| (pair, words)),
            Pair::Cells(cells) => Some((cells.here(), cells)),
            Pair::Last(x, y) => Some(((x, y), WordPairs::NONE)),
            Pair::Settled(0) => None,
            Pair::Settled(order) => return order,
            Pair::Other => return cmp_other(a, b, ends, rest),
        };
        let ((x, y), words) = match inner {
            Some(inner) => inner,
            None => {
                let mut pairs = WordPairs {
                    ends,
                    at: rest.at(),
                };
                let Some(pair) = pairs.next_unlike() else {
                    return 0;
                };
                rest = rest.mode().with(pairs.at);
                (pair, WordPairs::NONE)
            }
        };
        if let Some(order) = cmp_immediates(x, y) {
            return order;
        }
        if !words.is_last() {
            if !rest.is_last() {
                return cmp_walk(words.ends, words.at, ends, rest);
            }
            ends = words.ends;
            rest = rest.mode().with(words.at);
        }
        (a, b) = (x, y);
    }
}

/// The order of two terms that [`open_pair`] leaves, and of the elements after them. Like
/// [`order_terms`] it saves no registers, so the kinds that need some have functions of their own.
#[inline(never)]
fn cmp_other(a: Term, b: Term, ends: PairEnds<'_>, rest: ModeAnd) -> isize {
    match boxed_kinds(a, b) {
        Some([HEAP_BITS, HEAP_BITS]) => return cmp_bits_and(a, b, ends, rest),
        Some([FLOAT, FLOAT]) => {
            return match cmp_floats(a, b, rest.mode()) {
                0 => cmp_rest(ends, rest),
                order => order,
            };
        }
        _ => {}
    }
    let (kind, other) = (a.classify(), b.classify());
    if kind != other {
        return kind as isize - other as isize;
    }
    match kind {
        TermKind::Map | TermKind::Record | TermKind::Fun => cmp_inner(a, b, ends, rest),
        _ => cmp_kind_and(kind, a, b, ends, rest),
    }
}

/// [`cmp_heap_bits`], then the elements after them.
#[inline(never)]
fn cmp_bits_and(a: Term, b: Term, ends: PairEnds<'_>, rest: ModeAnd) -> isize {
    match cmp_heap_bits(a, b) {
        0 => cmp_rest(ends, rest),
        order => order,
    }
}

/// [`cmp_kind`], then the elements after them.
#[inline(never)]
fn cmp_kind_and(kind: TermKind, a: Term, b: Term, ends: PairEnds<'_>, rest: ModeAnd) -> isize {
    match cmp_kind(kind, a, b, rest.mode()) {
        0 => cmp_rest(ends, rest),
        order => order,
    }
}

/// The elements after two equal terms.
#[inline(never)]
fn cmp_rest(ends: PairEnds<'_>, rest: ModeAnd) -> isize {
    let mut pairs = WordPairs {
        ends,
        at: rest.at(),
    };
    match pairs.next_unlike() {
        Some(_) => {
            let after = WordPairs::NONE;
            cmp_walk(pairs.ends, pairs.at, after.ends, rest.mode().with(after.at))
        }
        None => 0,
    }
}

/// Goes on with a stack where the walk through two arrays is, and then after `after`.
#[inline(never)]
fn cmp_walk<'h>(ends: PairEnds<'h>, at: isize, after: PairEnds<'h>, after_at: ModeAnd) -> isize {
    let mut stack = CmpStack::new(after_at.mode());
    stack.push_rest(WordPairs {
        ends: after,
        at: after_at.at(),
    });
    let pairs = WordPairs { ends, at }.before();
    stack.walk(pairs.ends, pairs.at)
}

/// Goes on with a stack in two terms that have terms in them, and then after `rest`.
#[inline(never)]
fn cmp_inner(a: Term, b: Term, ends: PairEnds<'_>, rest: ModeAnd) -> isize {
    let mut stack = CmpStack::new(rest.mode());
    stack.push_rest(WordPairs {
        ends,
        at: rest.at(),
    });
    let order = stack.open(a, b);
    match stack.go_on(order) {
        Some(order) => order,
        None => stack.walk(WordPairs::NONE.ends, WordPairs::NONE.at),
    }
}

impl<'h> CmpStack<'h> {
    /// Compares the elements after these, and then what is on the stack.
    #[inline(never)]
    fn walk(&mut self, ends: PairEnds<'h>, at: isize) -> isize {
        let mut rest = WordPairs { ends, at };
        loop {
            let Some((mut a, mut b)) = rest.next_unlike() else {
                rest = match self.pop_rest() {
                    Some(words) => words,
                    None => match self.go_on(0) {
                        Some(order) => return order,
                        None => WordPairs::NONE,
                    },
                };
                continue;
            };
            // The first difference in these two, if it is not on the stack then.
            let order = loop {
                if let Some(order) = cmp_immediates(a, b) {
                    break order;
                }
                let words;
                ((a, b), words) = match open_pair(a, b) {
                    Pair::Words(mut words) => match words.unlike() {
                        Some(pair) => (pair, words),
                        None => break 0,
                    },
                    Pair::Cells(cells) => (cells.here(), cells),
                    Pair::Last(x, y) => ((x, y), WordPairs::NONE),
                    Pair::Settled(order) => break order,
                    Pair::Other => {
                        if let Some(order) = cmp_leaves(a, b, self.mode) {
                            break order;
                        }
                        self.push_rest(rest);
                        rest = WordPairs::NONE;
                        break self.open(a, b);
                    }
                };
                if !words.is_last() {
                    self.push_rest(rest);
                    rest = words;
                }
            };
            if order != 0 {
                if let Some(order) = self.go_on(order) {
                    return order;
                }
                rest = WordPairs::NONE;
            }
        }
    }
}
