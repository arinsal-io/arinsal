//! Unit tests of `arinsal_term::monitor_link` (erl_monitor_link.h), on the runtime of the one VM
//! image.

use arinsal_erts_process::unique;
use arinsal_term::Term;
use arinsal_term::message::sigtag;
use arinsal_term::monitor_link::*;
use similar_asserts::assert_eq;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ptr::NonNull;

/// The signal value of the monitor tests: a half in transit becomes a handle again.
struct Half;

impl arinsal_term::message::SignalHost for Half {
    unsafe fn take_host(_: usize, _: NonNull<u8>) -> Self {
        unreachable!("monitor tests take halves with `take_signal_half`")
    }
}

impl HalfSignal<u32, u32> for Half {
    fn from_half(half: Monitor<u32, u32>, _: bool) -> Self {
        drop(half);
        Half
    }

    fn from_link_signal(_: NonNull<u8>) -> Self {
        unreachable!("monitor tests do not materialize link signals")
    }

    fn from_unlink_signal(_: Term, _: u64, _: bool) -> Self {
        unreachable!("monitor tests do not materialize unlink signals")
    }
}

type TestMonitor = Monitor<u32, u32>;

fn next_random(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// An internal pid word with permuted table data `pixdata`.
fn pid(pixdata: u64) -> Term {
    Term::pid_from_pixdata(pixdata)
}

fn port(number: u64) -> Term {
    Term::port(number).unwrap()
}

fn external(heap: &mut arinsal_term::VecHeap, number: u32) -> Term {
    let name = arinsal_term::global_atoms()
        .intern("links@localhost")
        .unwrap();
    arinsal_term::TermBuilder::new(heap).external_pid(arinsal_term::Node::new(name, 3), number, 0)
}

#[test]
fn external_links_share_the_link_tree_with_internal_ones() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = arinsal_term::VecHeap::default();
    let mut tree = MonLnkTree::<Link>::default();
    for other in [5_u64, 1, 9] {
        tree.insert(Link::create(node_type::LINK_PROC, pid(other), 0));
    }
    let mut dist_halves = Vec::new();
    for number in [40_u32, 2, 17] {
        let (link, dist) = tree.lookup_create_external(
            node_type::LINK_DIST_PROC,
            pid(5),
            external(&mut heap, number),
        );
        assert!(link.view().is_external());
        dist_halves.push(dist.expect("created"));
    }
    tree.insert(Link::create(node_type::LINK_PORT, port(4), 0));
    // A second lookup-create finds the link by an equal pid stored elsewhere.
    let probe = external(&mut heap, 17);
    let (found, dist) = tree.lookup_create_external(node_type::LINK_DIST_PROC, pid(5), probe);
    assert!(dist.is_none());
    assert!(arinsal_term::exact_eq(
        found.view().external_pid().unwrap(),
        probe
    ));
    assert_eq!(found.view().external_local(), Some(pid(5)));
    // ml_cmp_keys: internal pid < internal port < external pid, whatever the words.
    let order = tree
        .iter()
        .map(|link| link.is_external())
        .collect::<Vec<_>>();
    assert_eq!(order.iter().filter(|external| **external).count(), 3);
    assert_eq!(tree.iter().count(), 7);
    assert!(PidOrder::compare(port(4), probe).is_lt());
    assert!(PidOrder::compare(pid(1 << 59), port(0)).is_lt());
    assert!(PidOrder::compare(pid(1 << 59), probe).is_lt());
    assert!(PidOrder::compare(probe, pid(1)).is_gt());
    assert!(PidOrder::compare(pid(9), pid(5)).is_gt());
    assert!(tree.get(pid(9)).is_some_and(|link| !link.is_external()));
    assert!(tree.get(port(4)).is_some());
    assert!(tree.get(pid(4)).is_none());
    assert!(tree.get_external(external(&mut heap, 3)).is_none());
    let removed = tree
        .remove_external(external(&mut heap, 2))
        .expect("present");
    let dist = dist_halves.remove(1);
    Link::release_both(removed, dist);
    assert!(tree.get_external(external(&mut heap, 2)).is_none());
    // The tree drops the proc halves; the dist halves are released on their own.
    drop(dist_halves);
}

