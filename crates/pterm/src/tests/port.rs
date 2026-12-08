use super::Updater;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

use crate::{RlaSwitch, Store};
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, TermBuilder, VecHeap, to_owned};

fn pair(term: Term) -> (i64, i64) {
    let owned = to_owned(term).unwrap();
    let OwnedTerm::Tuple(items) = &owned else {
        panic!("expected tuple")
    };
    let OwnedTerm::Int(left) = &items[0] else {
        panic!("expected integer")
    };
    let OwnedTerm::Int(right) = &items[1] else {
        panic!("expected integer")
    };
    (*left, *right)
}

fn info_fields(result: CallResult) -> (i64, i64) {
    let CallResult::Ok(OwnedTerm::Map(items)) = &result else {
        panic!("expected persistent_term:info/0 map")
    };
    let field = |name: &str| {
        let (_, OwnedTerm::Int(value)) = items
            .iter()
            .find(|(key, _)| *key == OwnedTerm::atom(name))
            .unwrap()
        else {
            panic!("expected integer info field")
        };
        *value
    };
    (field("count"), field("memory"))
}

#[test]
fn get_is_lock_free_under_concurrent_put() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let key = Term::small(9001).unwrap();
    let mut source = VecHeap::new();
    let initial = TermBuilder::new(&mut source)
        .tuple(&[Term::small(0).unwrap(), Term::small(0).unwrap()])
        .unwrap();
    updater.put(key, initial).unwrap();

    let start = Arc::new(Barrier::new(9));
    let finished = AtomicBool::new(false);
    thread::scope(|scope| {
        for _ in 0..8 {
            let store = &store;
            let start = Arc::clone(&start);
            let finished = &finished;
            scope.spawn(move || {
                start.wait();
                while !finished.load(Ordering::Acquire) {
                    let (left, right) = pair(store.get(key).unwrap());
                    similar_asserts::assert_eq!(
                        left,
                        -right,
                        "reader observed an incomplete publication"
                    );
                }
            });
        }
        start.wait();
        for value in 1..=20_000 {
            let term = TermBuilder::new(&mut source)
                .tuple(&[Term::small(value).unwrap(), Term::small(-value).unwrap()])
                .unwrap();
            updater.put(key, term).unwrap();
        }
        finished.store(true, Ordering::Release);
    });
    similar_asserts::assert_eq!(pair(store.get(key).unwrap()), (20_000, -20_000));
}

#[test]
fn erase_keeps_old_value_alive_for_readers() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let key = Term::small(41).unwrap();
    let mut source = VecHeap::new();
    let value = TermBuilder::new(&mut source)
        .tuple(&[Term::small(17).unwrap(), Term::small(23).unwrap()])
        .unwrap();
    updater.put(key, value).unwrap();
    let reader_value = store.get(key).unwrap();

    assert!(updater.erase(key));
    similar_asserts::assert_eq!(pair(reader_value), (17, 23));
    updater.thread_progress();
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: true }
    );
    let retired = arinsal_term::copy_literal_areas();
    assert!(retired.contains(reader_value));
    assert!(store.has_retired());
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: false }
    );
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
    assert!(!store.has_retired());
}

/// A process that exited while executing dirty blocks the release of the active literal area
/// until it is gone (erts_block_release_literal_area, dirty_nif_SUITE:literal_area).
#[test]
fn a_blocker_holds_the_release_of_the_active_area() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let mut heap = VecHeap::new();
    let mut builder = TermBuilder::new(&mut heap);
    let key = Term::atom(arinsal_term::atoms::TRUE);
    let value = builder
        .tuple(&[Term::small(1).unwrap(), Term::small(2).unwrap()])
        .unwrap();
    updater.put(key, value).unwrap();
    assert!(updater.erase(key));
    updater.thread_progress();
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: true }
    );
    let address = arinsal_term::raw::copy_literal_area_ptr();
    assert!(!address.is_null());
    let block = store.block_release(0);
    similar_asserts::assert_eq!(arinsal_term::raw::copy_literal_area_ptr(), address);
    // The block index flips before the old counters are checked.
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: false }
    );
    // The area is held, nothing is left to work on: the collector waits.
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Wait);
    assert!(store.has_retired());
    similar_asserts::assert_eq!(store.freed_literal_areas(), 0);
    // The last blocker sends `copy_literals`; the wait wrapper resumes the collector.
    assert!(store.unblock_release(block));
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
    assert!(!store.has_retired());
    similar_asserts::assert_eq!(store.freed_literal_areas(), 1);
}

