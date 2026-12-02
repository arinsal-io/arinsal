//! Port of erts/emulator/beam/erl_process_dict.c, OTP-29.1.1.

use crate::Process;
use crate::native_hooks::{from_raw, raw as term_word};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::raw::{INVALID_HFRAG_PTR, cons_at, heap_only_alloc};
use arinsal_term::{HeapFactory, ProcessHeap, Term, TermError, exact_eq, size_object, tuple2_at};
use std::sync::atomic::{AtomicU32, Ordering};

mod raw;
pub(crate) use raw::ProcDict;
use raw::{cons, pair, set_cdr, set_value};

static INITIAL_SIZE: AtomicU32 = AtomicU32::new(8);

/// Apply the positive size accepted by `erl_start -hpds` before starting schedulers.
// Port of erts/emulator/beam/erl_process_dict.c (erts_pd_set_initial_size), OTP-29.1.1.
pub(crate) fn erts_pd_set_initial_size(size: u32) {
    INITIAL_SIZE.store(size.next_power_of_two(), Ordering::Relaxed);
}

const UNDEFINED: Term = Term::atom(arinsal_term::atoms::UNDEFINED);

// Port of erl_term.h (is_list, is_boxed), OTP-29.1.1. Boxed buckets are always pairs.
#[inline]
fn is_list(term: Term) -> bool {
    term.tagged_word() & 3 == 1
}

#[inline]
fn is_boxed(term: Term) -> bool {
    term.tagged_word() & 3 == 2
}

// Port of erl_process_dict.c (MAKE_HASH), OTP-29.1.1.
#[inline]
fn make_hash(key: Term) -> u64 {
    let word = key.tagged_word();
    if word & 15 == 15 {
        word >> 4
    } else if let Some(atom) = key.as_atom() {
        u64::from(atom.0)
    } else {
        arinsal_term::internal_hash(key)
    }
}

impl ProcDict {
    // Port of erl_process_dict.c (pd_hash_value_to_ix), OTP-29.1.1.
    #[inline]
    fn bucket_index_for_hash(&self, hash: u64) -> usize {
        let header = self.header();
        let mask = u64::from(header.size_mask);
        let high = hash & mask;
        if high >= u64::from(header.used_slots) {
            (hash & (mask >> 1)) as usize
        } else {
            high as usize
        }
    }

    /// Look up the dictionary key for a local BIF, native instruction or process inspection.
    // Port of erl_process_dict.c (erts_pd_hash_get), OTP-29.1.1.
    #[inline]
    pub(crate) fn get(&self, key: Term) -> Option<Term> {
        self.get_with_hash(key, make_hash(key))
    }

    // Port of erl_process_dict.c (pd_hash_get_with_hval), OTP-29.1.1.
    #[inline]
    fn get_with_hash(&self, key: Term, hash: u64) -> Option<Term> {
        let bucket = self.buckets()[self.bucket_index_for_hash(hash)];
        if is_boxed(bucket) {
            let (stored_key, value) = pair(bucket);
            return exact_eq(stored_key, key).then_some(value);
        }
        let mut cell = bucket;
        while cell != Term::NIL {
            let (tuple, next) = cons(cell);
            let (stored_key, value) = pair(tuple);
            if exact_eq(stored_key, key) {
                return Some(value);
            }
            cell = next;
        }
        None
    }

    /// The number of live key-value tuples.
    pub(crate) fn len(&self) -> usize {
        self.header().num_elements
    }

    // Port of the ascending bucket and head-to-tail list traversal in pd_hash_get_all.
    fn tuples(&self) -> impl Iterator<Item = Term> + '_ {
        self.buckets().iter().copied().flat_map(|mut bucket| {
            std::iter::from_fn(move || {
                if is_list(bucket) {
                    let (tuple, next) = cons(bucket);
                    bucket = next;
                    Some(tuple)
                } else if bucket != Term::NIL {
                    Some(std::mem::replace(&mut bucket, Term::NIL))
                } else {
                    None
                }
            })
        })
    }
}