#[test]
fn dist_halves_enter_and_leave_the_connection_list() {
    arinsal_vm::nif_test_support::run_on_normal_scheduler(|| {
        let mut heap = arinsal_term::VecHeap::default();
        let mld = MonLnkDistPtr::new(42);
        mld.set_connection_id(7);
        let mut tree = MonLnkTree::<Link>::default();
        for number in [1_u32, 2, 3] {
            let (_, dist) = tree.lookup_create_external(
                node_type::LINK_DIST_PROC,
                pid(11),
                external(&mut heap, number),
            );
            assert!(dist.expect("created").dist_insert(mld).is_ok());
        }
        // erts_link_dist_delete through the proc half: removed once, then not in the list.
        let link = tree
            .remove_external(external(&mut heap, 2))
            .expect("present");
        assert_eq!(
            link.view().external_dist().map(|d| d.connection_id),
            Some(7)
        );
        assert_eq!(link.dist_delete_other(), 1);
        assert_eq!(link.dist_delete_other(), 0);
        link.release_external(1);
        // Connection down: the remaining dist halves come out in insertion order, and a
        // later delete through a proc half finds the connection dead.
        let mut cleanup = mld.mark_dead();
        let mut cursor = MonLnkListYieldState::default();
        let mut taken = Vec::new();
        let mut collect = |link, _| {
            taken.push(link);
            1
        };
        assert_eq!(
            cleanup.links_foreach_delete_yielding(&mut cursor, 1, &mut collect),
            0
        );
        assert_eq!(
            cleanup.links_foreach_delete_yielding(&mut cursor, 1, collect),
            1
        );
        let pids = taken
            .iter()
            .map(
                |half| match half.view().external_pid().and_then(Term::identity) {
                    Some(arinsal_term::Identity::Pid { index, .. }) => Some(index),
                    _ => None,
                },
            )
            .collect::<Vec<_>>();
        assert_eq!(pids, [Some(1), Some(3)]);
        assert!(!mld.is_alive());
        let link = tree
            .remove_external(external(&mut heap, 1))
            .expect("present");
        assert_eq!(link.dist_delete_other(), 0);
        link.release_external(0);
        let (_, dist) =
            tree.lookup_create_external(node_type::LINK_DIST_PROC, pid(11), external(&mut heap, 9));
        assert!(dist.expect("created").dist_insert(mld).is_err());
        cleanup.release();
        drop(taken);
    });
}

/// bif.c link_opt `replace`: an unlinking link of an old connection is replaced in the
/// tree by a fresh one inserted in the new connection; the old dist half leaves the old
/// list, and a replacement on a dead connection gets a dead dist of its own.
#[test]
fn unlinking_link_of_an_old_connection_is_replaced() {
    arinsal_vm::nif_test_support::run_on_normal_scheduler(|| {
        let mut heap = arinsal_term::VecHeap::default();
        let remote = external(&mut heap, 5);
        let old = MonLnkDistPtr::new(42);
        old.set_connection_id(1);
        let new = MonLnkDistPtr::new(42);
        new.set_connection_id(2);
        let mut tree = MonLnkTree::<Link>::default();
        let (mut link, dist) =
            tree.lookup_create_external(node_type::LINK_DIST_PROC, pid(11), remote);
        link.set_unlinking(7);
        assert!(dist.expect("created").dist_insert(old).is_ok());
        let (proc_half, dist_half) =
            Link::create_external(node_type::LINK_DIST_PROC, pid(11), remote);
        let replaced = tree.remove_external(remote).expect("present");
        let deleted = replaced.dist_delete_other();
        assert_eq!(deleted, 1);
        replaced.release_external(deleted);
        tree.insert(proc_half);
        assert!(dist_half.dist_insert(new).is_ok());
        let mut old_cleanup = old.mark_dead();
        assert_eq!(
            old_cleanup.links_foreach_delete_yielding(
                &mut MonLnkListYieldState::default(),
                1,
                |_, _| panic!("old link survived replacement"),
            ),
            1
        );
        old_cleanup.release();
        let view = tree.get_external(remote).expect("replaced");
        assert_eq!(view.unlinking(), 0);
        assert_eq!(view.external_dist().map(|d| d.connection_id), Some(2));
        let mut count = 0;
        let mut new_cleanup = new.mark_dead();
        new_cleanup.links_foreach_delete_yielding(
            &mut MonLnkListYieldState::default(),
            1,
            |_, _| {
                count += 1;
                1
            },
        );
        new_cleanup.release();
        assert_eq!(count, 1);
        // Not connected: the replacement carries a dead dist and its dist half is the one
        // the `noconnection` exit is built from.
        let other = external(&mut heap, 6);
        let (proc_half, mut dist_half) =
            Link::create_external(node_type::LINK_DIST_PROC, pid(11), other);
        dist_half.view_mut().set_dead_dist(42);
        tree.insert(proc_half);
        let view = dist_half.view();
        assert_eq!(view.external_dist().map(|d| d.connection_id), Some(!0));
        assert_eq!(view.external_local(), Some(pid(11)));
        drop(dist_half);
        let link = tree.remove_external(other).expect("present");
        assert_eq!(link.dist_delete_other(), 0);
        link.release_external(0);
    });
}

