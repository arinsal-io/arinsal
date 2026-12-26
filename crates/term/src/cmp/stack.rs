//! The stack of a comparison, and the steps of the comparison of two maps, for which the result of
//! a comparison inside of them is not the end.
// Port of erts/emulator/beam/utils.c (erts_cmp_compound, compare_flatmap_atom_keys), OTP-29.1.1.

use super::number::sign3;
use super::{Mode, cmp_immediates};
use crate::raw::{
    WordPairs, boxed_word, boxed_words_at, cons_words, eq_array_words, flatmap_pairs, fun_view,
    hashmap_iterator_init, hashmap_iterator_next, record_view,
};
use crate::stack::WStack;
use crate::{Atom, FUN, FunRef, MAP, MAP_HEADER_FLATMAP, Term, global_atoms};

/// The state of the comparison of the values of two small maps, or of two large maps.
// Port of erts/emulator/beam/utils.c:1661-1671 (cmp_map_state), OTP-29.1.1.
struct MapState<'h> {
    /// `wstack_rollback`: the number of words on the stack below a comparison in the maps.
    rollback: usize,
    /// `min_key`: where the least of the keys is that make the maps different, if there is one.
    min_key: Option<&'h u64>,
    /// `cmp_res`: the order by that key.
    order: isize,
    /// Of large maps.
    was_exact: bool,
    /// `atom_keys`: of small maps, from the one in question.
    keys: &'h [u64],
    /// `ap` and `bp`. The values for these keys, or the key and the value of an entry of large
    /// maps, and nothing after the last one.
    left: &'h [u64],
    right: &'h [u64],
}

impl<'h> MapState<'h> {
    fn new(was_exact: bool, keys: &'h [u64], left: &'h [u64], right: &'h [u64]) -> Self {
        Self {
            rollback: 0,
            min_key: None,
            order: 0,
            was_exact,
            keys,
            left,
            right,
        }
    }

    /// Goes to the values of an atom that have to be compared on the stack, if there are such.
    // Port of erts/emulator/beam/utils.c (erts_cmp_compound, FLATMAP_ATOM_VALUES), OTP-29.1.1.
    #[inline(always)]
    fn next_atom_values(&mut self) -> bool {
        while let ([key, keys @ ..], [a, left @ ..], [b, right @ ..]) =
            (self.keys, self.left, self.right)
        {
            if a != b
                && self
                    .min_key
                    .is_none_or(|min| cmp_atom_terms(Term(*key), Term(*min)) < 0)
            {
                match cmp_immediates(Term(*a), Term(*b)) {
                    Some(order) => (self.min_key, self.order) = (Some(key), order),
                    None => return true,
                }
            }
            (self.keys, self.left, self.right) = (keys, left, right);
        }
        false
    }

    /// The key of the left entry makes the maps different, or that of the right one.
    fn set_min_key(&mut self, order: isize) {
        let entry = if order < 0 { self.left } else { self.right };
        (self.min_key, self.order) = (Some(&entry[0]), order);
    }
}

/// The operations on the stack. Every other word on the top of it is the address of an array.
// Port of erts/emulator/beam/utils.c:1688-1706 (OP_WORD, OP_ARG_WORD), OTP-29.1.1.
#[derive(Clone, Copy)]
#[repr(u64)]
enum Op {
    SwitchExactOff,
    LargeKeys,
    LargeMinKey,
    LargeValues,
    RestKeys,
    RestMinLeft,
    RestMinRight,
    AtomKeys,
    AtomValues,
    AtomValue,
}

impl Op {
    const ALL: [Self; 10] = [
        Self::SwitchExactOff,
        Self::LargeKeys,
        Self::LargeMinKey,
        Self::LargeValues,
        Self::RestKeys,
        Self::RestMinLeft,
        Self::RestMinRight,
        Self::AtomKeys,
        Self::AtomValues,
        Self::AtomValue,
    ];

    /// The word of the operation on `count` elements: an odd one, as no address is.
    #[inline(always)]
    fn word(self, count: usize) -> u64 {
        (count as u64) << 5 | (self as u64) << 1 | 1
    }

    #[inline(always)]
    fn of(word: u64) -> (Self, usize) {
        (Self::ALL[(word >> 1 & 15) as usize], (word >> 5) as usize)
    }
}

