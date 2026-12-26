use arinsal_difftest::{CallResult, RefErl};

/// A select that traps keeps the results it already has as terms of the caller's heap. Another
/// process collects the caller between the traps, and the results must survive it.
const SOURCE: &str = r#"
-module(ets_select_gc_diff).
-export([run/0, saved_match_constants/0, analyze_match_heads/0, scan_fixed_bag/0,
         scan_match_results/0]).

run() ->
    [one(Type) || Type <- [set, ordered_set]] ++ [compressed_copy()].

one(Type) ->
    T = ets:new(t, [Type, public]),
    ets:insert(T, [{K, lists:seq(1, 12), {K, [K]}} || K <- lists:seq(1, 6000)]),
    Self = self(),
    Collector = spawn(fun() -> collect(Self, 400) end),
    Rows = [ets:select(T, [{'$1', [], ['$1']}]),
            ets:match_object(T, '_'),
            ets:tab2list(T),
            ets:select(T, [{{'$1', '_', '_'}, [], ['$1']}])],
    Collector ! stop,
    [{length(R), erlang:phash2(lists:sort(R))} || R <- Rows].

compressed_copy() ->
    T = ets:new(compressed_copy, [set, compressed, named_table]),
    Bin = binary:copy(<<45>>, 163),
    true = ets:insert(T, [{K, [K, {{}, <<K:17>>, Bin}]} || K <- lists:seq(1, 2001)]),
    Rows = ets:tab2list(T),
    Objects = ets:match_object(T, '_'),
    Values = ets:select(T, [{{'_', '$1'}, [], ['$1']}]),
    true = ets:delete(T),
    erlang:garbage_collect(),
    [{length(R), erlang:phash2(lists:sort(R))} || R <- [Rows, Objects, Values]].