/// `erts_pd_hash_get`, also called by `i_get` without synchronizing HTOP.
// Port of erl_process_dict.c (erts_pd_hash_get), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_pd_hash_get(c_p: *mut ProcessHeader, key: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    term_word(pd_hash_get(process, from_raw(key)))
}

/// Dictionary lookup with the hash computed when loading the native instruction.
// Port of erl_process_dict.c (erts_pd_hash_get_with_hx), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_pd_hash_get_with_hx(c_p: *mut ProcessHeader, hx: u64, key: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let key = from_raw(key);
    debug_assert_eq!(make_hash(key), hx);
    term_word(
        process
            .dictionary
            .as_ref()
            .and_then(|dictionary| dictionary.get_with_hash(key, hx))
            .unwrap_or(UNDEFINED),
    )
}

fn pd_hash_get(process: &Process, key: Term) -> Term {
    process
        .dictionary
        .as_ref()
        .and_then(|dictionary| dictionary.get(key))
        .unwrap_or(UNDEFINED)
}

/// `get/0`.
// Port of erl_process_dict.c (get_0), OTP-29.1.1.
pub(crate) extern "C" fn get_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    term_word(pd_hash_get_all(process, true))
}

/// `get/1`.
// Port of erl_process_dict.c (get_1), OTP-29.1.1.
pub(crate) extern "C" fn get_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [key] = crate::bif_table::bif_args::<1>(reg);
    term_word(pd_hash_get(process, key))
}

/// `get_keys/0`.
// Port of erl_process_dict.c (get_keys_0, pd_hash_get_all_keys), OTP-29.1.1.
pub(crate) extern "C" fn get_keys_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let Some(dictionary) = &process.dictionary else {
        return term_word(Term::NIL);
    };
    let mut hp = process.heap.alloc_halloc(2 * dictionary.len());
    let mut result = Term::NIL;
    for tuple in dictionary.tuples() {
        result = cons_at(hp, pair(tuple).0, result);
        hp = hp.wrapping_add(2);
    }
    term_word(result)
}

/// `get_keys/1`.
// Port of erl_process_dict.c (get_keys_1, pd_hash_get_keys), OTP-29.1.1.
pub(crate) extern "C" fn get_keys_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [value] = crate::bif_table::bif_args::<1>(reg);
    let Some(dictionary) = &process.dictionary else {
        return term_word(Term::NIL);
    };
    let mut result = Term::NIL;
    for tuple in dictionary.tuples() {
        let (key, stored) = pair(tuple);
        if exact_eq(stored, value) {
            result = cons_at(process.heap.alloc_halloc(2), key, result);
        }
    }
    term_word(result)
}

/// `put/2`.
// Port of erl_process_dict.c (put_2), OTP-29.1.1.
pub(crate) extern "C" fn put_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [key, value] = crate::bif_table::bif_args::<2>(reg);
    term_word(pd_hash_put(process, key, value))
}

/// `erase/0`.
// Port of erl_process_dict.c (erase_0, pd_hash_erase_all), OTP-29.1.1.
pub(crate) extern "C" fn erase_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let result = pd_hash_get_all(process, false);
    process.dictionary = None;
    term_word(result)
}

/// `erase/1`.
// Port of erl_process_dict.c (erase_1), OTP-29.1.1.
pub(crate) extern "C" fn erase_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    let [key] = crate::bif_table::bif_args::<1>(reg);
    term_word(pd_hash_erase(process, key))
}

// Port of erl_process_dict.c (pd_hash_get_all), OTP-29.1.1.
fn pd_hash_get_all(process: &mut Process, keep_dict: bool) -> Term {
    let Some(dictionary) = &process.dictionary else {
        return Term::NIL;
    };
    let mut hp = process
        .heap
        .alloc_halloc(dictionary.len() * if keep_dict { 5 } else { 2 });
    let mut result = Term::NIL;
    for mut tuple in dictionary.tuples() {
        // A later put/2 can destructively replace the value in a retained dictionary tuple.
        if keep_dict {
            let (key, value) = pair(tuple);
            tuple = tuple2_at(hp, key, value);
            hp = hp.wrapping_add(3);
        }
        result = cons_at(hp, tuple, result);
        hp = hp.wrapping_add(2);
    }
    result
}

