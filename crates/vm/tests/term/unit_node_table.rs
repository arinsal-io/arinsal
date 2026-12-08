//! Unit tests of `arinsal_term` (`crates/term/src/node_table.rs`), on the runtime of the one VM image.

use arinsal_term::*;
use std::time::{Duration, Instant};

fn atom(name: &str) -> Atom {
    arinsal_term::global_atoms().intern(name).unwrap()
}

#[test]
fn one_entry_per_sysname_and_creation() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    set_node_tab_delete_delay(0);
    let name = atom("node_table_unit_a@127.0.0.1");
    let a = Node::new(name, 7);
    let b = Node::new(name, 7);
    assert_eq!(a, b);
    assert_eq!(a.refc(), 2);
    let c = Node::new(name, 8);
    assert_ne!(a, c);
    drop(b);
    assert_eq!(a.refc(), 1);
    let d = a.clone();
    assert_eq!(a.refc(), 2);
    drop(d);
    assert!(node_table_entries().contains(&(name, 7)));
    drop(a);
    drop(c);
    assert!(!node_table_entries().contains(&(name, 7)));
    assert!(!node_table_entries().contains(&(name, 8)));
}

#[test]
fn deleted_entry_is_recreated() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    set_node_tab_delete_delay(0);
    let name = atom("node_table_unit_b@127.0.0.1");
    drop(Node::new(name, 1));
    assert!(!node_table_entries().contains(&(name, 1)));
    let again = Node::new(name, 1);
    assert_eq!(again.refc(), 1);
    assert_eq!((again.sysname(), again.creation()), (name, 1));
}

/// Wait for the scheduler's `erl_hl_timer` to run the delete timer that `condition` observes.
fn until(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "node table delete timer never ran"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn delayed_delete_rechecks_the_reference_count() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    // Long enough that the checks right after each drop run before the timer fires.
    const DELAY: Duration = Duration::from_millis(1000);
    set_node_tab_delete_delay(DELAY.as_millis() as i64);
    let name = atom("node_table_unit_delayed@127.0.0.1");
    let dropped = Instant::now();
    drop(Node::new(name, 2));
    assert!(node_table_entries().contains(&(name, 2)));

    // The entry is looked up again while its delete timer is pending: the timer's
    // `try_delete_node` releases one count and finds the entry still referenced.
    let again = Node::new(name, 2);
    assert_eq!(again.refc(), 2);
    until(|| again.refc() == 1);
    assert!(dropped.elapsed() >= DELAY);
    assert!(node_table_entries().contains(&(name, 2)));

    let dropped = Instant::now();
    drop(again);
    assert!(node_table_entries().contains(&(name, 2)));
    until(|| !node_table_entries().contains(&(name, 2)));
    assert!(dropped.elapsed() >= DELAY);
    set_node_tab_delete_delay(0);
}
