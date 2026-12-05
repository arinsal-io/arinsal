use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(ets_select_diff).
-export([selections/0, compressed_selects/0, mutations/0, compiled/0, errors/0, info/0,
         bound_key_reads/0, bound_key_mutations/0, fixation_select_delete/0, fixation_delete_all/0,
         trapped_mutations/0, ordered_bound_mutations/0, catree_routed_range/0]).

collect_select(T, Spec, Limit) ->
  case ets:select(T, Spec, Limit) of
    {Rows, '$end_of_table'} -> Rows;
    {Rows, Cont} -> Rows ++ collect_select_cont(Cont);
    Rows -> Rows
  end.
collect_select_cont(Cont) ->
  case Cont of '$end_of_table' -> []; _ -> collect_select_cont1(Cont) end.
collect_select_cont1(Cont) ->
  case ets:select(Cont) of
    '$end_of_table' -> [];
    {Rows, '$end_of_table'} -> Rows;
    {Rows, Next} -> Rows ++ collect_select_cont(Next);
    Rows -> Rows
  end.
collect_reverse(T, Spec, Limit) ->
  case ets:select_reverse(T, Spec, Limit) of
    {Rows, '$end_of_table'} -> Rows;
    {Rows, Cont} -> Rows ++ collect_reverse_cont(Cont);
    Rows -> Rows
  end.
collect_reverse_cont(Cont) ->
  case Cont of '$end_of_table' -> []; _ -> collect_reverse_cont1(Cont) end.
collect_reverse_cont1(Cont) ->
  case ets:select_reverse(Cont) of
    '$end_of_table' -> [];
    {Rows, '$end_of_table'} -> Rows;
    {Rows, Next} -> Rows ++ collect_reverse_cont(Next);
    Rows -> Rows
  end.
collect_match(T, Pattern, Limit) ->
  case ets:match(T, Pattern, Limit) of
    {Rows, '$end_of_table'} -> Rows;
    {Rows, Cont} -> Rows ++ collect_match_cont(Cont);
    Rows -> Rows
  end.
collect_match_cont(Cont) ->
  case Cont of '$end_of_table' -> []; _ -> collect_match_cont1(Cont) end.
collect_match_cont1(Cont) ->
  case ets:match(Cont) of
    '$end_of_table' -> [];
    {Rows, '$end_of_table'} -> Rows;
    {Rows, Next} -> Rows ++ collect_match_cont(Next);
    Rows -> Rows
  end.
collect_objects(T, Pattern, Limit) ->
  case ets:match_object(T, Pattern, Limit) of
    {Rows, '$end_of_table'} -> Rows;
    {Rows, Cont} -> Rows ++ collect_objects_cont(Cont);
    Rows -> Rows
  end.
collect_objects_cont(Cont) ->
  case Cont of '$end_of_table' -> []; _ -> collect_objects_cont1(Cont) end.
collect_objects_cont1(Cont) ->
  case ets:match_object(Cont) of
    '$end_of_table' -> [];
    {Rows, '$end_of_table'} -> Rows;
    {Rows, Next} -> Rows ++ collect_objects_cont(Next);
    Rows -> Rows
  end.
selections() ->
  {select_type(set),select_type(ordered_set),select_type(bag)}.
select_type(Type) ->
  Results = [{a,1},{b,2},{c,3},{d,4},{e,5},{f,6},{f,7}],
  T=ets:new(sel,[Type,public]), ets:insert(T,Results),
  MS=[{{'$1','$2'},[],['$_']}],
  A=lists:sort(collect_select(T,MS,1)),
  B=lists:sort(collect_select(T,MS,3)),
  C=lists:sort(collect_reverse(T,MS,1)),
  M=lists:sort(collect_match(T,{'$1','$2'},1)),
  O=lists:sort(collect_objects(T,{'$1','$2'},3)),
  Count=ets:select_count(T,[{{'$1','_'},[],[true]}]),
  ets:delete(T), {A,B,C,M,O,Count}.
compressed_selects() ->
  [begin
     T=ets:new(compressed,[Type,compressed,{keypos,Keypos}]),
     Rows=case Keypos of 1 -> [{a,1},{b,2},{c,3},{d,4}];
                        2 -> [{1,a},{2,b},{3,c},{4,d}] end,
     true=ets:insert(T,Rows),
     Selected=lists:sort(collect_select(T,[{{'$1','$2'},[],['$_']}],2)),
     Reverse=lists:sort(collect_reverse(T,[{{'$1','$2'},[],['$_']}],2)),
     Matched=lists:sort(collect_match(T,{'$1','$2'},2)),
     Objects=lists:sort(collect_objects(T,{'$1','_'},2)),
     Count=ets:select_count(T,[{{'$1','_'},[],[true]}]),
     {DeleteHead,ReplaceHead,ReplaceBody}=case Keypos of
       1 -> {{b,'_'},{'$1','$2'},[{{'$1',changed}}]};
       2 -> {{'_',2},{'$1','$2'},[{{changed,'$2'}}]}
     end,
     Deleted=ets:select_delete(T,[{DeleteHead,[],[true]}]),
     Replaced=ets:select_replace(T,[{ReplaceHead,[],ReplaceBody}]),
     {Selected,Reverse,Matched,Objects,Count,Deleted,Replaced,lists:sort(ets:tab2list(T))}
   end || {Type,Keypos} <- [{set,1},{ordered_set,1},{set,2},{ordered_set,2}]].