// Port of erl_process_dict.c (pd_hash_put), OTP-29.1.1.
fn pd_hash_put(process: &mut Process, mut key: Term, mut value: Term) -> Term {
    let dictionary = process.dictionary.get_or_insert_with(|| {
        let initial_size = INITIAL_SIZE.load(Ordering::Relaxed);
        ProcDict::new(initial_size, next_array_size(initial_size))
    });
    let index = dictionary.bucket_index_for_hash(make_hash(key));
    let mut old = dictionary.buckets()[index];
    let mut old_value = UNDEFINED;
    let mut new_key = true;
    let mut needed = 3;
    if is_boxed(old) {
        let (stored_key, stored_value) = pair(old);
        if exact_eq(stored_key, key) {
            old_value = stored_value;
            if value.is_immed() {
                set_value(old, value);
                return old_value;
            }
            new_key = false;
        } else {
            needed += 4;
        }
    } else if is_list(old) {
        needed += 2;
        let mut previous = Term::NIL;
        let mut cell = old;
        while cell != Term::NIL {
            let (tuple, next) = cons(cell);
            let (stored_key, stored_value) = pair(tuple);
            if exact_eq(stored_key, key) {
                old_value = stored_value;
                if value.is_immed() {
                    set_value(tuple, value);
                    return old_value;
                }
                new_key = false;
                if previous == Term::NIL {
                    dictionary.set_bucket(index, next);
                } else {
                    set_cdr(previous, next);
                }
                break;
            }
            previous = cell;
            cell = next;
        }
    }

    if process.heap.heap_words_left() < needed {
        let mut roots = [key, value, old_value];
        collect(process, needed, &mut roots);
        [key, value, old_value] = roots;
        old = process.dictionary.as_ref().unwrap().buckets()[index];
    }
    let dictionary = process.dictionary.as_mut().unwrap();
    let tuple = tuple2_at(heap_only_alloc(&mut process.heap.abi.htop, 3), key, value);
    if old == Term::NIL {
        dictionary.set_bucket(index, tuple);
    } else if is_boxed(old) {
        if !new_key {
            dictionary.set_bucket(index, tuple);
            return old_value;
        }
        let hp = heap_only_alloc(&mut process.heap.abi.htop, 4);
        let tail = cons_at(hp, old, Term::NIL);
        dictionary.set_bucket(index, cons_at(hp.wrapping_add(2), tuple, tail));
    } else {
        let hp = heap_only_alloc(&mut process.heap.abi.htop, 2);
        dictionary.set_bucket(index, cons_at(hp, tuple, dictionary.buckets()[index]));
    }
    let header = dictionary.header_mut();
    header.num_elements += usize::from(new_key);
    if header.used_slots as usize <= header.num_elements {
        grow(process);
    }
    old_value
}

// Port of erl_process_dict.c (pd_hash_erase), OTP-29.1.1.
fn pd_hash_erase(process: &mut Process, key: Term) -> Term {
    let Some(dictionary) = &mut process.dictionary else {
        return UNDEFINED;
    };
    let index = dictionary.bucket_index_for_hash(make_hash(key));
    let bucket = dictionary.buckets()[index];
    let mut result = UNDEFINED;
    if is_boxed(bucket) {
        let (stored_key, value) = pair(bucket);
        if exact_eq(stored_key, key) {
            dictionary.set_bucket(index, Term::NIL);
            dictionary.header_mut().num_elements -= 1;
            result = value;
        }
    } else if is_list(bucket) {
        let mut previous = Term::NIL;
        let mut cell = bucket;
        while cell != Term::NIL {
            let (tuple, next) = cons(cell);
            let (stored_key, value) = pair(tuple);
            if exact_eq(stored_key, key) {
                if previous == Term::NIL {
                    dictionary.set_bucket(index, next);
                } else {
                    set_cdr(previous, next);
                }
                dictionary.header_mut().num_elements -= 1;
                result = value;
            }
            previous = cell;
            cell = next;
        }
        let (tuple, next) = cons(dictionary.buckets()[index]);
        if next == Term::NIL {
            dictionary.set_bucket(index, tuple);
        }
    }

    let initial_size = INITIAL_SIZE.load(Ordering::Relaxed);
    let header = dictionary.header();
    if header.used_slots > initial_size && (header.used_slots / 2) as usize > header.num_elements {
        shrink(process, initial_size, &mut result);
    }
    result
}