/// erl_monitor_link.h erts_link_dist_delete: a link that never got a dist record (bif.c
/// link_opt to an old incarnation of this node, `elnk->dist == NULL`) answers -1, and the
/// dist half's reference, which stayed with the link, is released with the proc half.
#[test]
fn link_without_dist_record_releases_both_halves() {
    arinsal_vm::nif_test_support::run_on_normal_scheduler(|| {
        let mut heap = arinsal_term::VecHeap::default();
        let other = external(&mut heap, 8);
        let mut tree = MonLnkTree::<Link>::default();
        let (_, dist) = tree.lookup_create_external(node_type::LINK_DIST_PROC, pid(11), other);
        std::mem::forget(dist.expect("created"));
        let link = tree.remove_external(other).expect("present");
        assert!(link.view().external_dist().is_none());
        let deleted = link.dist_delete_other();
        assert_eq!(deleted, -1);
        link.release_external(deleted);
    });
}

#[test]
fn dead_dist_and_unlinking_live_in_the_external_link() {
    arinsal_vm::nif_test_support::run_on_normal_scheduler(|| {
        let mut heap = arinsal_term::VecHeap::default();
        let remote = external(&mut heap, 1);
        let mut tree = MonLnkTree::<Link>::default();
        let (mut link, dist) =
            tree.lookup_create_external(node_type::LINK_DIST_PROC, pid(11), remote);
        link.set_dead_dist(42);
        link.set_unlinking(99);
        let mut dist = dist.expect("created");
        let view = dist.view();
        let mld = view.external_dist().expect("dead dist");
        assert_eq!(mld.nodename(), 42);
        assert_eq!(mld.connection_id, !0);
        assert!(!mld.is_alive());
        assert_eq!(view.unlinking(), 99);
        dist.view_mut().set_unlinking(0);
        assert_eq!(tree.get_external(remote).expect("present").unlinking(), 0);
    });
}

#[test]
fn link_tree_matches_a_btree_map_under_random_inserts_and_removes() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();

    let mut tree = MonLnkTree::<Link>::default();
    let mut model = BTreeMap::new();
    let mut state = 0x9E37_79B9_7F4A_7C15;
    for step in 0..20_000u64 {
        let key = next_random(&mut state) % 512;
        if next_random(&mut state).is_multiple_of(3) {
            let removed = tree.remove(pid(key)).map(|link| link.view().unlinking());
            assert_eq!(removed, model.remove(&key));
        } else {
            let existing = model.get(&key).copied();
            let (mut link, created) = tree.lookup_create(pid(key), || {
                assert!(existing.is_none(), "create called for an existing key");
                Link::create(node_type::LINK_PROC, pid(key), 0)
            });
            assert_eq!(created, existing.is_none());
            if created {
                link.set_unlinking(step);
                model.insert(key, step);
            }
        }
        assert_eq!(
            tree.get(pid(key)).map(LinkRef::unlinking),
            model.get(&key).copied()
        );
    }
    let mut keys: Vec<u64> = tree.iter().map(|link| link.other().word() >> 4).collect();
    keys.sort_unstable();
    assert_eq!(keys, model.keys().copied().collect::<Vec<_>>());
    assert_eq!(tree.drain().count(), model.len());
    assert!(tree.is_empty());
}