mutations() ->
  T=ets:new(mut,[set,public]), ets:insert(T,{a,1}),
  U=ets:update_counter(T,missing,2,{missing,40}),
  V=ets:update_element(T,missing,{2,99},{missing,5}),
  X=ets:lookup_element(T,missing,2,none),
  ets:insert(T,[{b,2},{c,3}]),
  D=ets:select_delete(T,[{{b,'_'},[],[true]}]),
  R=ets:select_replace(T,[{{c,'$1'},[],[{{c,8}}]}]),
  {U,V,X,D,R,lists:sort(ets:tab2list(T))}.
compiled() ->
  MS=[{{'$1','$2'},[],['$_']}],
  C=ets:match_spec_compile(MS),
  Is=ets:is_compiled_ms(C),
  Run=ets:match_spec_run_r([{a,1},{b,2}],C,[]),
  {Is,Run,ets:is_compiled_ms(MS)}.
errors() ->
  T=ets:new(err,[set]),
  A=try ets:select(T,[],0) catch error:badarg -> badarg end,
  B=try ets:select(T,[],not_a_limit) catch error:badarg -> badarg end,
  C=try ets:match(T,not_a_tuple) catch error:badarg -> badarg end,
  D=try ets:lookup_element(T,missing,1) catch error:badarg -> badarg end,
  E=try ets:update_counter(T,missing,1) catch error:badarg -> badarg end,
  {A,B,C,D,E}.
info() ->
  T=ets:new(meta,[set,{write_concurrency,true},{decentralized_counters,true}]),
  {ets:info(T,decentralized_counters),ets:info(T,id)=/=undefined}.
bound_key_reads() ->
  [begin
    T=ets:new(bound_reads,[set,public|Options]),
    true=ets:insert(T,[{K,[K]} || K <- lists:seq(1,1200)]),
    true=ets:safe_fixtable(T,true),
    true=ets:delete(T,500),
    Heads=[{K,'$1'} || K <- [1200,500,1,1200,0,45]],
    Spec=[{Head,[],['$1']} || Head <- Heads],
    Count=ets:select_count(T,[{Head,[],[true]} || Head <- Heads]),
    Read={ets:select(T,Spec),collect_select(T,Spec,1),Count},
    true=ets:safe_fixtable(T,false),
    true=ets:delete(T),
    Read
   end || Options <- [[],[{write_concurrency,true}],[compressed,{write_concurrency,true}]]].
bound_key_mutations() ->
  T=ets:new(bound_keys,[set]),
  true=ets:insert(T,[{K,K} || K <- lists:seq(1,64)]),
  Deleted=lists:sum([ets:select_delete(T,[{{K,'_'},[],[true]}]) || K <- lists:seq(1,32)]),
  Replaced=lists:sum([ets:select_replace(T,[{{K,'_'},[],[{{K,K+1000}}]}]) || K <- lists:seq(33,64)]),
  {Deleted,Replaced,lists:sort(ets:tab2list(T))}.
trapped_mutations() ->
  [begin
    T=ets:new(trapped_mutations,[Type|Options]),
    true=ets:insert(T,[{K,K} || K <- lists:seq(1,2200)]),
    Replaced=ets:select_replace(T,[{{'$1','$2'},[],[{{'$1',{'+','$2',1}}}]}]),
    Deleted=ets:select_delete(T,[{{'$1','_'},[{'<','$1',2200}],[true]}]),
    Last=ets:tab2list(T),
    true=ets:delete(T),
    {Replaced,Deleted,Last}
   end || Type <- [set,ordered_set],
          Options <- [[],[named_table,{write_concurrency,true}],
                      [{write_concurrency,true},{decentralized_counters,true}]]].
