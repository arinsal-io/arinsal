use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(ets_point_ops_diff).
-export([set_ops/0, ordered_ops/0, shared_ordered_ops/0, shared_set_ops/0, overflow/0, errors/0,
         resize_list/0, compressed_key/0, compressed_lookup/0, fixed_default_rollback/0, default_tuple/0,
         large_hash_directory/0, tree_update_handle/0, wide_update_handle/0]).

wide_update_handle() ->
    Opts = [[set], [set, {write_concurrency, true}], [ordered_set],
            [ordered_set, {write_concurrency, true}], [set, compressed],
            [ordered_set, compressed]],
    [wide_update(O) || O <- Opts].

wide_update(Opts) ->
    T = ets:new(wide_update, [public | Opts]),
    Wide = list_to_tuple([k | [{f, I, [I]} || I <- lists:seq(2, 12)]]),
    true = ets:insert(T, Wide),
    true = ets:update_element(T, k, [{3, {g, "longer value"}}, {11, <<"bin">>}, {12, 7}]),
    true = ets:update_element(T, k, {4, 1}),
    Big = ets:update_counter(T, k, {4, 1 bsl 62}),
    Again = ets:update_counter(T, k, [{4, 1 bsl 62}, {12, -1}]),
    Rejected = badarg(fun() -> ets:update_counter(T, n, {2, 1}, {n, a}) end),
    RejectedElement = badarg(fun() -> ets:update_element(T, n, {9, x}, {n, a}) end),
    Default = ets:update_counter(T, d, {2, 5}, {d, 1, 2}),
    DefaultElement = ets:update_element(T, e, {3, {boxed, e}}, {e, 1, 2}),
    {ets:lookup(T, k), ets:lookup(T, n), ets:lookup(T, d), ets:lookup(T, e), Big, Again,
     Rejected, RejectedElement, Default, DefaultElement, ets:info(T, size)}.

set_ops() ->
    T = ets:new(point_set, [set, public]),
    true = ets:insert(T, {a, 0, 0}),
    Single = ets:update_counter(T, a, 1),
    Threshold = ets:update_counter(T, a, {3, 2, 1, 0}),
    List = ets:update_counter(T, a, [{2, 4}, {3, 2}]),
    Default = ets:update_counter(T, b, {3, 7}, {b, 0, 0}),
    Before = {ets:lookup(T, a), ets:lookup(T, b)},
    true = ets:insert(T, {a, 9, 9}),
    Replaced = ets:lookup(T, a),
    true = ets:delete(T, a),
    After = ets:lookup(T, a),
    true = ets:delete(T, missing),
    {Single, Threshold, List, Default, Before, Replaced, After}.

ordered_ops() ->
    T = ets:new(point_ordered, [ordered_set, public]),
    true = ets:insert(T, {k, 0, 1}),
    Single = ets:update_counter(T, k, 3),
    List = ets:update_counter(T, k, [{2, 4}, {3, -2, -1, 8}]),
    Found = ets:lookup(T, k),
    true = ets:delete(T, k),
    {Single, List, Found, ets:lookup(T, k)}.

shared_ordered_ops() ->
    T = ets:new(point_shared_ordered,
                [ordered_set, public, {write_concurrency, true}]),
    Big = 1 bsl 100,
    Inc = 1 bsl 85,
    true = ets:insert(T, {k, Big, Big}),
    One = ets:update_counter(T, k, {2, Inc}),
    Many = ets:update_counter(T, k, [{2, -Inc}, {3, Inc}]),
    Default = ets:update_counter(T, absent, {2, Inc}, {absent, Big, 0}),
    {One, Many, Default, ets:lookup(T, k), ets:lookup(T, absent)}.

shared_set_ops() ->
    T = ets:new(point_shared_set,
                [set, public, {write_concurrency, true}]),
    true = ets:insert(T, {k, 4}),
    One = ets:update_counter(T, k, 3),
    Default = ets:update_counter(T, absent, 2, {absent, 0}),
    {One, Default, ets:lookup(T, k), ets:lookup(T, absent)}.

overflow() ->
    T = ets:new(point_overflow, [set, public]),
    Big = 1 bsl 100,
    Inc = 1 bsl 90,
    true = ets:insert(T, {k, Big, 0}),
    One = ets:update_counter(T, k, {2, Inc}),
    Many = ets:update_counter(T, k, [{2, -Inc}, {3, 1 bsl 80}]),
    Default = ets:update_counter(T, absent, {2, Inc}, {absent, Big, 0}),
    {One, Many, Default, ets:lookup(T, k)}.