/// erl_rbtree.h `foreach_unordered__`: the budget is checked before every node but the one a
/// yielded walk resumes at, a finished walk never returns zero, and an empty tree returns the
/// budget as it was.
#[test]
fn tree_delete_walk_checks_the_budget_before_each_node_but_the_resumed_one() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut tree = MonLnkTree::<Link>::default();
    for key in 1..=3 {
        tree.insert(Link::create(node_type::LINK_PROC, pid(key), 0));
    }
    let mut yield_state = None;
    let mut seen = Vec::new();
    let mut walk = |tree: &mut MonLnkTree<Link>, yield_state: &mut _, reds| {
        let left = tree.foreach_delete_yielding(yield_state, reds, |link, reds| {
            seen.push((link.view().other().word() >> 4, reds));
            1
        });
        (left, std::mem::take(&mut seen))
    };
    assert_eq!(walk(&mut tree, &mut yield_state, 0), (0, vec![]));
    assert!(tree.is_empty() && yield_state.is_some());
    assert_eq!(walk(&mut tree, &mut yield_state, 0), (0, vec![(1, 0)]));
    assert_eq!(
        walk(&mut tree, &mut yield_state, 5),
        (3, vec![(3, 5), (2, 4)])
    );
    assert!(yield_state.is_none());
    assert_eq!(walk(&mut tree, &mut yield_state, 7), (7, vec![]));
}

/// `erts_debug_link_tree_destroying_foreach`: a yielded delete walk still holds exactly the
/// links it has not handed to its callback, which is what the node reference table of an
/// exiting process counts.
#[test]
fn yielded_tree_delete_walk_shows_the_links_it_still_holds() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let key = |term: Term| term.word() >> 4;
    let mut tree = MonLnkTree::<Link>::default();
    for number in 1..=100 {
        tree.insert(Link::create(node_type::LINK_PROC, pid(number), 0));
    }
    let mut yield_state = None;
    let mut deleted = Vec::new();
    loop {
        tree.foreach_delete_yielding(&mut yield_state, 7, |link, _| {
            deleted.push(key(link.view().other()));
            1
        });
        let Some(state) = yield_state.as_mut() else {
            break;
        };
        let mut keys = deleted.clone();
        state.debug_destroying_foreach(|link| keys.push(key(link.other())));
        keys.sort_unstable();
        assert_eq!(keys, (1..=100).collect::<Vec<_>>());
    }
    assert_eq!(deleted.len(), 100);
}

/// `(&arg->root, func, arg, ...)`: the member root is cleared by the first call, the callback
/// writes its argument, and a resumed walk leaves what the member holds then.
#[test]
fn tree_delete_walk_of_a_member_root_clears_it_on_the_first_call_only() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    struct Context {
        links: MonLnkTree<Link>,
        seen: Vec<u64>,
    }
    let mut context = Context {
        links: MonLnkTree::default(),
        seen: Vec::new(),
    };
    for key in 1..=3 {
        context
            .links
            .insert(Link::create(node_type::LINK_PROC, pid(key), 0));
    }
    let mut yield_state = None;
    let mut walk = |context: &mut Context, reds| {
        MonLnkTree::foreach_delete_yielding_member(
            context,
            |context| &mut context.links,
            &mut yield_state,
            reds,
            |link: Link, context, _| {
                context.seen.push(link.view().other().word() >> 4);
                1
            },
        )
    };
    assert_eq!(walk(&mut context, 1), 0);
    assert!(context.links.is_empty());
    context
        .links
        .insert(Link::create(node_type::LINK_PROC, pid(4), 0));
    assert_eq!(walk(&mut context, 5), 3);
    assert_eq!(context.seen, [1, 3, 2]);
    assert!(!context.links.is_empty());
}

#[test]
fn foreach_visits_both_subtrees_before_the_node() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut tree = MonLnkTree::<Link>::default();
    for key in 1..=7 {
        tree.insert(Link::create(node_type::LINK_PROC, pid(key), 0));
    }
    // Inserting 1..=7 in order gives root 2 with subtrees {1} and {4: 3, {6: 5, 7}}.
    let order: Vec<u64> = tree.iter().map(|link| link.other().word() >> 4).collect();
    assert_eq!(order, vec![1, 3, 5, 7, 6, 4, 2]);
}