/// `WSTACK_DECLARE(stack)`, `WSTACK_DECLARE(b_stack)` and `PSTACK_DECLARE(map_stack, 1)`, and how
/// terms are compared at present.
///
/// The steps below put on the stack what is to be compared, and return the order as far as it is
/// known: with 0 the stack decides.
// Port of erts/emulator/beam/utils.c:1672-1675 (erts_cmp_compound), OTP-29.1.1.
pub(super) struct CmpStack<'h> {
    work: WStack<u64, 16>,
    b_stack: WStack<u64, 16>,
    maps: WStack<MapState<'h>, 1>,
    pub(super) mode: Mode,
}

impl<'h> CmpStack<'h> {
    #[inline(always)]
    pub(super) fn new(mode: Mode) -> Self {
        Self {
            work: WStack::new(),
            b_stack: WStack::new(),
            maps: WStack::new(),
            mode,
        }
    }

    /// Keeps the pairs that follow, if there are any.
    #[inline(always)]
    pub(super) fn push_rest(&mut self, rest: WordPairs<'h>) {
        if !rest.is_last() {
            self.work.push_words(rest.to_words());
        }
    }

    /// The pairs of the last [`push_rest`](Self::push_rest), unless an operation comes first.
    #[inline(always)]
    pub(super) fn pop_rest(&mut self) -> Option<WordPairs<'h>> {
        let words = self.work.as_slice().last_chunk::<3>()?;
        let &[at, right, left] = words;
        if left & 1 != 0 {
            return None;
        }
        self.work.truncate(self.work.len() - 3);
        Some(WordPairs::from_words([left, right, at]))
    }

    /// Goes on with the operations on the stack, after a comparison with this result. Then there
    /// are pairs on the top, if it is not the end.
    // Port of erts/emulator/beam/utils.c (erts_cmp_compound, pop_next and not_equal), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn go_on(&mut self, order: isize) -> Option<isize> {
        // Mostly there are no maps.
        if order != 0 && self.maps.is_empty() || self.work.is_empty() {
            return Some(order);
        }
        self.run_operations(order)
    }

    #[inline(never)]
    fn run_operations(&mut self, mut order: isize) -> Option<isize> {
        loop {
            if order != 0 {
                let state = self.maps.last().filter(|_| !self.mode.eq_only());
                let Some(state) = state else {
                    return Some(order);
                };
                let rollback = state.rollback;
                self.work.truncate(rollback);
            }
            let Some(&word) = self.work.last() else {
                return Some(order);
            };
            if word & 1 == 0 {
                return None;
            }
            self.pop();
            let (op, count) = Op::of(word);
            order = match op {
                Op::SwitchExactOff => {
                    debug_assert!(self.mode.exact());
                    self.mode.set_exact(false);
                    0
                }
                Op::AtomKeys => {
                    let (left, right) = self.pop_arrays(count);
                    cmp_atom_keys(left, right)
                }
                Op::AtomValues => {
                    let keys = self.pop();
                    let (keys, _) = eq_array_words(keys, keys, count);
                    let (left, right) = self.pop_arrays(count);
                    self.start_atom_values(keys, left, right)
                }
                Op::AtomValue => self.go_on_atom_values(order),
                Op::LargeKeys
                | Op::LargeMinKey
                | Op::LargeValues
                | Op::RestKeys
                | Op::RestMinLeft
                | Op::RestMinRight => self.go_on_large(op, order),
            };
        }
    }

    /// Looks into two maps, two records or two funs.
    #[inline(always)]
    pub(super) fn open(&mut self, a: Term, b: Term) -> isize {
        let (left, right) = (boxed_word(a, 0), boxed_word(b, 0));
        match left & 63 {
            MAP => {
                let (a_size, b_size) = (crate::hamt::len(a), crate::hamt::len(b));
                if a_size != b_size {
                    return sign3(a_size, b_size);
                }
                // Maps of one size have one form.
                debug_assert_eq!(left == MAP_HEADER_FLATMAP, right == MAP_HEADER_FLATMAP);
                if left == MAP_HEADER_FLATMAP {
                    self.start_small_maps(a, b, a_size)
                } else {
                    self.start_large_maps(a, b)
                }
            }
            FUN => self.start_funs(a, b),
            _ => self.start_records(a, b),
        }
    }

    #[inline(always)]
    fn pop(&mut self) -> u64 {
        self.work.pop().expect("a comparison pops what it pushed")
    }

    fn push_arrays(&mut self, left: &'h [u64], right: &'h [u64]) {
        self.push_rest(WordPairs::of_slices(left, right).before());
    }

    fn pop_arrays(&mut self, count: usize) -> (&'h [u64], &'h [u64]) {
        let left = self.pop();
        eq_array_words(left, self.pop(), count)
    }

    #[inline(always)]
    fn map_state(&mut self) -> &mut MapState<'h> {
        self.maps.last_mut().expect("the maps are being compared")
    }

    /// Leaves the state of the maps on the top.
    #[inline(always)]
    fn pop_map(&mut self) -> MapState<'h> {
        self.maps.pop().expect("the maps are being compared")
    }

    /// Has two terms in the maps compared, with an operation for the result.
    #[inline(always)]
    fn compare(&mut self, op: Op, a: &'h u64, b: &'h u64) -> isize {
        self.work.push(op.word(0));
        let rollback = self.work.len();
        self.map_state().rollback = rollback;
        self.push_arrays(std::slice::from_ref(a), std::slice::from_ref(b));
        0
    }

    /// The keys of a small map are in the order of terms, but atoms are in the order of their
    /// numbers. So there are up to three parts: numbers, atoms, and others. First the keys are
    /// compared, part by part, exactly, then the values.
    // Port of erts/emulator/beam/utils.c:1952-2104 (erts_cmp_compound, MAP_SUBTAG, flatmaps),
    // OTP-29.1.1.
    #[inline(never)]
    fn start_small_maps(&mut self, a: Term, b: Term, size: usize) -> isize {
        if self.mode.exact() {
            // The tuple of the keys, then the values.
            let pairs = flatmap_pairs(a, b).expect("maps of one size");
            self.push_rest(pairs.before());
            return 0;
        }
        let tuples = [a, b].map(|map| Term(boxed_word(map, 2)));
        // Maps with the same keys mostly have one tuple of them.
        let same = tuples[0] == tuples[1] || {
            let mut keys = WordPairs::of_boxed(tuples[0], tuples[1], 1, size);
            keys.unlike().is_none()
        };
        if self.mode.eq_only() {
            // Any difference is the end, so the order of the atoms does not count.
            self.push_rest(WordPairs::of_boxed(a, b, 3, size).before());
            if !same {
                self.switch_exact_on();
                self.push_rest(WordPairs::of_boxed(tuples[0], tuples[1], 1, size).before());
            }
            return 0;
        }

        let [a_keys, b_keys] = tuples.map(|keys| boxed_words_at(keys, 1, size));
        let [a_values, b_values] = [a, b].map(|map| boxed_words_at(map, 3, size));
        let atoms = |i: usize| [a_keys[i], b_keys[i]].map(|key| Term(key).is_atom());
        let numbers = (0..size).find(|&i| atoms(i) == [true; 2]).unwrap_or(size);
        let others = (numbers..size).rev().find(|&i| atoms(i) != [false; 2]);
        let others = others.map_or(numbers, |last| last + 1);

        // The last ones come first.
        if others < size {
            self.push_arrays(&a_values[others..], &b_values[others..]);
        }
        if same && numbers == 0 {
            // The first ones need no way over the stack.
            let atoms = ..others;
            return self.start_atom_values(&a_keys[atoms], &a_values[atoms], &b_values[atoms]);
        }
        if numbers < others {
            self.work.push_words([
                b_values[numbers..].as_ptr() as u64,
                a_values[numbers..].as_ptr() as u64,
                a_keys[numbers..].as_ptr() as u64,
                Op::AtomValues.word(others - numbers),
            ]);
        }
        if numbers > 0 {
            self.push_arrays(&a_values[..numbers], &b_values[..numbers]);
        }
        if !same {
            self.switch_exact_on();
            if others < size {
                self.push_arrays(&a_keys[others..], &b_keys[others..]);
            }
            if numbers < others {
                self.work.push_words([
                    b_keys[numbers..].as_ptr() as u64,
                    a_keys[numbers..].as_ptr() as u64,
                    Op::AtomKeys.word(others - numbers),
                ]);
            }
            if numbers > 0 {
                self.push_arrays(&a_keys[..numbers], &b_keys[..numbers]);
            }
        }
        0
    }

    /// Compares exactly, until the stack is again where it is now.
    fn switch_exact_on(&mut self) {
        self.work.push(Op::SwitchExactOff.word(0));
        self.mode.set_exact(true);
    }

    /// The values of the same atoms: the least atom whose values are different decides.
    #[inline(always)]
    fn start_atom_values(&mut self, keys: &'h [u64], left: &'h [u64], right: &'h [u64]) -> isize {
        let mut state = MapState::new(false, keys, left, right);
        if !state.next_atom_values() {
            return state.order;
        }
        let (a, b) = (&state.left[0], &state.right[0]);
        self.maps.push(state);
        self.compare(Op::AtomValue, a, b)
    }

    fn go_on_atom_values(&mut self, order: isize) -> isize {
        let state = self.map_state();
        if order != 0 {
            (state.min_key, state.order) = (Some(&state.keys[0]), order);
        }
        (state.keys, state.left, state.right) =
            (&state.keys[1..], &state.left[1..], &state.right[1..]);
        if state.next_atom_values() {
            let (a, b) = (&state.left[0], &state.right[0]);
            return self.compare(Op::AtomValue, a, b);
        }
        // Unlike after large maps, `exact` stays as the last values left it: the difference of
        // the keys of two maps in them has rolled `SwitchExactOff` back.
        self.pop_map().order
    }

    // Port of erts/emulator/beam/utils.c:2080-2122 (erts_cmp_compound, hashmaps), OTP-29.1.1.
    #[inline(never)]
    fn start_large_maps(&mut self, a: Term, b: Term) -> isize {
        hashmap_iterator_init(&mut self.work, a);
        hashmap_iterator_init(&mut self.b_stack, b);
        let was_exact = self.mode.exact();
        self.maps.push(MapState::new(was_exact, &[], &[], &[]));
        self.next_entries()
    }

    fn next_left(&mut self) {
        let leaf = hashmap_iterator_next(&mut self.work);
        self.map_state().left = leaf_words(leaf);
    }

    fn next_right(&mut self) {
        let leaf = hashmap_iterator_next(&mut self.b_stack);
        self.map_state().right = leaf_words(leaf);
    }

    /// While the keys are identical: goes to the next entries that are not made of the same words.
    fn next_entries(&mut self) -> isize {
        loop {
            let left = leaf_words(hashmap_iterator_next(&mut self.work));
            let right = leaf_words(hashmap_iterator_next(&mut self.b_stack));
            if left.is_empty() {
                return self.end_large_maps();
            }
            if left != right {
                let state = self.map_state();
                (state.left, state.right) = (left, right);
                return self.compare_keys(Op::LargeKeys);
            }
        }
    }

    fn end_large_maps(&mut self) -> isize {
        let state = self.pop_map();
        self.mode.set_exact(state.was_exact);
        state.order
    }

    /// Has the keys of the two entries compared.
    fn compare_keys(&mut self, op: Op) -> isize {
        self.mode.set_exact(true);
        let state = self.map_state();
        let (a, b) = (&state.left[0], &state.right[0]);
        self.compare(op, a, b)
    }

    /// Has the values of two entries with one key compared.
    fn compare_values(&mut self) -> isize {
        let state = self.map_state();
        let (a, b, was_exact) = (&state.left[1], &state.right[1], state.was_exact);
        self.mode.set_exact(was_exact);
        self.compare(Op::LargeValues, a, b)
    }

    /// Two large maps. While the keys are identical, both are walked in the order of the hashes,
    /// and the result is that of the values of the least key. After the first difference of the
    /// keys the values do not count: the walk that lags behind goes on, identical keys are passed
    /// over, and the least of the others decides.
    // Port of erts/emulator/beam/utils.c:2511-2665 (erts_cmp_compound, HASHMAP_PHASE1 and
    // HASHMAP_PHASE2), OTP-29.1.1.
    fn go_on_large(&mut self, op: Op, order: isize) -> isize {
        match op {
            Op::LargeKeys if order != 0 => {
                let state = self.map_state();
                let side = first_by_hash(state, order);
                state.set_min_key(side);
                if side < 0 {
                    self.next_left();
                } else {
                    self.next_right();
                }
                self.compare_rest_keys()
            }
            Op::LargeKeys => {
                let state = self.map_state();
                match state.min_key {
                    Some(min_key) => {
                        let key = &state.left[0];
                        self.mode.set_exact(true);
                        self.compare(Op::LargeMinKey, key, min_key)
                    }
                    None => self.compare_values(),
                }
            }
            Op::LargeMinKey if order < 0 => self.compare_values(),
            Op::LargeMinKey => self.next_entries(),
            Op::LargeValues => {
                if order != 0 {
                    let state = self.map_state();
                    (state.min_key, state.order) = (Some(&state.left[0]), order);
                }
                self.next_entries()
            }
            Op::RestKeys if order == 0 => {
                self.next_left();
                self.next_right();
                self.compare_rest_keys()
            }
            Op::RestKeys => self.compare_min_key(order),
            Op::RestMinLeft => {
                if order < 0 {
                    self.map_state().set_min_key(-1);
                }
                self.next_left();
                self.compare_rest_keys()
            }
            _ => {
                if order < 0 {
                    self.map_state().set_min_key(1);
                }
                self.next_right();
                self.compare_rest_keys()
            }
        }
    }

    /// `case_HASHMAP_PHASE2_LOOP`.
    fn compare_rest_keys(&mut self) -> isize {
        let state = self.map_state();
        if state.left.is_empty() || state.right.is_empty() {
            return self.compare_min_key(0);
        }
        self.compare_keys(Op::RestKeys)
    }

    /// `case_HASHMAP_PHASE2_NEXT_STEP`, for two keys with this order.
    fn compare_min_key(&mut self, order: isize) -> isize {
        let state = self.map_state();
        if state.left.is_empty() && state.right.is_empty() {
            return self.end_large_maps();
        }
        let min_key = state.min_key.expect("the first difference has a key");
        let (op, key) = if first_by_hash(state, order) < 0 {
            (Op::RestMinLeft, &state.left[0])
        } else {
            (Op::RestMinRight, &state.right[0])
        };
        self.mode.set_exact(true);
        self.compare(op, key, min_key)
    }

    // Port of erts/emulator/beam/utils.c:1878-1950 (erts_cmp_compound, RECORD_SUBTAG), OTP-29.1.1.
    #[inline(never)]
    fn start_records(&mut self, a: Term, b: Term) -> isize {
        let (left, right) = (record_view(&a).unwrap(), record_view(&b).unwrap());
        if left.definition() != right.definition() {
            let atoms = global_atoms();
            let mut order = atoms.cmp_atoms(left.module(), right.module());
            if order == 0 {
                order = atoms.cmp_atoms(left.name(), right.name());
            }
            if order == 0 {
                order = sign3(left.is_exported(), right.is_exported());
            }
            if order == 0 {
                order = sign3(left.len(), right.len());
            }
            if order == 0 {
                let key = |record: &crate::RecordRef<'_>, i| {
                    record.key(record.sorted_index(i).unwrap()).unwrap()
                };
                let mut keys = (0..left.len()).map(|i| (key(&left, i), key(&right, i)));
                order = keys
                    .find(|(a, b)| a != b)
                    .map_or(0, |(a, b)| atoms.cmp_atoms(a, b));
            }
            if order != 0 {
                return order;
            }
        }
        // The fields in the order of the definition.
        for i in (0..left.len()).rev() {
            let [i, j] = [&left, &right].map(|record| record.sorted_index(i).unwrap());
            let (value, other) = (boxed_words_at(a, 2 + i, 1), boxed_words_at(b, 2 + j, 1));
            if value != other {
                self.push_arrays(value, other);
            }
        }
        0
    }

    // Port of erts/emulator/beam/utils.c (erts_cmp_compound, FUN_SUBTAG), OTP-29.1.1.
    #[inline(never)]
    fn start_funs(&mut self, a: Term, b: Term) -> isize {
        let atoms = global_atoms();
        match (fun_view(&a).unwrap(), fun_view(&b).unwrap()) {
            (
                FunRef::Local {
                    entry: ae,
                    free_vars: af,
                },
                FunRef::Local {
                    entry: be,
                    free_vars: bf,
                },
            ) => {
                let mut order = 0;
                if !std::ptr::eq(ae, be) {
                    order = atoms.cmp_atoms(ae.module, be.module);
                    if order == 0 {
                        order = sign3((ae.index, ae.old_uniq), (be.index, be.old_uniq));
                    }
                }
                if order == 0 {
                    order = sign3(af.len(), bf.len());
                }
                if order == 0 {
                    self.push_rest(WordPairs::of_boxed(a, b, 2, af.len()).before());
                }
                order
            }
            (FunRef::Export { entry: ae }, FunRef::Export { entry: be }) => {
                let mut order = atoms.cmp_atoms(ae.module(), be.module());
                if order == 0 {
                    order = atoms.cmp_atoms(ae.function(), be.function());
                }
                if order == 0 {
                    order = sign3(ae.arity(), be.arity());
                }
                order
            }
            // External funs compare greater than local ones.
            (FunRef::Local { .. }, FunRef::Export { .. }) => -1,
            (FunRef::Export { .. }, FunRef::Local { .. }) => 1,
        }
    }
}