top(F) ->
    try F() of
        V -> {ok, V}
    catch
        error:R:S ->
            [{M, Fn, Args, Info} | _] = S,
            {R, M, Fn, length(Args), Info}
    end.

errors() ->
    T = ets:new(point_errors, [set]),
    true = ets:insert(T, {k, 1}),
    B = ets:new(point_bag, [bag]),
    [top(fun() -> ets:update_counter(T, missing, 1) end),
     top(fun() -> ets:update_counter(T, k, {1, 1}) end),
     top(fun() -> ets:update_counter(T, k, {3, 1}) end),
     top(fun() -> ets:update_counter(T, k, [{2, 1} | improper]) end),
     top(fun() -> ets:update_counter(T, missing, 1, {}) end),
     top(fun() -> ets:update_counter(B, key, 1) end)].

resize_list() ->
    T = ets:new(point_resize_list, [set, public]),
    L = [1 | {tail, 2}],
    true = ets:insert(T, {k, L, 0}),
    Big = 1 bsl 100,
    Updated = ets:update_counter(T, k, {3, Big}),
    {Updated, ets:lookup(T, k)}.

compressed_key() ->
    Key = {boxed, [1]},
    [begin
         T = ets:new(point_compressed, [Type, compressed, {keypos, 2}]),
         true = ets:insert(T, {[payload], Key, 1}),
         Counter = ets:update_counter(T, Key, 2),
         {Counter, ets:lookup_element(T, Key, 3), ets:lookup(T, Key)}
     end || Type <- [set, ordered_set]].