#[test]
fn lookup_insert_returns_the_duplicate() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut tree = MonLnkTree::<Link>::default();
    tree.insert(Link::create(node_type::LINK_PROC, pid(5), 0));
    let duplicate = tree
        .lookup_insert(Link::create(
            node_type::LINK_PROC,
            pid(5),
            node_flag::PRIO_ML,
        ))
        .unwrap_err();
    assert_eq!(duplicate.view().flags() & node_flag::IN_TABLE, 0);
    assert_eq!(tree.get(pid(5)).unwrap().flags() & node_flag::PRIO_ML, 0);
}

/// erts_monitor_dist_insert / erts_monitor_dist_delete / con_monitor_link_seq_cleanup:
/// origin halves by pid go into the connection list, origin halves by name into the
/// name tree; a target half takes its origin out through the shared data, a dead
/// connection keeps nothing.
#[test]
fn monitor_origin_halves_enter_and_leave_the_connection() {
    arinsal_vm::nif_test_support::run_on_normal_scheduler(|| {
        let mld = MonLnkDistPtr::new(42);
        mld.set_connection_id(7);
        let mut targets = Vec::new();
        let named = Term::atom(arinsal_term::atoms::UNDEFINED);
        for (reference, name) in [(1_u64, Term::NIL), (2, named), (3, Term::NIL), (4, named)] {
            let (origin, target) = TestMonitor::create(
                node_type::MONITOR_DIST_PROC,
                InlineReference::ordinary(reference).term(),
                Term::NIL,
                pid(11),
                name,
                None,
            );
            assert!(mld.monitor_insert(origin).is_ok());
            targets.push(target);
        }
        // DOP_DEMONITOR_P by name: looked up in the name tree only.
        assert!(
            mld.name_monitor_remove::<u32, u32, ()>(InlineReference::ordinary(1).term())
                .is_none()
        );
        let named = mld
            .name_monitor_remove::<u32, u32, ()>(InlineReference::ordinary(2).term())
            .expect("named");
        assert_eq!(named.view().other(), pid(11));
        assert!(mld.monitor_delete_other(&targets[1]).is_none());
        TestMonitor::release_both(named, targets.remove(1));
        // Demonitor through the target half: removed once.
        let origin = mld.monitor_delete_other(&targets[0]).expect("in the list");
        assert!(mld.monitor_delete_other(&targets[0]).is_none());
        TestMonitor::release_both(origin, targets.remove(0));
        // Connection down: the list (reference 3), then the name tree (reference 4).
        let mut cleanup = mld.mark_dead();
        let mut taken = Vec::<TestMonitor>::new();
        cleanup.monitors_foreach_delete_yielding(
            &mut MonLnkListYieldState::default(),
            1,
            |monitor, _| {
                taken.push(monitor);
                1
            },
        );
        cleanup.name_monitors_foreach_delete_yielding(&mut None, 1, |monitor, _| {
            taken.push(monitor);
            1
        });
        let references = taken
            .iter()
            .map(|half| half.view().reference())
            .collect::<Vec<_>>();
        assert_eq!(references, [3, 4]);
        assert!(!mld.is_alive());
        assert!(mld.monitor_delete_other(&targets[0]).is_none());
        let (origin, _target) = TestMonitor::create(
            node_type::MONITOR_DIST_PROC,
            InlineReference::ordinary(5).term(),
            Term::NIL,
            pid(11),
            Term::NIL,
            None,
        );
        assert!(mld.monitor_insert(origin).is_err());
        cleanup.release();
        drop(taken);
    });
}