// Port of erl_gc.c (erts_garbage_collect), OTP-29.1.1.
#[cold]
fn collect(process: &mut Process, needed: usize, roots: &mut [Term]) {
    let stats = process.collect_heap_roots_objv(INVALID_HFRAG_PTR, roots, &mut [], needed);
    process.bump_gc_reds(stats.reductions);
}

fn list_words(mut list: Term) -> usize {
    let mut words = 0;
    while list != Term::NIL {
        words += 2;
        list = cons(list).1;
    }
    words
}

fn collapse_bucket(list: Term) -> Term {
    if list != Term::NIL {
        let (tuple, next) = cons(list);
        if next == Term::NIL {
            return tuple;
        }
    }
    list
}

// Port of erl_process_dict.c (grow), OTP-29.1.1.
fn grow(process: &mut Process) {
    const MAX_HASH: u32 = 1_342_177_280;
    let dictionary = process.dictionary.as_mut().unwrap();
    let header = dictionary.header();
    let range = header.used_slots;
    let steps = ((range / 4) & 0xf).max(1);
    if MAX_HASH - steps <= range {
        return;
    }
    if range + steps > header.array_size {
        dictionary.resize(next_array_size(range + steps));
    }

    let mut position = dictionary.header().split_position;
    let mut home_size = range - position;
    let mut needed = 0;
    for _ in 0..steps {
        if position == home_size {
            home_size *= 2;
            position = 0;
        }
        let bucket = dictionary.buckets()[position as usize];
        position += 1;
        if !is_boxed(bucket) {
            needed += list_words(bucket);
        }
    }
    if process.heap.heap_words_left() < needed {
        collect(process, needed, &mut []);
    }

    let dictionary = process.dictionary.as_mut().unwrap();
    let mut home_size = range - dictionary.header().split_position;
    for _ in 0..steps {
        let header = dictionary.header_mut();
        if header.split_position == home_size {
            home_size *= 2;
            header.size_mask = home_size * 2 - 1;
            header.split_position = 0;
        }
        let position = header.split_position as usize;
        header.split_position += 1;
        header.used_slots += 1;
        let high_index = position + home_size as usize;
        debug_assert_eq!(high_index, (header.used_slots - 1) as usize);
        let mut bucket = dictionary.buckets()[position];
        if is_boxed(bucket) {
            if dictionary.bucket_index_for_hash(make_hash(pair(bucket).0)) != position {
                dictionary.set_bucket(high_index, bucket);
                dictionary.set_bucket(position, Term::NIL);
            }
        } else {
            let mut hp = heap_only_alloc(&mut process.heap.abi.htop, list_words(bucket));
            let (mut low, mut high) = (Term::NIL, Term::NIL);
            while bucket != Term::NIL {
                let (tuple, next) = cons(bucket);
                if dictionary.bucket_index_for_hash(make_hash(pair(tuple).0)) == position {
                    low = cons_at(hp, tuple, low);
                } else {
                    high = cons_at(hp, tuple, high);
                }
                hp = hp.wrapping_add(2);
                bucket = next;
            }
            dictionary.set_bucket(position, collapse_bucket(low));
            dictionary.set_bucket(high_index, collapse_bucket(high));
        }
    }
}

