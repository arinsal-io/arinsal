use arinsal_term_test_symbols as _;

mod common;

use common::Updater;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

use arinsal_etf::OwnedTerm;
use arinsal_pterm::Store;
use arinsal_term::{Term, TermBuilder, VecHeap, to_owned};

struct DoneOnDrop<'a>(&'a AtomicBool);

impl Drop for DoneOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn tuple_pair(value: Term) -> (i64, i64) {
    let owned = to_owned(value).expect("persistent term");
    let OwnedTerm::Tuple(items) = &owned else {
        panic!("expected tuple");
    };
    let small = |item: &OwnedTerm| match item {
        OwnedTerm::Int(value) => *value,
        other => panic!("expected small integer, got {other:?}"),
    };
    (small(&items[0]), small(&items[1]))
}

fn finish_unblocked_areas(store: &Store) {
    loop {
        match store.collector_switch() {
            arinsal_pterm::RlaSwitch::Publish { .. } => {}
            arinsal_pterm::RlaSwitch::Done => return,
            arinsal_pterm::RlaSwitch::Wait => {
                panic!("unblocked test store entered the wait state")
            }
        }
    }
}

#[test]
fn eight_readers_and_one_hundred_thousand_updates() {
    arinsal_difftest::start_test_allocators();
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let key = Term::small(7).unwrap();
    let mut source = VecHeap::new();
    let initial = TermBuilder::new(&mut source)
        .tuple(&[Term::small(0).unwrap(), Term::small(0).unwrap()])
        .unwrap();
    updater.put(key, initial).unwrap();
    let start = Arc::new(Barrier::new(9));
    let done = AtomicBool::new(false);
    thread::scope(|scope| {
        for _ in 0..8 {
            let start = Arc::clone(&start);
            let store = &store;
            let done = &done;
            scope.spawn(move || {
                start.wait();
                while !done.load(Ordering::Acquire) {
                    let value = store.get(key).unwrap();
                    let (a, b) = tuple_pair(value);
                    similar_asserts::assert_eq!(b, -a, "torn persistent-term read");
                }
            });
        }
        let _done_on_drop = DoneOnDrop(&done);
        start.wait();
        for i in 1..=100_000 {
            let value = TermBuilder::new(&mut source)
                .tuple(&[Term::small(i).unwrap(), Term::small(-i).unwrap()])
                .unwrap();
            updater.put(key, value).unwrap();
        }
        similar_asserts::assert_eq!(
            store.retired_count(),
            0,
            "old values stay readable until thread progress"
        );
    });
    updater.thread_progress();
    similar_asserts::assert_eq!(
        store.retired_count(),
        100_000,
        "retired areas stay queued until the collector selects them"
    );
    // The collector releases one area per pass over the processes.
    finish_unblocked_areas(&store);
    similar_asserts::assert_eq!(store.retired_count(), 0);
    let value = store.get(key).unwrap();
    similar_asserts::assert_eq!(tuple_pair(value).0, 100_000);
}

#[test]
fn get_latency_nanoseconds_per_operation() {
    arinsal_difftest::start_test_allocators();
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let key = Term::small(99).unwrap();
    updater.put(key, Term::small(123).unwrap()).unwrap();
    let iterations = 2_000_000;
    let begin = Instant::now();
    let mut checksum = 0_i64;
    for _ in 0..iterations {
        checksum += std::hint::black_box(
            store
                .get(std::hint::black_box(key))
                .unwrap()
                .as_small()
                .unwrap(),
        );
    }
    let ns = begin.elapsed().as_nanos() / iterations;
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    eprintln!("persistent_term get/1: {ns} ns/op ({build} build), checksum={checksum}");
    similar_asserts::assert_eq!(checksum, iterations as i64 * 123);
}

#[test]
fn vm_test_double_copies_then_acknowledges_each_area() {
    arinsal_difftest::start_test_allocators();
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let key = Term::small(1).unwrap();
    let mut source = VecHeap::new();
    let old = TermBuilder::new(&mut source)
        .tuple(&[Term::small(17).unwrap(), Term::small(23).unwrap()])
        .unwrap();
    updater.put(key, old).unwrap();
    let borrowed = store.get(key).unwrap();
    updater.put(key, Term::small(99).unwrap()).unwrap();
    updater.thread_progress();
    similar_asserts::assert_eq!(store.retired_count(), 1);
    similar_asserts::assert_eq!(
        store.collector_switch(),
        arinsal_pterm::RlaSwitch::Publish { new_area: true }
    );
    let address = arinsal_term::raw::copy_literal_area_ptr();
    let first_area = arinsal_term::copy_literal_areas();
    let second_area = arinsal_term::copy_literal_areas();
    assert!(first_area.contains(borrowed));
    let mut first_heap = VecHeap::new();
    let copied = arinsal_term::copy_term(borrowed, &mut first_heap);
    similar_asserts::assert_eq!(copied == borrowed, false);
    assert!(!first_area.contains(copied));
    similar_asserts::assert_eq!(arinsal_term::raw::copy_literal_area_ptr(), address);
    similar_asserts::assert_eq!(store.retired_count(), 1);
    let mut second_heap = VecHeap::new();
    assert!(second_area.contains(borrowed));
    let second_copy = arinsal_term::copy_term(borrowed, &mut second_heap);
    assert!(!second_area.contains(second_copy));
    similar_asserts::assert_eq!(arinsal_term::raw::copy_literal_area_ptr(), address);
    similar_asserts::assert_eq!(store.retired_count(), 1);
    // The collector releases one area per pass over the processes.
    finish_unblocked_areas(&store);
    similar_asserts::assert_eq!(store.retired_count(), 0);
    similar_asserts::assert_eq!(tuple_pair(copied), (17, 23));
}