#[test]
fn dist_monitor_cleanup_resumes_both_intrusive_trees() {
    use similar_asserts::assert_eq;
    arinsal_vm::nif_test_support::run_on_normal_scheduler(|| {
        let dist = MonLnkDistPtr::new(42);
        dist.set_connection_id(7);
        let mut live_halves = Vec::<TestMonitor>::new();
        for id in 1..=3 {
            let reference = InlineReference::ordinary(id);
            let (origin, target) = TestMonitor::create(
                node_type::MONITOR_DIST_PROC,
                reference.term(),
                Term::NIL,
                pid(11),
                Term::atom(arinsal_term::atoms::UNDEFINED),
                None,
            );
            assert!(dist.monitor_insert(origin).is_ok());
            live_halves.push(target);
            let (origin, target) = TestMonitor::create(
                node_type::MONITOR_DIST_PROC,
                reference.term(),
                pid(11),
                Term::atom(arinsal_term::atoms::PENDING),
                Term::NIL,
                None,
            );
            origin.set_dist(dist);
            dist.with_pend_spawn_exit(|tree| tree.insert(target))
                .unwrap();
            live_halves.push(origin);
        }
        let mut cleanup = dist.mark_dead();
        let mut cursor = None;
        let mut seen = Vec::new();
        for (visited, remaining) in [(1, 0), (2, 0), (3, 1)] {
            assert_eq!(
                cleanup.name_monitors_foreach_delete_yielding(
                    &mut cursor,
                    40,
                    |half: TestMonitor, _| {
                        seen.push(half.view().reference());
                        40
                    }
                ),
                remaining
            );
            assert_eq!(seen.len(), visited);
        }
        assert!(cursor.is_none());
        assert_eq!(seen, [1, 3, 2]);
        seen.clear();
        for (visited, remaining) in [(1, 0), (2, 0), (3, 1)] {
            assert_eq!(
                cleanup.pend_spawn_exit_foreach_delete_yielding(
                    &mut cursor,
                    1,
                    |half: TestMonitor, _| {
                        seen.push(half.view().reference());
                        1
                    }
                ),
                remaining
            );
            assert_eq!(seen.len(), visited);
        }
        assert!(cursor.is_none());
        assert_eq!(seen, [1, 3, 2]);
        cleanup.release();
    });
}

#[test]
fn monitor_node_down_removes_the_origin_for_its_connection() {
    use similar_asserts::assert_eq;
    arinsal_vm::nif_test_support::run_on_normal_scheduler(|| {
        let node = Term::atom(arinsal_term::Atom(42));
        let mut origins = MonLnkTree::<TestMonitor>::default();
        let first = MonLnkDistPtr::new(42);
        first.set_connection_id(1);
        let second = MonLnkDistPtr::new(42);
        second.set_connection_id(2);
        let third = MonLnkDistPtr::new(42);
        third.set_connection_id(3);
        let take_target = |dist: MonLnkDistPtr| {
            let mut target = None;
            let mut cleanup = dist.mark_dead();
            cleanup.monitors_foreach_delete_yielding(
                &mut MonLnkListYieldState::default(),
                40,
                |monitor: TestMonitor, _| {
                    assert!(target.replace(monitor).is_none());
                    40
                },
            );
            cleanup.release();
            target.unwrap()
        };
        origins.monitor_node(pid(11), node, first);
        origins.monitor_node(pid(11), node, first);
        let first_target = take_target(first);
        origins.monitor_node(pid(11), node, second);
        let (first_origin, cost) = origins.remove_node_monitor_down(&first_target);
        assert_eq!(cost, 4);
        assert_eq!(first_origin.view().node_monitor_count(), 2);
        TestMonitor::release_both(first_origin, first_target);
        assert_eq!(origins.get(node).unwrap().dist().connection_id, 2);

        let second_target = take_target(second);
        origins.monitor_node(pid(11), node, third);
        origins.demonitor_node(node);
        third.mark_dead().release();
        assert_eq!(origins.get(node).unwrap().dist().connection_id, 2);
        let (second_origin, cost) = origins.remove_node_monitor_down(&second_target);
        assert_eq!(cost, 1);
        assert_eq!(second_origin.view().node_monitor_count(), 1);
        TestMonitor::release_both(second_origin, second_target);
        assert!(origins.is_empty());
    });
}

#[test]
fn monitor_halves_share_one_allocation_and_free_with_the_last() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let (origin, target) = TestMonitor::create(
        node_type::MONITOR_PROC,
        InlineReference::ordinary(77).term(),
        pid(1),
        pid(2),
        Term::NIL,
        Term::small(9),
    );
    assert!(
        origin.to_data() == target.to_data()
            && origin.view().is_target() != target.view().is_target()
    );
    assert_eq!(origin.view().other(), pid(2));
    assert_eq!(target.view().other(), pid(1));
    assert!(target.view().is_target());
    assert_eq!(target.view().tag(), Term::small(9));
    assert!(matches!(
        origin.view().origin_state(),
        Some(OriginMonitor::Process(_))
    ));
    assert!(target.view().origin_state().is_none());
    assert_eq!(origin.view().reference(), 77);
    drop(origin);
    assert_eq!(target.view().tag(), Term::small(9));
    drop(target);
}