// Port of erl_process_dict.c (shrink), OTP-29.1.1.
fn shrink(process: &mut Process, initial_size: u32, result: &mut Term) {
    let range = process.dictionary.as_ref().unwrap().header().used_slots;
    let steps = (range * 3 / 10).min(range - initial_size);
    for _ in 0..steps {
        let dictionary = process.dictionary.as_mut().unwrap();
        let header = dictionary.header_mut();
        if header.split_position == 0 {
            debug_assert!(header.used_slots.is_power_of_two());
            header.size_mask = header.used_slots - 1;
            header.split_position = header.used_slots / 2;
        }
        header.split_position -= 1;
        // The retiring bucket stays in the rootset until any collection has completed.
        let high_index = (header.used_slots - 1) as usize;
        let low_index = header.split_position as usize;
        let mut high = dictionary.buckets()[high_index];
        let mut low = dictionary.buckets()[low_index];
        if high != Term::NIL {
            if low == Term::NIL {
                dictionary.set_bucket(low_index, high);
            } else {
                let needed = if is_list(high) && is_list(low) {
                    list_words(high)
                } else {
                    4
                };
                if process.heap.heap_words_left() < needed {
                    collect(process, needed, std::slice::from_mut(result));
                    let buckets = process.dictionary.as_ref().unwrap().buckets();
                    high = buckets[high_index];
                    low = buckets[low_index];
                }
                let merged = merge_buckets(&mut process.heap, low, high, needed);
                process
                    .dictionary
                    .as_mut()
                    .unwrap()
                    .set_bucket(low_index, merged);
            }
        }
        let dictionary = process.dictionary.as_mut().unwrap();
        dictionary.header_mut().used_slots -= 1;
        dictionary.set_bucket(high_index, Term::NIL);
    }

    let dictionary = process.dictionary.as_mut().unwrap();
    let header = dictionary.header();
    if header.used_slots <= header.array_size / 4 {
        let size = next_array_size(header.used_slots * 3 / 2);
        if size < header.array_size {
            dictionary.resize(size);
        }
    }
}

// Port of erl_process_dict.c (shrink, merge of two nonempty buckets), OTP-29.1.1.
fn merge_buckets(heap: &mut ProcessHeap, mut low: Term, mut high: Term, needed: usize) -> Term {
    if is_boxed(low) {
        if is_boxed(high) {
            let hp = heap_only_alloc(&mut heap.abi.htop, 4);
            let tail = cons_at(hp, high, Term::NIL);
            return cons_at(hp.wrapping_add(2), low, tail);
        }
        return cons_at(heap_only_alloc(&mut heap.abi.htop, 2), low, high);
    }
    if is_boxed(high) {
        return cons_at(heap_only_alloc(&mut heap.abi.htop, 2), high, low);
    }
    let mut hp = heap_only_alloc(&mut heap.abi.htop, needed);
    while high != Term::NIL {
        let (tuple, next) = cons(high);
        low = cons_at(hp, tuple, low);
        hp = hp.wrapping_add(2);
        high = next;
    }
    low
}

// Port of erl_process_dict.c (next_array_size), OTP-29.1.1.
fn next_array_size(need: u32) -> u32 {
    const SIZES: [u32; 29] = [
        10, 20, 40, 80, 160, 320, 640, 1280, 2560, 5120, 10240, 20480, 40960, 81920, 163840,
        327680, 655360, 1310720, 2621440, 5242880, 10485760, 20971520, 41943040, 83886080,
        167772160, 335544320, 671088640, 1342177280, 2684354560,
    ];
    let mut hi = SIZES.len() - 1;
    let mut lo = 1;
    let mut cur = 4;
    while hi >= lo {
        if SIZES[cur] >= need && SIZES[cur - 1] < need {
            return SIZES[cur];
        }
        if SIZES[cur] > need {
            hi = cur - 1;
        } else {
            lo = cur + 1;
        }
        cur = (hi + lo) / 2;
    }
    need
}

