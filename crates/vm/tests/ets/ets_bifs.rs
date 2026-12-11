use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(ets_bifs_diff).
-export([match_spec/0, raw_walk/0, tid_ref_roundtrip/0, setopts_delete/0, bad_super_user/0,
         super_user_access/0, binary_info/0, setopts_heir/0, request_all_schedulers/0,
         request_all_yield/0, match_spec_run_r/0, match_spec_guard_bifs/0, new_options/0, match_spec_tcw/0, tcw_target/0]).

match_spec() ->
  MS = [{{'$1','_'}, [], [{{'$1',ok}}]}],
  {erlang:match_spec_test({a,1}, MS, table),
   erlang:match_spec_test([{a,1},{b,2}], [{{'$1','_'},[],[return_trace]}], trace)}.

match_spec_guard_bifs() ->
  Big = 1 bsl 70,
  Terms = [0, 1, -1, 7, -7, Big, -Big, 1.5, -2.5, 0.0, a, true, false, [], [1,2], [1|2],
           {}, {r,1}, {r,1,2}, #{a => 1}, <<"abc">>, <<1:3>>, self(), make_ref(), fun(_) -> ok end,
           fun erlang:self/0],
  Ops1 = [is_atom, is_float, is_integer, is_list, is_number, is_pid, is_port, is_reference,
          is_tuple, is_map, is_binary, is_bitstring, is_boolean, is_function, abs, hd, length,
          node, round, size, map_size, bit_size, byte_size, tuple_size, tl, trunc, float, ceil,
          floor, '+', '-', 'bnot', 'not'],
  Ops2 = [{is_function, 2}, {element, 2}, max, min, map_get, is_map_key, binary_part, '+', '-',
          '*', '/', 'div', 'rem', 'band', 'bor', 'bxor', 'bsl', 'bsr', '>', '>=', '<', '=<', '==', '=:=',
          '/=', '=/=', 'xor'],
  Ops3 = [{is_integer, 3}, {is_record, 3}, {binary_part, 3}],
  Spec = fun(Guards, Body) -> [{'_', Guards, [Body]}] end,
  Run = fun(Call) ->
    norm({erlang:match_spec_test([], Spec([], Call), table),
          erlang:match_spec_test([], Spec([Call], {const, guard_true}), table)})
  end,
  C = fun(T) -> {const, T} end,
  One = [{Op, norm(T), Run({Op, C(T)})} || Op <- Ops1, T <- Terms],
  Two = [{Op, norm(A), norm(B), Run({Op, C(A), C(B)})}
         || Op0 <- Ops2, Op <- [case Op0 of {N, _} -> N; N -> N end],
            A <- Terms, B <- [0, 1, -3, 70, Big, 2.0, a, {r,1}, {1,2}, <<"abc">>, [1,2]]],
  Three = [{Op, norm(A), norm(B), norm(D), Run({Op, C(A), C(B), C(D)})}
           || {Op, _} <- Ops3, A <- Terms, B <- [0, 1, a, {r,1}], D <- [0, 2, 3, r, a]],
  Node0 = Run({node}),
  {One, Two, Three, Node0}.

%% Identities differ between nodes: compare them by kind.
norm(X) when is_pid(X) -> pid;
norm(X) when is_reference(X) -> ref;
norm(X) when is_function(X) -> {'fun', erlang:fun_info(X, arity)};
norm(X) when X =:= node() -> node;
norm(X) when is_tuple(X) -> list_to_tuple([norm(E) || E <- tuple_to_list(X)]);
norm([H|T]) -> [norm(H)|norm(T)];
norm(X) when is_map(X) -> maps:from_list([{norm(K), norm(V)} || {K, V} <- maps:to_list(X)]);
norm(X) -> X.