#[test]
fn counters_are_per_scheduler_and_resume_at_the_waiting_scheduler() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let store = Store::new_with_schedulers(2);
    store.retire_module_area(VecHeap::new().move_literals(std::iter::empty()));
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: true }
    );
    let first = store.block_release(0);
    let second = store.block_release(1);
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: false }
    );
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Wait);
    assert!(store.unblock_release(first));
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Wait);
    assert!(store.unblock_release(second));
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
}

#[test]
fn queued_area_is_published_while_an_old_blocker_waits() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let store = Store::new();
    store.retire_module_area(VecHeap::new().move_literals(std::iter::empty()));
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: true }
    );
    let block = store.block_release(0);
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: false }
    );
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Wait);
    store.retire_module_area(VecHeap::new().move_literals(std::iter::empty()));
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: true }
    );
    similar_asserts::assert_eq!(store.freed_literal_areas(), 0);
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Wait);
    assert!(store.unblock_release(block));
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: false }
    );
    similar_asserts::assert_eq!(store.freed_literal_areas(), 1);
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
    similar_asserts::assert_eq!(store.freed_literal_areas(), 2);
}

#[test]
fn info_matches_erl() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let reference = RefErl::start().expect("OTP 29.1.1 erl is required");
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let baseline = super::info(&store);
    let ref_baseline = info_fields(reference.call("persistent_term", "info", &[]));
    let key = Term::small(81).unwrap();
    updater.put(key, Term::small(82).unwrap()).unwrap();
    reference.call(
        "persistent_term",
        "put",
        &[OwnedTerm::Int(81), OwnedTerm::Int(82)],
    );
    let actual = super::info(&store);
    let expected = info_fields(reference.call("persistent_term", "info", &[]));
    similar_asserts::assert_eq!(
        actual.0 as i64 - baseline.0 as i64,
        expected.0 - ref_baseline.0
    );
    similar_asserts::assert_eq!(
        actual.1 as i64 - baseline.1 as i64,
        expected.1 - ref_baseline.1
    );
}

#[test]
fn get_default_vs_erl() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let reference = RefErl::start().expect("OTP 29.1.1 erl is required");
    let store = Store::new();
    let key = Term::small(93).unwrap();
    let default = Term::small(94).unwrap();
    let actual = store.get(key).unwrap_or(default);
    similar_asserts::assert_eq!(to_owned(actual).unwrap(), OwnedTerm::Int(94));
    similar_asserts::assert_eq!(
        reference.call(
            "persistent_term",
            "get",
            &[OwnedTerm::Int(93), OwnedTerm::Int(94)]
        ),
        CallResult::Ok(OwnedTerm::Int(94))
    );
}

#[test]
fn put_same_value_is_noop_like_erl() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let reference = RefErl::start().expect("OTP 29.1.1 erl is required");
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let key = Term::small(101).unwrap();
    let value = Term::small(102).unwrap();
    updater.put(key, value).unwrap();
    let after_first = super::info(&store);
    updater.put(key, value).unwrap();
    similar_asserts::assert_eq!(super::info(&store), after_first);

    let args = [OwnedTerm::Int(101), OwnedTerm::Int(102)];
    similar_asserts::assert_eq!(
        reference.call("persistent_term", "put", &args),
        CallResult::Ok(OwnedTerm::atom("ok"))
    );
    let after_first = info_fields(reference.call("persistent_term", "info", &[]));
    similar_asserts::assert_eq!(
        reference.call("persistent_term", "put", &args),
        CallResult::Ok(OwnedTerm::atom("ok"))
    );
    similar_asserts::assert_eq!(
        info_fields(reference.call("persistent_term", "info", &[])),
        after_first
    );
}

