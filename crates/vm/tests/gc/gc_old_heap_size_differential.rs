//! First old-heap allocation across an erts heap-size boundary, including fragment words.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const MODULE: &str = "gc_old_heap_size_differential";
const SOURCE: &str = r#"
-module(gc_old_heap_size_differential).
-export([run/0, fullsweep_minimum/0]).

fullsweep_minimum() ->
    Parent = self(),
    Pid = spawn_opt(fun() ->
        process_flag(min_heap_size, 12),
        Sum = lists:sum(lists:seq(1, 30)),
        {heap_size, Before} = process_info(self(), heap_size),
        true = erlang:garbage_collect(),
        {heap_size, After} = process_info(self(), heap_size),
        Parent ! {self(), Before, After, Sum}
    end, [{min_heap_size, 90}]),
    receive {Pid, Before, After, Sum} -> {Before, After, Sum} end.

run() ->
    %% Young usage at the minor collection is 28668, 28690 and 28733 words.
    %% The fourth pattern also uses 28733 words, with 70 in a heap fragment.
    [one(46422, N, 0) || N <- [27663, 27685, 27728]] ++ [one(28690, 27658, 69)].

one(Heap, N, Fragment) ->
    Parent = self(),
    P = spawn_opt(fun() -> body(Parent, N, Fragment) end, [{min_heap_size, Heap}]),
    1 = erlang:trace(P, true, [garbage_collection, {tracer, Parent}]),
    P ! go,
    Start = receive {trace, P, gc_minor_start, S} -> S end,
    End = receive {trace, P, gc_minor_end, E} -> E end,
    receive {P, Sizes, 999, ResultSize} ->
        {N, ResultSize,
            [proplists:get_value(K, Start) || K <- [heap_size, mbuf_size, old_heap_block_size]],
            [proplists:get_value(K, End) || K <- [old_heap_size, old_heap_block_size]], Sizes}
    end.

body(Parent, N, Fragment) ->
    receive go -> ok end,
    %% The fullsweep establishes the high-water mark with this tuple live.
    Mature = erlang:make_tuple(999, a),
    true = erlang:garbage_collect(),
    Young = erlang:make_tuple(N, b),
    Result = collect(Fragment, Young),
    Sizes = erlang:process_info(self(), [heap_size, total_heap_size]),
    Parent ! {self(), Sizes, tuple_size(Mature), tuple_size(Result)}.

collect(0, Young) ->
    true = erlang:garbage_collect(self(), [{type, minor}]),
    Young;
collect(Fragment, Young) ->
    Result = erlang:make_tuple(Fragment, Young),
    true = erlang:garbage_collect(self(), [{type, minor}]),
    Result.
"#;

#[test]
fn minor_gc_first_old_heap_size_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping old heap size differential");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile old heap size differential");
    reference.load(MODULE, &beam).expect("load into erl");
    let expected = reference.call(MODULE, "run", &[]);
    let actual = crate::common::peer_eval(&["+S", "2"], &[&beam], &format!("{MODULE}:run()"));
    assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn gc_heap_size_table_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping heap size table differential");
        return;
    };
    let expected = reference.call(
        "erlang",
        "system_info",
        &[OwnedTerm::Atom("heap_sizes".into())],
    );
    let table = OwnedTerm::List {
        elems: arinsal_term::heap_sizes()
            .iter()
            .map(|&size| OwnedTerm::Int(size as i64))
            .collect(),
        tail: Box::new(OwnedTerm::Nil),
    };
    assert_eq!(expected, CallResult::Ok(table));
    let actual = crate::common::peer_eval(&[], &[], "erlang:system_info(heap_sizes)");
    assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn fullsweep_heap_shrink_uses_the_node_minimum() {
    let flags = ["+hms", "12"];
    let Ok(reference) = RefErl::start_with_erl_args(&flags) else {
        eprintln!("erl unavailable; skipping full sweep heap size differential");
        return;
    };
    let beam = reference
        .compile_named(MODULE, SOURCE, &[])
        .expect("compile full sweep heap size differential");
    reference.load(MODULE, &beam).expect("load into erl");
    let expected = reference.call(MODULE, "fullsweep_minimum", &[]);
    let actual =
        crate::common::peer_eval(&flags, &[&beam], &format!("{MODULE}:fullsweep_minimum()"));
    assert_eq!(expected, CallResult::Ok(actual));
}