match_spec_tcw() ->
  Old = erlang:system_flag(trace_control_word, 37),
  try
    Values = [0, 42, 16#ffffffff, -1, 16#100000000, 1 bsl 80, 1.0, bad],
    Test = [
      begin
        Spec = [{[],[],[{message,{{{Op,Value},{get_tcw}}}}]}],
        {erlang:match_spec_test([], Spec, trace), erlang:system_info(trace_control_word)}
      end || Op <- [set_tcw, set_tcw_fake], Value <- Values],
    Fake = {1,37} = tcw_live(set_tcw_fake),
    Real = {1,42} = tcw_live(set_tcw),
    {Test, Fake, Real}
  after
    erlang:system_flag(trace_control_word, Old)
  end.

tcw_live(Op) ->
  MFA = {ets_bifs_diff, tcw_target, 0},
  Installed = erlang:trace_pattern(MFA, [{[],[],[{Op,42}]}], [local]),
  Tracer = spawn(fun() -> receive stop -> ok end end),
  try
    1 = erlang:trace(self(), true, [call,{tracer,Tracer}]),
    ok = ets_bifs_diff:tcw_target(),
    {Installed, erlang:system_info(trace_control_word)}
  after
    erlang:trace(self(), false, [call]),
    erlang:trace_pattern(MFA, false, [local]),
    Tracer ! stop
  end.

tcw_target() -> ok.

match_spec_run_r() ->
  Program = ets:match_spec_compile([{{'$1'}, [{'>', '$1', 0}], ['$1']}]),
  Objects = [{0}|[{I} || I <- lists:seq(1, 4100)]],
  [4100|_] = Result = ets:match_spec_run_r(Objects, Program, [accumulator]),
  BadTail = try ets:match_spec_run_r(Objects ++ improper, Program, [])
    catch error:badarg -> badarg end,
  {ets:is_compiled_ms(Program), ets:is_compiled_ms(make_ref()),
   length(Result), lists:last(Result), BadTail}.

new_options() ->
  T = ets:new(ets_new_options, [bag, set, public, protected, compressed,
      {heir,self(),gift}, {heir,none}]),
  BadCompressed = try ets:new(ets_new_options, [{compressed,true}])
    catch error:badarg -> badarg end,
  {ets:info(T,type), ets:info(T,protection), ets:info(T,compressed),
   ets:info(T,heir), BadCompressed}.

raw_walk() ->
  T = ets:new(raw_bifs, [ordered_set, private]),
  true = ets:insert(T, [{3,c},{1,a},{2,b}]),
  First = erts_internal:ets_raw_first(T),
  Second = erts_internal:ets_raw_next(T, First),
  Third = erts_internal:ets_raw_next(T, Second),
  End = erts_internal:ets_raw_next(T, Third),
  H = ets:new(raw_hash_bifs, [set, private]),
  true = ets:insert(H, [{3,c},{1,a},{2,b}]),
  {First,Second,Third,End,
   lists:sort(raw_collect(H, erts_internal:ets_raw_first(H), []))}.

tid_ref_roundtrip() ->
  T = ets:new(tid_ref_roundtrip, [set, private]),
  Text = erlang:ref_to_list(T),
  {length(string:tokens(Text, ".")), erlang:list_to_ref(Text) =:= T}.

raw_collect(_Table, '$end_of_table', Acc) -> lists:reverse(Acc);
raw_collect(Table, Key, Acc) ->
  raw_collect(Table, erts_internal:ets_raw_next(Table, Key), [Key|Acc]).

setopts_delete() ->
  T = ets:new(setopts_bifs, [set, private]),
  true = ets:setopts(T, {protection, public}),
  true = ets:insert(T, [{a,1},{b,2}]),
  Count = ets:internal_delete_all(T, undefined),
  {ets:info(T, protection), Count, ets:info(T, size), ets:setopts(T, [])}.

bad_super_user() ->
  {erts_internal:ets_super_user(false),
   try erts_internal:ets_super_user(no) catch error:badarg -> badarg end}.

super_user_access() ->
  T = ets:new(super_user_bifs, [private]),
  true = ets:insert(T, {key, value}),
  ok = erts_internal:ets_super_user(true),
  Found = ets:lookup(T, key),
  ok = erts_internal:ets_super_user(false),
  Found.

binary_info() ->
  T = ets:new(binary_bifs, [set, public]),
  Bin = binary:copy(<<7>>, 100),
  true = ets:insert(T, {key, Bin}),
  lists:sort([{Size, Refc} || {_, Size, Refc} <-
    erts_internal:ets_lookup_binary_info(T, key)]).

setopts_heir() ->
  Parent = self(),
  Child = spawn(fun() ->
    T = ets:new(setopts_heir_bifs, [set, public, {heir, Parent, {old, gift}}]),
    true = ets:setopts(T, {protection, protected}),
    Parent = ets:info(T, heir),
    true = ets:setopts(T, {heir, none}),
    none = ets:info(T, heir),
    true = ets:setopts(T, {heir, Parent}),
    Parent = ets:info(T, heir),
    true = ets:setopts(T, {heir, Parent, {new, gift}}),
    ets:insert(T, {key, value}),
    Parent ! {table, T}
  end),
  receive {table, T} ->
    receive {'ETS-TRANSFER', T, Child, {new, gift}} -> ets:info(T, owner) =:= self()
    after 1000 -> timeout end
  after 1000 -> {timeout, Child} end.

request_all_schedulers() ->
  2 = erlang:system_info(schedulers),
  Parent = self(),
  Owners = [spawn_opt(fun() ->
      T = ets:new(ets_all_probe, [public]),
      Parent ! {ready, self(), T},
      ets_all_owner(Parent)
    end, [{scheduler, S}]) || S <- [1,2]],
  [First, Second] = Owners,
  A = receive {ready, First, FirstTable} -> FirstTable end,
  B = receive {ready, Second, SecondTable} -> SecondTable end,
  Separate = ets_all_counts([A,B]),
  First ! {delete, B},
  receive deleted -> ok end,
  AfterDelete = ets_all_counts([A,B]),
  Monitor = monitor(process, First),
  First ! stop,
  receive {'DOWN', Monitor, process, First, normal} -> ok end,
  Second ! stop,
  {Separate, AfterDelete, ets_all_counts([A,B])}.

ets_all_owner(Parent) ->
  receive
    {delete, Table} -> true = ets:delete(Table), Parent ! deleted, ets_all_owner(Parent);
    stop -> ok
  end.

ets_all_counts(Tables) ->
  Ref = ets:internal_request_all(),
  ets_all_counts(Ref, Tables).

ets_all_counts(Ref, Tables) ->
  lists:sort([receive {Ref, Reply} ->
    length([Table || Table <- Tables, lists:member(Table, Reply)])
  end || _ <- [1,2]]).

request_all_yield() ->
  2 = erlang:system_info(schedulers),
  Parent = self(),
  Child = spawn_opt(fun() ->
      Tables = [ets:new(ets_all_yield, []) || _ <- lists:seq(1, 425)],
      Named = ets:new(ets_all_yield, [named_table]),
      already_exists = try ets:new(Named, [named_table])
        catch error:badarg -> already_exists end,
      Parent ! {ready, [Named|Tables]},
      receive stop -> ok end
    end, [{scheduler, 2}]),
  Tables = receive {ready, Ts} -> Ts end,
  Refs = [ets:internal_request_all() || _ <- [1,2,3]],
  Counts = [ets_all_counts(Ref, Tables) || Ref <- Refs],
  Child ! stop,
  Counts.
"#;

fn run(function: &str, reference: &RefErl, beam: &[u8]) {
    let expected = reference.call("ets_bifs_diff", function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, beam).unwrap();
    let actual = vm
        .eval_scheduled("ets_bifs_diff", function, &[], 2)
        .unwrap_or_else(|error| panic!("{function}: {error}"));
    assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
}

#[test]
fn ets_bifs_match_spec_test_matches_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference
        .compile_named("ets_bifs_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_bifs_diff", &beam).unwrap();
    run("match_spec", &reference, &beam);
    run("match_spec_run_r", &reference, &beam);
}