#[test]
fn monitor_tree_and_list_hold_the_two_halves() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut origins = MonLnkTree::<TestMonitor>::default();
    let mut targets = MonitorList::<u32, u32>::default();
    let mut sent = Vec::new();
    for reference in 0..64u64 {
        let (origin, target) = TestMonitor::create(
            node_type::MONITOR_PROC,
            InlineReference::ordinary(unique::ordinary_ref_key([reference as u32, 1, 0])).term(),
            pid(1),
            pid(2),
            Term::NIL,
            Term::small(reference as i64),
        );
        origins.insert(origin);
        targets.insert(target);
        sent.push(unique::ordinary_ref_key([reference as u32, 1, 0]));
    }
    assert_eq!(targets.iter().count(), 64);
    for (index, reference) in sent.iter().enumerate() {
        let mut origin = origins
            .remove(InlineReference::ordinary(*reference).term())
            .expect("origin half");
        origin.add_flags(node_flag::PRIO_ML);
        let target = targets.remove_target_of(&origin).expect("target half");
        assert!(
            target.to_data() == origin.to_data()
                && target.view().is_target() != origin.view().is_target()
        );
        assert_eq!(target.view().tag(), Term::small(index as i64));
        assert_eq!(
            origin.view().flags() & node_flag::PRIO_ML,
            node_flag::PRIO_ML
        );
        assert_eq!(target.view().flags() & node_flag::PRIO_ML, 0);
        assert!(targets.remove_target_of(&origin).is_none());
        if index % 2 == 0 {
            drop(origin);
            drop(target);
        } else {
            drop(target);
            drop(origin);
        }
    }
    assert!(origins.is_empty());
    assert!(targets.is_empty());
}

#[test]
fn a_half_in_transit_becomes_a_handle_once() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let (origin, target) = TestMonitor::create(
        node_type::MONITOR_DIST_PROC,
        InlineReference::ordinary(5).term(),
        pid(1),
        pid(2),
        Term::NIL,
        Term::small(7),
    );
    let signal = MonitorData::half_signal::<Half>(target);
    similar_asserts::assert_eq!(sigtag::ty(signal.tag()), node_type::MONITOR_DIST_PROC);
    let target = MonitorData::take_signal_half(signal);
    assert!(
        target.to_data() == origin.to_data()
            && target.view().is_target() != origin.view().is_target()
    );
    let signal = MonitorData::half_signal::<Half>(origin);
    similar_asserts::assert_eq!(sigtag::ty(signal.tag()), node_type::MONITOR_DIST_PROC);
    let origin = MonitorData::take_signal_half(signal);
    similar_asserts::assert_eq!(origin.view().reference(), 5);
    drop(target);
    assert_eq!(origin.view().tag(), Term::small(7));
}

#[test]
fn a_target_is_removed_from_its_process_list() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut first = MonitorList::<u32, u32>::default();
    let second = MonitorList::<u32, u32>::default();
    let (origin, target) = TestMonitor::create(
        node_type::MONITOR_PROC,
        InlineReference::ordinary(1).term(),
        pid(1),
        pid(2),
        Term::NIL,
        None,
    );
    first.insert(target);
    assert!(first.remove_target_of(&origin).is_some());
    assert!(second.is_empty());
    drop(origin);
}

#[test]
fn reference_order_is_memcmp_of_the_reference_words() {
    let low = InlineReference::ordinary(unique::ordinary_ref_key([0x0100, 0, 0]));
    let high = InlineReference::ordinary(unique::ordinary_ref_key([0x0001, 0, 0]));
    // Little-endian memcmp: the low byte of the first word decides first.
    assert_eq!(
        ReferenceOrder::compare(low.term(), high.term()),
        Ordering::Less
    );
}

#[test]
fn monitor_tree_distinguishes_pid_marker_from_ordinary_reference() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut heap = arinsal_term::VecHeap::new();
    let numbers = [42, 0x9000_0008, 0xf5b4];
    let ordinary = Term::local_ref(&mut heap, numbers);
    let alias = Term::local_pid_ref(&mut heap, numbers, pid(1));
    let (origin, _target) = TestMonitor::create(
        node_type::MONITOR_PROC,
        alias,
        pid(1),
        pid(2),
        Term::NIL,
        None,
    );
    let mut monitors = MonLnkTree::default();
    monitors.insert(origin);
    assert!(monitors.get(ordinary).is_none());
    assert!(monitors.get(alias).is_some());
}