saved_match_constants() ->
    Programs = [compile_with_constants(), lookup_compiled(set), lookup_compiled(ordered_set)],
    erlang:garbage_collect(),
    Key = binary:copy(<<35>>, 180),
    {[ets:match_spec_run([{other, 0}, {Key, 17}], Program) || Program <- Programs],
     [erlang:match_spec_test(5, [{Var, [], [Var]}], table)
      || Var <- ['$2500000000', '$4294967296']],
     erlang:match_spec_test(x, [{'_', [], [#{a => first, {const, a} => second}]}], table),
     erlang:match_spec_test(x, [{'_', [], [#{}]}], table)}.

lookup_compiled(Type) ->
    T = ets:new(t, [Type]),
    true = ets:insert(T, {program, compile_with_constants()}),
    [{program, Program}] = ets:lookup(T, program),
    true = ets:delete(T),
    Program.

compile_with_constants() ->
    Key = binary:copy(<<35>>, 180),
    Bytes = binary:copy(<<77>>, 180),
    Flat = #{key => {{tag, {const, Bytes}}}},
    Hamt = maps:from_list([{I, {{tag, I}}} || I <- lists:seq(1, 40)]),
    ets:match_spec_compile([{{Key, '$99'}, [{'>', '$99', 3}],
                             [{{'$99', Flat, Hamt, {const, [Bytes]}}}]}]).

analyze_match_heads() ->
    [analyze_match_heads(Type) || Type <- [set, ordered_set]].

analyze_match_heads(Type) ->
    T = ets:new(t, [Type, {keypos, 2}]),
    true = ets:insert(T, [{row, {K, K rem 2}} || K <- lists:seq(1, 40)]),
    Exact = [{{row, {K, K rem 2}}, [], ['$_']} || K <- lists:seq(1, 11)],
    Partial = [{{row, {13, '$99'}}, [], ['$_']} | Exact],
    R1 = lists:sort(ets:select(T, Partial)),
    R2 = ets:select_count(T, Exact),
    R3 = (catch ets:select(T, [{{row, missing}, [], [{bogus, 1}]}])),
    R4 = ets:select_replace(T, [{{row, {13, '$99'}}, [], [{{copied, {{13, '$99'}}}}]}]),
    {R1, R2, element(1, R3), R4, ets:lookup(T, {13, 1})}.

scan_fixed_bag() ->
    [scan_fixed_bag(Options) || Options <- [[], [compressed]]].

scan_fixed_bag(Options) ->
    T = ets:new(t, [bag, public, {write_concurrency, true} | Options]),
    true = ets:insert(T, [{K, K rem 13, {K, N}} || K <- lists:seq(1, 768), N <- [1, 2]]),
    true = ets:safe_fixtable(T, true),
    [ets:delete(T, K) || K <- lists:seq(7, 768, 13)],
    [ets:delete_object(T, {K, 8, {K, 1}}) || K <- lists:seq(8, 768, 26)],
    Head = {'_', 8, '_'},
    Rows = ets:match_object(T, Head),
    Pages = select_pages(ets:select(T, [{Head, [], ['$_']}], 17), []),
    Count = ets:select_count(T, [{Head, [], [true]}]),
    Bound = ets:match_object(T, {8, '_', '_'}),
    Deleted = ets:match_object(T, {7, '_', '_'}),
    true = ets:safe_fixtable(T, false),
    true = ets:delete(T),
    {lists:sort(Rows), lists:sort(Pages), Count, lists:sort(Bound), Deleted}.

select_pages('$end_of_table', Acc) -> lists:append(Acc);
select_pages({Rows, Continuation}, Acc) -> select_pages(ets:select(Continuation), [Rows | Acc]).

scan_match_results() ->
    [scan_match_results(Options) || Options <- [[], [compressed]]].

scan_match_results(Options) ->
    T = ets:new(t, [set | Options]),
    true = ets:insert(T, [{K, scan_value(K)} || K <- lists:seq(1, 1500)]),
    Spec = [{{'_', '$1'}, [{'=:=', {map_get, flag, '$1'}, keep}], [true]},
            {{'_', {payload, '$1'}}, [], [{{copied, '$1'}}]}],
    Rows = lists:sort(ets:select(T, Spec)),
    Pages = lists:sort(select_pages(ets:select(T, Spec, 13), [])),
    Count = ets:select_count(T, Spec),
    Objects = lists:sort(ets:match_object(T, {'_', {payload, '_'}})),
    true = ets:delete(T),
    {Rows, Pages, Count, Objects}.

scan_value(K) when K rem 17 =:= 0 -> #{flag => keep};
scan_value(K) when K rem 29 =:= 0 -> {payload, [K]};
scan_value(K) -> #{other => K}.

collect(Pid, 0) -> Pid ! done;
collect(Pid, N) ->
    receive stop -> ok after 0 -> erlang:garbage_collect(Pid), collect(Pid, N - 1) end.
"#;

#[test]
fn trapped_select_results_survive_collections() {
    check("run");
}

#[test]
fn match_program_owns_constants_after_source_collection() {
    check("saved_match_constants");
}

#[test]
fn select_analyzes_original_heads_before_compiling() {
    check("analyze_match_heads");
}

#[test]
fn match_traversal_follows_links_across_fixed_bag_buckets() {
    check("scan_fixed_bag");
}

#[test]
fn match_traversal_consumes_successful_and_temporary_results() {
    check("scan_match_results");
}

fn check(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping");
        return;
    };
    let beam = reference
        .compile_named("ets_select_gc_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_select_gc_diff", &beam).unwrap();
    let expected = reference.call("ets_select_gc_diff", function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("ets_select_gc_diff", function, &[], 2)
        .unwrap_or_else(|error| panic!("{function}: {error}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

/// Maps with equal keys shrink where they were built. What is left behind them must be passed over
/// by a collection, and no key may stay twice. erl 29.1.1 fails in both, so the maps are compared
/// with ones built without ETS. All values of a map are equal, as which key wins is not defined.
const EQUAL_KEYS: &str = r#"
-module(ets_select_equal_keys).
-export([run/0]).

run() ->
    lists:all(fun(Case) -> Case end,
              [same(Type, Keys, How) || Type <- [set, ordered_set], Keys <- [1, 2, 3, 4, 5],
                                        How <- [minor, major, message]]).

%% Of the five keys of each map the first Keys are the same.
same(Type, Keys, How) ->
    {_, Ref} = spawn_monitor(fun() ->
        T = ets:new(t, [Type]),
        true = ets:insert(T, [{I, key(1, Keys, I), key(2, Keys, I), key(3, Keys, I), key(4, Keys, I), {I}}
                              || I <- lists:seq(1, 1500)]),
        Spec = [{{'$1', '$2', '$3', '$4', '$5', '$6'}, [],
                 [#{k1 => {{'$6', '$1'}}, '$2' => {{'$6', '$1'}}, '$3' => {{'$6', '$1'}},
                    '$4' => {{'$6', '$1'}}, '$5' => {{'$6', '$1'}}}]}],
        Got = collect(How, ets:select(T, Spec)),
        Want = [maps:from_list([{Key, {{I}, I}} || Key <- [k1 | [key(N, Keys, I) || N <- [1, 2, 3, 4]]]])
                || {I, _, _, _, _, _} <- ets:tab2list(T)],
        exit({Got =:= Want, length(Got)})
    end),
    receive {'DOWN', Ref, process, _, {Same, Length}} -> Same andalso Length =:= 1500 end.

key(N, Keys, _) when N < Keys -> k1;
key(3, _, I) when I rem 5 =:= 0 -> k5;
key(N, _, I) when I rem 2 =:= 0 -> list_to_atom("k" ++ integer_to_list(N + 1));
key(N, _, I) -> {N, I}.

collect(minor, L) -> erlang:garbage_collect(self(), [{type, minor}]), L;
collect(major, L) -> erlang:garbage_collect(), L;
collect(message, L) ->
    self() ! L,
    erlang:garbage_collect(),
    receive M -> erlang:garbage_collect(), M end.
"#;

#[test]
fn maps_with_equal_keys_survive_a_collection() {
    let beam = RefErl::start()
        .expect("OTP 29 reference compiler")
        .compile_named("ets_select_equal_keys", EQUAL_KEYS, &[])
        .unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let same = vm
        .eval_scheduled("ets_select_equal_keys", "run", &[], 1)
        .unwrap();
    assert_eq!(same.term, arinsal_etf::OwnedTerm::Atom("true".into()));
}

/// A variable whose first use in the program lies behind a condition that skips it is copied by
/// its next use. erl 29.1.1 returns a pointer into the table and ends with a segmentation fault,
/// so the results are compared with ones computed without ETS.
const CONDITIONAL_USES: &str = r#"
-module(ets_select_conditional).
-export([run/0]).

run() ->
    [{Type, N} || Type <- [set, ordered_set], {N, {Body, F}} <- lists:enumerate(bodies()),
                  not same(Type, Body, F)].

%% The last element of a tuple is evaluated first.
bodies() ->
    Later = {'>', '$1', 750},
    IsList = {is_list, '$2'},
    [{{{'$2', {'andalso', Later, IsList}}}, fun(K, V) -> {V, K > 750} end},
     {{{'$2', {'orelse', Later, {'not', IsList}}}}, fun(K, V) -> {V, K > 750} end},
     {{{'$2', {'andalso', Later, Later, IsList}}}, fun(K, V) -> {V, K > 750} end},
     {{{'$2', {'andalso', {'orelse', Later, IsList}, true}}}, fun(_, V) -> {V, true} end},
     {{{'$2', {'andalso', IsList, Later}}}, fun(K, V) -> {V, K > 750} end},
     {{{'$2', '$2', {'andalso', atom, IsList}}}, fun(_, V) -> {V, V, 'EXIT'} end},
     {['$2', '$$' | {'andalso', false, IsList}], fun(K, V) -> [V, [K, V] | false] end},
     {{{'$2', {'orelse', true, {'==', {{'$2', '$2'}}, 1}}}}, fun(_, V) -> {V, true} end}].

same(Type, Body, F) ->
    {_, Ref} = spawn_monitor(fun() ->
        T = ets:new(t, [Type]),
        true = ets:insert(T, [{K, value(K)} || K <- lists:seq(1, 1500)]),
        Rows = ets:select(T, [{{'$1', '$2'}, [], [{{'$1', Body}}]}]),
        true = ets:delete(T),
        Other = ets:new(t, [Type]),
        true = ets:insert(Other, [{K, [other, K | {K, other}]} || K <- lists:seq(1, 1500)]),
        erlang:garbage_collect(),
        exit({same, lists:sort(Rows) =:= [{K, F(K, value(K))} || K <- lists:seq(1, 1500)]})
    end),
    receive {'DOWN', Ref, process, _, Reason} -> Reason =:= {same, true} end.

value(K) -> [K, {K, [K]}, K + 1].
"#;

#[test]
fn a_variable_behind_a_condition_is_copied_by_its_next_use() {
    let beam = RefErl::start()
        .expect("OTP 29 reference compiler")
        .compile_named("ets_select_conditional", CONDITIONAL_USES, &[])
        .unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let failed = vm
        .eval_scheduled("ets_select_conditional", "run", &[], 1)
        .unwrap();
    assert!(
        failed.term == arinsal_etf::OwnedTerm::Nil,
        "{}",
        failed.term
    );
}
