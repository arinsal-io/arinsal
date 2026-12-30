//! The order in which each kind of walk goes over a hash table (`next_slot` of erl_db_hash.c), and
//! what a walk finds beside writers.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, VecHeap, from_owned};

const MODULE: &str = "ets_walk_order";
const TYPES: [&str; 3] = ["set", "bag", "duplicate_bag"];

struct Nodes {
    erl: RefErl,
    schedulers: usize,
}

impl Nodes {
    fn start(schedulers: usize) -> Self {
        crate::common::Vm::request_eval_plus_s(schedulers);
        let count = schedulers.to_string();
        let erl = RefErl::start_with_erl_args(&["+S", &count]).expect("OTP 29 reference runtime");
        let beam = erl
            .compile_named(MODULE, include_str!("ets_walk_order.erl"), &[])
            .unwrap();
        erl.load(MODULE, &beam).unwrap();
        crate::common::load_fixture(&mut crate::common::node(), &beam).unwrap();
        Self { erl, schedulers }
    }

    fn actual(&self, function: &str, args: &[OwnedTerm]) -> CallResult {
        let mut heap = VecHeap::new();
        let args: Vec<Term> = limited(function, args)
            .iter()
            .map(|arg| from_owned(arg, &mut heap).unwrap())
            .collect();
        let result = crate::common::node()
            .eval_scheduled(MODULE, "limited", &args, self.schedulers)
            .unwrap_or_else(|error| panic!("{function}: {error}"));
        CallResult::Ok(result.term)
    }

    /// Compare the results element by element, so that a difference names its case.
    fn compare(&self, function: &str, args: &[OwnedTerm]) {
        let expected = self.erl.call(MODULE, "limited", &limited(function, args));
        let actual = self.actual(function, args);
        let (expected, actual) = (elements(&expected), elements(&actual));
        assert_eq!(expected.len(), actual.len());
        for (expected, actual) in expected.iter().zip(actual) {
            if expected != actual {
                let (path, left, right) = first_difference(expected, actual);
                panic!("{function}{args:?} at {path}\nerl:     {left}\nArinsal: {right}");
            }
        }
    }

    /// Every option of a case of [`Self::compare`] that has no order to compare gives `ok`.
    fn all_ok(&self, function: &str, args: &[OwnedTerm]) {
        for case in elements(&self.actual(function, args)) {
            let OwnedTerm::Tuple(case) = case else {
                panic!("not a case: {case}");
            };
            assert!(
                case[1] == OwnedTerm::atom("ok"),
                "{function}{args:?} {}: {}",
                case[0],
                case[1]
            );
        }
    }

    /// [`Self::all_ok`] for tables of two types: a key of a fixed duplicate_bag keeps one more
    /// deleted object after every deletion.
    fn set_and_bag_ok(&self, function: &str, time: i64) {
        for kind in ["set", "bag"] {
            self.all_ok(function, &[OwnedTerm::atom(kind), OwnedTerm::Int(time)]);
        }
    }
}

/// The arguments of `ets_walk_order:limited/2`.
fn limited(function: &str, args: &[OwnedTerm]) -> [OwnedTerm; 2] {
    [
        OwnedTerm::atom(function),
        OwnedTerm::List {
            elems: args.to_vec(),
            tail: Box::new(OwnedTerm::Nil),
        },
    ]
}

fn elements(result: &CallResult) -> &[OwnedTerm] {
    match result {
        CallResult::Ok(OwnedTerm::List { elems, .. }) => elems,
        other => panic!("not a list of cases: {other:?}"),
    }
}

/// The innermost pair of terms that differ, with the names on the way to it.
fn first_difference<'a>(
    left: &'a OwnedTerm,
    right: &'a OwnedTerm,
) -> (String, &'a OwnedTerm, &'a OwnedTerm) {
    let (OwnedTerm::Tuple(a), OwnedTerm::Tuple(b)) = (left, right) else {
        if let (OwnedTerm::List { elems: a, .. }, OwnedTerm::List { elems: b, .. }) = (left, right)
            && let Some((a, b)) = a.iter().zip(b).find(|(a, b)| a != b)
            && matches!(a, OwnedTerm::Tuple(_))
        {
            return first_difference(a, b);
        }
        return (String::new(), left, right);
    };
    // A digest is shown as a whole: its last element has the first rows of the walk.
    if matches!(a.first(), Some(OwnedTerm::Int(_))) || a.len() != b.len() || a[0] != b[0] {
        return (String::new(), left, right);
    }
    let (inner_a, inner_b) = a
        .iter()
        .zip(b)
        .find(|(a, b)| a != b)
        .expect("different tuples");
    let (path, left, right) = first_difference(inner_a, inner_b);
    (format!("{} {path}", a[0]), left, right)
}