ordered_bound_mutations() ->
  [begin
     T=ets:new(ordered_bound,[ordered_set,compressed,public,{write_concurrency,Concurrent}]),
     true=ets:insert(T,[{{Group,K},K} || Group <- [a,b,c], K <- lists:seq(1,1200)]),
     Replaced=ets:select_replace(T,[{{{b,'$1'},'$2'},[],[{{{{b,'$1'}},{'+','$2',1}}}]}]),
     Before=ets:lookup(T,{b,1200}),
     Deleted=ets:select_delete(T,[{{{b,'$1'},'_'},[{'<','$1',1200}],[true]}]),
     {Replaced,Before,Deleted,ets:info(T,size),ets:lookup(T,{a,1200}),
      ets:lookup(T,{b,1}),ets:lookup(T,{b,1200}),ets:lookup(T,{c,1})}
   end || Concurrent <- [false,true]].
catree_routed_range() ->
  erts_debug:set_internal_state(available_internal_state, true),
  T=ets:new(catree_routed_range,[ordered_set,public,{write_concurrency,true}]),
  true=ets:insert(T,[{{Group,K},K} || Group <- [a,b,c], K <- lists:seq(1,1300)]),
  erts_debug:set_internal_state(ets_force_split,{T,true}),
  [true=ets:insert(T,{{Group,K},K}) || Group <- [a,b,c], K <- [100,400,800,1200]],
  erts_debug:set_internal_state(ets_force_split,{T,false}),
  Spec=[{{{b,'_'},'$1'},[],['$1']}],
  Guarded=[{{{b,'$1'},'_'},[{'>=','$1',100}],[true]}],
  Forward=collect_select(T,Spec,99),
  Reverse=collect_reverse(T,Spec,99),
  Count=ets:select_count(T,Guarded),
  Empty=ets:select(T,[{{{bb,'_'},'$1'},[],['$1']}]),
  Replaced=ets:select_replace(T,[{{{b,'$1'},'$2'},[],[{{{{b,'$1'}},{'+','$2',1}}}]}]),
  Deleted=ets:select_delete(T,Guarded),
  {Forward,Reverse,Count,Empty,Replaced,Deleted,ets:select(T,Spec),
   ets:lookup(T,{a,1300}),ets:lookup(T,{c,1})}.
fixation_select_delete() ->
  [begin
    T=ets:new(fixed_delete,[set,public|Options]),
    true=ets:insert(T,[{K,K} || K <- lists:seq(1,1600)]),
    Parent=self(),
    {Pid,Ref}=spawn_monitor(fun() ->
      true=ets:safe_fixtable(T,true),
      Parent ! {fixed,self()},
      receive unfix -> true=ets:safe_fixtable(T,false) end
    end),
    receive {fixed,Pid} -> ok end,
    Deleted=ets:select_delete(T,[{{'_','_'},[],[true]}]),
    During=ets:info(T,memory),
    Pid ! unfix,
    receive {'DOWN',Ref,process,Pid,normal} -> ok end,
    After=ets:info(T,memory),
    {Deleted,ets:info(T,size),During > After}
   end || Options <- [[],[{write_concurrency,true}],
                      [{write_concurrency,true},{decentralized_counters,true}]]].
fixation_delete_all() ->
  T=ets:new(fixed_delete_all,[set]),
  true=ets:insert(T,[{K,K} || K <- lists:seq(1,20000)]),
  true=ets:safe_fixtable(T,true),
  true=ets:delete_all_objects(T),
  During={ets:info(T,size),ets:info(T,memory)},
  true=ets:safe_fixtable(T,false),
  {During,ets:info(T,size),ets:lookup(T,1)}.
"#;

fn assert_case(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping ETS select differential scenarios");
        return;
    };
    let beam = reference
        .compile_named("ets_select_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_select_diff", &beam).unwrap();
    let expected = reference.call("ets_select_diff", function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("ets_select_diff", function, &[], 2)
        .unwrap_or_else(|error| panic!("{function}: {error}"));
    assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
}

#[test]
fn ets_select_family_matches_otp_29() {
    for function in [
        "selections",
        "compressed_selects",
        "mutations",
        "errors",
        "info",
    ] {
        assert_case(function);
    }
}

#[test]
fn ets_select_bound_key_reads_match_otp_29() {
    assert_case("bound_key_reads");
}

#[test]
fn ets_select_bound_key_hash_buckets_match_otp_29() {
    assert_case("bound_key_mutations");
}

#[test]
fn ets_select_mutation_traps_match_otp_29() {
    assert_case("trapped_mutations");
}

#[test]
fn ets_select_ordered_bound_mutations_match_otp_29() {
    assert_case("ordered_bound_mutations");
}

#[test]
fn ets_catree_select_crosses_only_the_routed_key_range() {
    assert_case("catree_routed_range");
}

#[test]
fn ets_select_delete_while_fixed_matches_otp_29() {
    assert_case("fixation_select_delete");
}

#[test]
fn ets_delete_all_while_fixed_matches_otp_29() {
    assert_case("fixation_delete_all");
}