compressed_lookup() ->
    Big = 1 bsl 100,
    Bin = binary:copy(<<"refc binary payload">>, 8),
    Rows = [{{k, [Big]}, #{a => Bin}, [1, 2 | {t, 3.5}], Bin},
            {plain, 1, [], <<>>},
            {{k, Big}, make_ref(), self(), fun() -> ok end}],
    [begin
         T = ets:new(compressed_lookup, [Type, compressed, public]),
         [true = ets:insert(T, Row) || Row <- Rows],
         Found = [ets:lookup(T, element(1, Row)) =:= [Row] || Row <- Rows],
         {Found, ets:lookup(T, missing), ets:lookup(T, {k, [Big]}) =:= [hd(Rows)]}
     end || Type <- [set, ordered_set, bag]].

fixed_default_rollback() ->
    [begin
         T = ets:new(point_rollback, [set, public, {write_concurrency, Concurrent}]),
         true = ets:safe_fixtable(T, true),
         Counter = badarg(fun() -> ets:update_counter(T, c, {1, 1}, {wrong, 0}) end),
         NextCounter = badarg(fun() -> ets:next(T, c) end),
         Element = badarg(fun() -> ets:update_element(T, e, {1, changed}, {wrong, 0}) end),
         NextElement = badarg(fun() -> ets:next(T, e) end),
         State = {ets:info(T, size), ets:lookup(T, c), ets:lookup(T, e)},
         3 = ets:update_counter(T, c, 3, {wrong, 0}),
         Row = ets:lookup(T, c),
         true = ets:safe_fixtable(T, false),
         Gone = badarg(fun() -> ets:next(T, e) end),
         {Counter, NextCounter, Element, NextElement, State, Row, Gone}
     end || Concurrent <- [false, true]].

large_hash_directory() ->
    T = ets:new(point_directory, [set, public, {decentralized_counters, false},
                {write_concurrency, {debug_hash_fixed_number_of_locks, 4096}}]),
    Layout = fun() ->
        Stats = ets:info(T, stats),
        {element(1, Stats), element(8, Stats), ets:info(T, size)}
    end,
    Empty = Layout(),
    true = ets:insert(T, [{I, I} || I <- lists:seq(1, 6500)]),
    Grown = Layout(),
    [true = ets:delete(T, I) || I <- lists:seq(1, 6000)],
    Rows = lists:sort(ets:select(T, [{{'$1', '$2'}, [], ['$_']}])),
    {Empty, Grown, Layout(), [{1, ets:lookup(T, 1)}, {6500, ets:lookup(T, 6500)}], Rows}.

default_tuple() ->
    Payload = {binary:copy(<<1, 2, 3, 4>>, 96), #{value => [a, b, c]}},
    Key = {wanted, [1, 2, 3]},
    CounterKey = {counter, Key},
    Default = {Payload, other, 7, keep, 9},
    [begin
         T = ets:new(point_default, [Type, public, compressed, {keypos, 2},
                                      {write_concurrency, Concurrent}]),
         Rejected = badarg(fun() -> ets:update_counter(T, Key, {6, 1}, Default) end),
         Absent = ets:lookup(T, Key),
         Changed = ets:update_element(T, Key, {4, changed}, Default),
         Counts = ets:update_counter(T, CounterKey, [{3, 2}, {5, -3}], Default),
         erlang:garbage_collect(),
         {Rejected, Absent, Changed, Counts, ets:lookup(T, Key),
          ets:lookup(T, CounterKey), ets:lookup(T, other), Default}
     end || Type <- [set, ordered_set], Concurrent <- [false, true]].

tree_update_handle() ->
    [begin
         T = ets:new(tree_update_handle, [ordered_set, public, {write_concurrency, Concurrent} | Options]),
         true = ets:insert(T, [{a, 1, initial}, {b, 2, initial}, {c, 3, initial}]),
         [{b, 2, initial}] = ets:slot(T, 1),
         Before = ets:info(T, memory),
         Rejected = badarg(fun() -> ets:update_element(T, bb, [{3, compound}, {4, invalid}], {other, 9, initial}) end),
         RolledBack = {ets:info(T, memory) =:= Before, ets:lookup(T, bb), ets:slot(T, 2)},
         Big = 1 bsl 90,
         Total = 2 + Big,
         Total = ets:update_counter(T, b, Big),
         Payload = {refc, binary:copy(<<45, 92>>, 400)},
         true = ets:update_element(T, b, {3, Payload}),
         {Rejected, RolledBack, ets:slot(T, 1), ets:prev(T, b), ets:next(T, b)}
     end || Concurrent <- [false, true], Options <- [[], [compressed]]].

badarg(Fun) ->
    try Fun() catch error:badarg -> badarg end.
"#;

fn run(function: &str, reference: &RefErl, beam: &[u8]) {
    let expected = reference.call("ets_point_ops_diff", function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, beam).unwrap();
    let actual = vm
        .eval_scheduled("ets_point_ops_diff", function, &[], 2)
        .unwrap_or_else(|error| panic!("{function}: {error}"));
    assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
}

#[test]
fn set_lookup_insert_delete_and_counter_forms_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("set_ops", &reference, &beam);
}

#[test]
fn ordered_set_counter_lookup_and_delete_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("ordered_ops", &reference, &beam);
}

#[test]
fn shared_ordered_set_bignum_counter_and_default_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("shared_ordered_ops", &reference, &beam);
}

#[test]
fn shared_set_integer_counter_and_default_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("shared_set_ops", &reference, &beam);
}

#[test]
fn counter_bignum_overflow_and_defaults_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("overflow", &reference, &beam);
}

#[test]
fn counter_badarg_error_info_matches_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("errors", &reference, &beam);
}

#[test]
fn counter_resize_preserves_immediate_head_list_field_layout() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("resize_list", &reference, &beam);
}

#[test]
fn ets_counter_updates_compressed_rows_with_boxed_keys_like_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("compressed_key", &reference, &beam);
}

#[test]
fn ets_lookup_copies_compressed_rows_with_nested_fields_like_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("compressed_lookup", &reference, &beam);
}

#[test]
fn rejected_defaults_preserve_fixed_hash_traversal_like_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("fixed_default_rollback", &reference, &beam);
}

#[test]
fn default_tuples_copy_to_hash_and_tree_storage_like_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("default_tuple", &reference, &beam);
}

#[test]
fn ets_fixed_lock_array_segment_growth_and_shrink_match_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("large_hash_directory", &reference, &beam);
}

#[test]
fn ets_tree_update_handle_rolls_back_and_replaces_the_slot_like_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("tree_update_handle", &reference, &beam);
}

#[test]
fn ets_wide_update_handle_resizes_and_rolls_back_like_otp() {
    let reference = RefErl::start().expect("OTP 29.1.1 reference runtime");
    let beam = reference
        .compile_named("ets_point_ops_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_point_ops_diff", &beam).unwrap();
    run("wide_update_handle", &reference, &beam);
}