/// Rows around the 64 locks and the 256 buckets of a new table, and with splits behind them: in
/// a set, the growth behind the last two adds two and three segments of 2,048 buckets.
const ROWS: [i64; 10] = [0, 1, 2, 63, 64, 65, 256, 257, 1000, 2000];

/// Every `one_in`-th pair of options and rows; the three types take different ones.
fn walks_are_those_of_erl(kind: usize, schedulers: usize, one_in: usize) {
    let nodes = Nodes::start(schedulers);
    let options = nodes.erl.call(MODULE, "options", &[]);
    for (i, options) in elements(&options).iter().enumerate() {
        for (j, rows) in ROWS.into_iter().enumerate() {
            if (i + j + kind).is_multiple_of(one_in) {
                let args = [
                    OwnedTerm::atom(TYPES[kind]),
                    options.clone(),
                    OwnedTerm::Int(rows),
                ];
                nodes.compare("scenario", &args);
            }
        }
    }
}

#[test]
fn walks_over_a_set_are_those_of_erl_1_scheduler() {
    walks_are_those_of_erl(0, 1, 3);
}

#[test]
fn walks_over_a_set_are_those_of_erl_2_schedulers() {
    walks_are_those_of_erl(0, 2, 3);
}

#[test]
fn walks_over_a_set_are_those_of_erl_4_schedulers() {
    walks_are_those_of_erl(0, 4, 2);
}

#[test]
fn walks_over_a_bag_are_those_of_erl_1_scheduler() {
    walks_are_those_of_erl(1, 1, 3);
}

#[test]
fn walks_over_a_bag_are_those_of_erl_2_schedulers() {
    walks_are_those_of_erl(1, 2, 3);
}

#[test]
fn walks_over_a_bag_are_those_of_erl_4_schedulers() {
    walks_are_those_of_erl(1, 4, 2);
}

#[test]
fn walks_over_a_duplicate_bag_are_those_of_erl_1_scheduler() {
    walks_are_those_of_erl(2, 1, 3);
}

#[test]
fn walks_over_a_duplicate_bag_are_those_of_erl_2_schedulers() {
    walks_are_those_of_erl(2, 2, 3);
}

#[test]
fn walks_over_a_duplicate_bag_are_those_of_erl_4_schedulers() {
    walks_are_those_of_erl(2, 4, 2);
}

#[test]
fn next_goes_past_all_objects_of_a_key_in_a_bag() {
    Nodes::start(4).compare("bag_next", &[]);
}

#[test]
fn end_of_table_is_a_key_of_a_hash_table() {
    Nodes::start(4).compare("end_of_table_key", &[]);
}

#[test]
fn end_of_table_as_a_key_ends_the_base_nodes_that_erl_ends_there() {
    Nodes::start(4).compare("end_of_table_in_tree", &[]);
}

#[test]
fn marking_all_rows_of_a_fixed_table_deleted_costs_the_reductions_of_erl() {
    Nodes::start(1).compare("mark_deleted_reductions", &[]);
}

#[test]
fn a_fixed_walk_beside_writers_finds_every_row_once() {
    Nodes::start(4).set_and_bag_ok("fixed_walks", 400);
}

#[test]
fn an_unfixed_lookup_walk_never_returns_a_key_without_objects() {
    Nodes::start(4).set_and_bag_ok("unfixed_walks", 400);
}

#[test]
fn next_of_a_key_in_a_growing_and_shrinking_table_never_fails() {
    Nodes::start(4).set_and_bag_ok("stable_next", 400);
}

#[test]
fn statistics_of_an_ordered_set_are_counted_beside_splits_and_joins() {
    Nodes::start(4).all_ok("catree_stats", &[OwnedTerm::Int(2000)]);
}