/// The key and the value of a leaf from an iterator, or nothing at the end.
fn leaf_words<'h>(leaf: Term) -> &'h [u64] {
    if leaf.is_non_value() {
        &[]
    } else {
        cons_words(leaf)
    }
}

fn cmp_atom_terms(a: Term, b: Term) -> isize {
    let atom = |term: Term| -> Atom { term.as_atom().expect("the key is an atom") };
    global_atoms().cmp_atoms(atom(a), atom(b))
}

/// The order of the atoms among the keys of two small maps: the least atom that is in one of them
/// only decides. They are sorted by the number. The arrays can have other terms after the atoms.
// Port of erts/emulator/beam/utils.c:1536-1625 (compare_flatmap_atom_keys), OTP-29.1.1.
fn cmp_atom_keys(left: &[u64], right: &[u64]) -> isize {
    /// `ERTS_UINT_MAX` as an end marker, which is more than any atom.
    const END: u64 = u64::MAX;
    let (mut left, mut right) = (left.iter(), right.iter());
    let next = |keys: &mut std::slice::Iter<'_, u64>| {
        let key = keys.next().filter(|&&key| Term(key).as_atom().is_some());
        key.copied().unwrap_or(END)
    };
    let (mut a, mut b) = (next(&mut left), next(&mut right));
    let mut min: Option<(Term, isize)> = None;
    while a != END || b != END {
        if a == b {
            (a, b) = (next(&mut left), next(&mut right));
            continue;
        }
        let (key, side) = if a < b {
            (std::mem::replace(&mut a, next(&mut left)), -1)
        } else {
            (std::mem::replace(&mut b, next(&mut right)), 1)
        };
        if min.is_none_or(|(min, _)| cmp_atom_terms(Term(key), min) < 0) {
            min = Some((Term(key), side));
        }
    }
    min.map_or(0, |(_, side)| side)
}

/// Which of the entries of two large maps comes first: -1 for the left one. Entries with one hash
/// are in the order of their keys. An end is after everything.
// Port of erts/emulator/beam/erl_map.c:1881-1898 (hashmap_key_hash_cmp, hash_cmp), OTP-29.1.1.
fn first_by_hash(state: &MapState<'_>, order: isize) -> isize {
    let (left, right) = match (state.left, state.right) {
        ([], _) => return 1,
        (_, []) => return -1,
        (left, right) => (Term(left[0]), Term(right[0])),
    };
    // By the lowest digit that is different: the reverse has it uppermost.
    let digits = |key| {
        const LOWER: u64 = 0x0f0f_0f0f_0f0f_0f0f;
        let hash = crate::internal_hash(key).swap_bytes();
        (hash >> 4 & LOWER) | (hash & LOWER) << 4
    };
    match sign3(digits(left), digits(right)) {
        0 => order,
        by_hash => by_hash,
    }
}
