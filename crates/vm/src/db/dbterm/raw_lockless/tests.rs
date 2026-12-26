//! Tests of the lock-free copies of rows (dbterm/raw_lockless.rs).
//! Port of erts/emulator/beam/erl_db_hash.c, OTP-29.1.1.

use super::super::raw::overwrite_self_contained;
use super::{
    HashDbTerm, HashWriter, RowCursor, StoredTerm, copy_row_element, copy_set_row, held,
    store_in_place,
};
use crate::db::LocklessHeap;
use crate::db::hash::HashNode;
use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{ProcessHeap, VecHeap, exact_eq};
use arinsal_term::{ProcessHeapHandle, Term, TermBuilder};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

#[derive(Clone, Copy, PartialEq)]
enum Fields {
    Immediates,
    Numbers,
    Nested,
}

/// An object of which every field but the key tells `n`.
fn object(heap: &mut VecHeap, n: i64, kind: Fields) -> Term {
    let small = Term::small(n).unwrap();
    let mut fields = [small; 12];
    fields[0] = Term::small(777).unwrap();
    let mut build = TermBuilder::new(heap);
    if kind != Fields::Immediates {
        fields[2] = build.float(n as f64);
        fields[7] = build.float(n as f64);
    }
    if kind == Fields::Nested {
        fields[5] = build.list_from_slice(&[fields[2], small, small]);
        fields[9] = build.tuple(&[fields[5], small]);
    }
    build.tuple(&fields)
}

/// `ets:update_element/3` of all fields of the row but the key.
fn update_fields(row: &mut HashDbTerm, object: Term) {
    HashWriter::hold(row);
    let object = Tuple::try_from(object).unwrap();
    for (position, new) in (1..).zip(object.elements()).skip(1) {
        let old = row.data.update_field(position);
        if new.is_immed() {
            row.data.write_field(position, new);
        } else {
            overwrite_self_contained(old, new, 2);
        }
    }
    HashWriter::end_update(&mut row.data);
}

/// Lookups beside a writer of the same row on plain threads, so that a sanitizer can watch the
/// words of the row.
fn copies_beside_a_writer(kind: Fields) {
    crate::nif_test_support::start_nif_test_scheduler();
    let mut source = VecHeap::new();
    let first = object(&mut source, 1, kind);
    let mut row: HashDbTerm = StoredTerm::copy_for_table(None, first, false, 1);
    let node = row.ptr.as_ptr() as usize;
    let done = AtomicBool::new(false);
    let read = || {
        let row = RowCursor(node as *const HashNode).row().unwrap();
        let mut copies = 0;
        while copies == 0 || !done.load(Ordering::Relaxed) {
            let mut heap = ProcessHeap::with_words(512);
            let ret = LocklessHeap::new(ProcessHeapHandle(&mut heap), None);
            if let Some(list) = copy_set_row(row, ret) {
                let copy = Cons::try_from(list).unwrap().head();
                let n = Tuple::try_from(copy).unwrap().get(1).unwrap();
                let mut expected = VecHeap::new();
                let expected = object(&mut expected, n.as_small().unwrap(), kind);
                assert!(exact_eq(copy, expected), "a torn row for {n:?}");
                copies += 1;
            }
            // The last field with words of its own, and one without.
            for index in [9, 11] {
                if let Some(element) =
                    copy_row_element(row, index, &mut ProcessHeapHandle(&mut heap))
                {
                    assert!(arinsal_term::to_owned(element.unwrap()).is_ok());
                }
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(read);
        }
        for n in 2..30_000 {
            let mut source = VecHeap::new();
            let next = object(&mut source, n, kind);
            if n % 2 == 0 && kind != Fields::Nested {
                update_fields(&mut row, next);
            } else {
                assert!(store_in_place(&mut row, next, 1));
            }
        }
        done.store(true, Ordering::Relaxed);
    });
}

#[test]
fn a_copy_of_immediates_beside_a_writer_is_one_state_of_the_row() {
    copies_beside_a_writer(Fields::Immediates);
}

#[test]
fn a_copy_of_numbers_beside_a_writer_is_one_state_of_the_row() {
    copies_beside_a_writer(Fields::Numbers);
}

#[test]
fn a_copy_of_nested_terms_beside_a_writer_is_one_state_of_the_row() {
    copies_beside_a_writer(Fields::Nested);
}

/// An object with an off-heap thing never gets into a row that a lookup may be copying.
#[test]
fn off_heap_things_are_not_stored_in_place() {
    crate::nif_test_support::start_nif_test_scheduler();
    let mut source = VecHeap::new();
    let key = Term::small(1).unwrap();
    let mut build = TermBuilder::new(&mut source);
    let binary = build.binary(&[7; 200]);
    let words = arinsal_term::size_object(binary);
    let plain = build.tuple(&vec![key; words - 1]);
    let [old, new] = [plain, binary].map(|field| build.tuple(&[key, field]));
    let mut row: HashDbTerm = StoredTerm::copy_for_table(None, old, false, 1);
    assert_eq!(row.term_size_words(), arinsal_term::size_object(new));
    assert!(!store_in_place(&mut row, new, 1));
    assert!(held(&row), "no lookup copies what is left of the row");
    assert_eq!(row.data.first_oh(), 0);
}