#[test]
fn ets_bifs_match_spec_guard_bifs_match_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference
        .compile_named("ets_bifs_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_bifs_diff", &beam).unwrap();
    run("match_spec_guard_bifs", &reference, &beam);
}

#[test]
fn ets_bifs_match_spec_trace_control_word_matches_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference
        .compile_named("ets_bifs_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_bifs_diff", &beam).unwrap();
    run("match_spec_tcw", &reference, &beam);
}

#[test]
fn ets_bifs_raw_key_walk_matches_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference
        .compile_named("ets_bifs_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_bifs_diff", &beam).unwrap();
    run("raw_walk", &reference, &beam);
}

#[test]
fn ets_table_magic_reference_text_roundtrips_like_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference
        .compile_named("ets_bifs_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_bifs_diff", &beam).unwrap();
    run("tid_ref_roundtrip", &reference, &beam);
}

#[test]
fn ets_bifs_setopts_and_delete_all_match_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference
        .compile_named("ets_bifs_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_bifs_diff", &beam).unwrap();
    run("setopts_delete", &reference, &beam);
    run("new_options", &reference, &beam);
    run("bad_super_user", &reference, &beam);
    run("super_user_access", &reference, &beam);
    run("binary_info", &reference, &beam);
    run("setopts_heir", &reference, &beam);
}

#[test]
fn ets_internal_request_all_lists_tables_on_their_creating_schedulers() {
    crate::common::Vm::request_eval_plus_s(2);
    let reference = RefErl::start_with_erl_args(&["+S", "2:2"]).expect("OTP 29 reference runtime");
    let beam = reference
        .compile_named("ets_bifs_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_bifs_diff", &beam).unwrap();
    run("request_all_schedulers", &reference, &beam);
}

#[test]
fn ets_internal_request_all_resumes_scheduler_auxiliary_work() {
    crate::common::Vm::request_eval_plus_s(2);
    let reference = RefErl::start_with_erl_args(&["+S", "2:2"]).expect("OTP 29 reference runtime");
    let beam = reference
        .compile_named("ets_bifs_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_bifs_diff", &beam).unwrap();
    run("request_all_yield", &reference, &beam);
}
