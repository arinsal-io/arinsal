//! A local pid compares as a pid of `erts_this_node` against external pids: serial, number,
//! then node name, then creation (utils.c erts_cmp_compound, pid_common).

#[path = "../src/test_support.rs"]
mod test_support;

use arinsal_term::{Node, ProcessHeap, Term, TermBuilder, cmp, global_atoms, set_this_node};

#[test]
fn local_pid_orders_against_external_pids_by_node_name() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    arinsal_term::init_global_literals();
    arinsal_term::init_atom_table();
    let this = global_atoms().intern("pidorder_m@localhost").unwrap();
    set_this_node(this, 4);
    let before = Node::new(global_atoms().intern("pidorder_a@localhost").unwrap(), 7);
    let after = Node::new(global_atoms().intern("pidorder_z@localhost").unwrap(), 7);
    let same_name = Node::new(this, 9);
    let mut heap = ProcessHeap::with_words(1024);
    let local = Term::pid(60, 0).unwrap();
    let mut builder = TermBuilder::new(&mut heap);
    let a = builder.external_pid(before, 60, 0);
    let z = builder.external_pid(after, 60, 0);
    let later_creation = builder.external_pid(same_name, 60, 0);
    // Same serial and number, so the node name decides.
    assert!(cmp(a, local) < 0);
    assert!(cmp(local, a) > 0);
    assert!(cmp(local, z) < 0);
    assert!(cmp(z, local) > 0);
    // Same name: the creation decides.
    assert!(cmp(local, later_creation) < 0);
    // The number is compared before the node.
    assert!(cmp(Term::pid(59, 0).unwrap(), z) < 0);
}

#[path = "support/mod.rs"]
mod support;