#[test]
fn release_get_10k_entries_reports_ns_per_op() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let store = Store::new();
    let mut updater = Updater::new(&store);
    for index in 0..10_000 {
        updater
            .put(Term::small(index).unwrap(), Term::small(index + 1).unwrap())
            .unwrap();
    }
    let iterations = 2_000_000_u64;
    let started = Instant::now();
    let mut checksum = 0_i64;
    for index in 0..iterations {
        let key = Term::small((index % 10_000) as i64).unwrap();
        checksum += std::hint::black_box(store.get(std::hint::black_box(key)).unwrap())
            .as_small()
            .unwrap();
    }
    let ns = started.elapsed().as_nanos() / u128::from(iterations);
    eprintln!("persistent_term get/1 (10k entries): {ns} ns/op");
    similar_asserts::assert_eq!(checksum, 10_001_000_i64 * 1_000);
    if !cfg!(debug_assertions) {
        assert!(ns <= 30, "get latency {ns} ns/op exceeds 30 ns/op");
    }
}

#[test]
fn the_collector_activates_queued_areas_in_order_and_releases_on_the_next_switch() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let key = Term::small(2).unwrap();
    let mut heap = VecHeap::new();
    let value = TermBuilder::new(&mut heap).tuple(&[key]).unwrap();
    updater.put(key, value).unwrap();
    let persistent_literal = store.get(key).unwrap();
    updater.put(key, key).unwrap();
    updater.thread_progress();
    let mut area = VecHeap::new();
    let mut literal = TermBuilder::new(&mut area)
        .tuple(&[Term::small(23).unwrap()])
        .unwrap();
    let area = area.move_literals(std::iter::once(&mut literal));
    let module_area = area.as_ptr();
    store.retire_module_area(area);
    similar_asserts::assert_eq!(store.retired_count(), 2);

    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: true }
    );
    let first = arinsal_term::raw::copy_literal_area_ptr();
    assert!(!first.is_null());
    assert!(first != module_area);
    assert!(arinsal_term::copy_literal_areas().has_purge_area());
    assert!(arinsal_term::copy_literal_areas().keeps(literal.tagged_word() & !7));
    assert!(!arinsal_term::copy_literal_areas().keeps(persistent_literal.tagged_word() & !7));
    assert!(arinsal_term::copy_literal_areas().contains(persistent_literal));
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: true }
    );
    similar_asserts::assert_eq!(arinsal_term::raw::copy_literal_area_ptr(), module_area);
    assert!(arinsal_term::copy_literal_areas().contains(literal));
    assert!(!arinsal_term::copy_literal_areas().contains(persistent_literal));
    assert!(arinsal_term::copy_literal_areas().has_purge_area());
    assert!(!arinsal_term::copy_literal_areas().keeps(literal.tagged_word() & !7));
    assert!(store.has_retired());
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: false }
    );
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
    assert!(!store.has_retired());
    assert!(arinsal_term::raw::copy_literal_area_ptr().is_null());
    assert!(!arinsal_term::copy_literal_areas().has_purge_area());
    similar_asserts::assert_eq!(store.freed_literal_areas(), 2);
}

#[test]
fn immediate_values_need_no_collection() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let key = Term::small(1).unwrap();
    updater.put(key, Term::small(5).unwrap()).unwrap();
    assert!(updater.erase(key));
    updater.thread_progress();
    assert!(!store.has_retired());
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
}

#[test]
fn retired_storage_drops_after_the_switch_and_thread_progress() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let store = Store::new();
    let mut updater = Updater::new(&store);
    let key = Term::small(1).unwrap();
    let mut heap = VecHeap::new();
    let value = TermBuilder::new(&mut heap).tuple(&[key]).unwrap();
    updater.put(key, value).unwrap();
    updater.put(key, Term::small(2).unwrap()).unwrap();
    assert!(
        !store.has_retired(),
        "publication precedes thread-progress deletion"
    );
    updater.thread_progress();
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: true }
    );
    assert!(!arinsal_term::raw::copy_literal_area_ptr().is_null());
    similar_asserts::assert_eq!(store.freed_literal_areas(), 0);
    similar_asserts::assert_eq!(
        store.collector_switch(),
        RlaSwitch::Publish { new_area: false }
    );
    assert!(arinsal_term::raw::copy_literal_area_ptr().is_null());
    similar_asserts::assert_eq!(store.freed_literal_areas(), 0);
    similar_asserts::assert_eq!(store.collector_switch(), RlaSwitch::Done);
    similar_asserts::assert_eq!(store.freed_literal_areas(), 1);
}