/// Copy the dictionary into the process-info heap factory in dictionary traversal order.
// Port of erl_process_dict.c (erts_dictionary_copy), OTP-29.1.1.
pub(crate) fn erts_dictionary_copy(
    factory: &mut HeapFactory,
    heap: &mut ProcessHeap,
    dictionary: &ProcDict,
    reserve_size: usize,
) -> Result<Term, TermError> {
    let mut reserve = reserve_size;
    let sizes = raw::copy_sizes(
        dictionary.len(),
        dictionary.tuples().map(|tuple| {
            let size = size_object(tuple) + 2;
            reserve += size;
            size
        }),
    );
    let mut result = Term::NIL;
    for (tuple, &size) in dictionary.tuples().zip(sizes.as_slice()) {
        let size = size as usize;
        reserve -= size;
        result = factory.produce(heap, size, reserve, |builder| {
            let copy = builder.copy_struct(tuple, size - 2)?;
            Ok(builder.cons(copy, result))
        })?;
    }
    debug_assert_eq!(reserve, reserve_size);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn dictionary_array_size_matches_erts_search() {
        for (need, expected) in [
            (1, 1),
            (8, 8),
            (9, 9),
            (10, 10),
            (11, 20),
            (20, 20),
            (21, 40),
            (5120, 5120),
            (5121, 10240),
        ] {
            assert_eq!(next_array_size(need), expected, "need {need}");
        }
    }

    #[test]
    fn dictionary_initial_table_has_eight_inline_slots() {
        let _node = crate::boot::test_node();
        let dictionary = ProcDict::new(8, next_array_size(8));
        let header = dictionary.header();
        assert_eq!(header.array_size, 8);
        assert_eq!(header.used_slots, 8);
        assert_eq!(header.size_mask, 15);
        assert_eq!(header.split_position, 0);
        assert_eq!(dictionary.memory_bytes(), 88);
        assert_eq!(dictionary.buckets(), &[Term::NIL; 8]);
    }

    #[test]
    fn dictionary_integers_survive_grow_and_shrink() {
        let _node = crate::boot::test_node();
        let mut process = Process::new(crate::boot::test_runtime());
        arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
        for n in 1..=2000 {
            let key = Term::make_small(n);
            assert_eq!(pd_hash_put(&mut process, key, key), UNDEFINED);
        }
        assert_eq!(process.dictionary.as_ref().unwrap().len(), 2000);
        for n in 1..=2000 {
            let key = Term::make_small(n);
            assert_eq!(pd_hash_get(&process, key), key);
        }
        for n in 1..=2000 {
            let key = Term::make_small(n);
            assert_eq!(pd_hash_erase(&mut process, key), key);
        }
        let dictionary = process.dictionary.as_ref().unwrap();
        assert_eq!(dictionary.len(), 0);
        assert!(dictionary.tuples().next().is_none());
    }

    #[test]
    fn dictionary_get_all_copies_pairs_and_erase_all_reuses_them() {
        let _node = crate::boot::test_node();
        let mut process = Process::new(crate::boot::test_runtime());
        arinsal_sched::Task::init_in_place(&mut process, arinsal_sched::Pid::from_data(0));
        let key = Term::make_small(1);
        let before = Term::make_small(10);
        let after = Term::make_small(11);
        assert_eq!(pd_hash_put(&mut process, key, before), UNDEFINED);
        let stored = process.dictionary.as_ref().unwrap().buckets()[1];

        let htop = process.heap.abi.htop;
        let got = cons(pd_hash_get_all(&mut process, true)).0;
        assert_eq!(process.heap.abi.htop, htop.wrapping_add(5));
        assert!(
            got.tagged_word() != stored.tagged_word(),
            "get/0 exposed the dictionary's private tuple"
        );
        assert_eq!(pd_hash_put(&mut process, key, after), before);
        assert_eq!(pair(got), (key, before));

        let htop = process.heap.abi.htop;
        let erased = cons(pd_hash_get_all(&mut process, false)).0;
        process.dictionary = None;
        assert_eq!(process.heap.abi.htop, htop.wrapping_add(2));
        assert_eq!(erased.tagged_word(), stored.tagged_word());
        assert_eq!(pair(erased), (key, after));
    }
}
