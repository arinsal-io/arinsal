-module(ets_match_refs).
-export([calls/0, compiled/0, stale/0]).

refs() ->
  Alias = alias(),
  Cp = binary:compile_pattern([<<"a">>, <<"b">>]),
  [{plain, make_ref()}, {alias, Alias}, {table, ets:new(k, [public])},
   {atomics, atomics:new(1, [])}, {compiled, ets:match_spec_compile([{'_', [], [true]}])},
   {binary_pattern, element(2, Cp)}].

%% Every call that compiles a pattern, on every table type; the reference is in the key, in an
%% element, in a nested term and in a guard, and `Other` is one of the same kind that must not match.
calls() ->
  [{Kind, Type, Options, Place, run(Type, Options, Place, Ref, Other)}
   || {{Kind, Ref}, {Kind, Other}} <- lists:zip(refs(), refs()),
      Type <- [set, ordered_set, bag, duplicate_bag],
      Options <- [[], [compressed], [{write_concurrency, true}]],
      Place <- [key, element, nested, map]].

object(key, Ref) -> {Ref, 1, x};
object(element, Ref) -> {1, Ref, x};
object(nested, Ref) -> {1, [{a, Ref}], x};
object(map, Ref) -> {1, #{a => Ref}, x}.

pattern(Place, Ref) -> setelement(3, object(Place, Ref), '_').

run(Type, Options, Place, Ref, Other) ->
  T = ets:new(t, [Type, public | Options]),
  true = ets:insert(T, object(Place, Ref)),
  Same = pattern(Place, Ref),
  Differs = pattern(Place, Other),
  Reads = [[length(ets:match(T, P)), length(ets:match_object(T, P)),
            ets:select_count(T, [{P, [], [true]}]),
            length(ets:select(T, [{'$1', [{'=:=', '$1', {const, object(Place, R)}}], ['$1']}]))]
           || {P, R} <- [{Same, Ref}, {Differs, Other}]],
  Replaced = [ets:select_replace(T, [{P, [], ['$_']}]) || Type =/= bag, P <- [Differs, Same]],
  true = ets:match_delete(T, Differs),
  Kept = ets:info(T, size),
  true = ets:match_delete(T, Same),
  Gone = ets:info(T, size),
  true = ets:insert(T, object(Place, Ref)),
  Deleted = [ets:select_delete(T, [{P, [], [true]}]) || P <- [Differs, Same]],
  ets:delete(T),
  {Reads, Replaced, Kept, Gone, Deleted}.

%% The terms are copies: a copy of a magic reference has another off-heap link than the original.
compiled() ->
  [{Kind, ets:match_spec_run(copy([{1, Ref}, {2, Other}, {3, x}]),
                             ets:match_spec_compile([{{'$1', Ref}, [], ['$1']}]))}
   || {{Kind, Ref}, {Kind, Other}} <- lists:zip(refs(), refs())].

copy(Term) ->
  T = ets:new(copy, []),
  ets:insert(T, {copy, Term}),
  [{copy, Copy}] = ets:lookup(T, copy),
  ets:delete(T),
  Copy.

%% The compiled pattern outlives the last other reference to what its reference names.
stale() ->
  Self = self(),
  {Pid, Monitor} = spawn_monitor(fun() ->
    Self ! {spec, ets:match_spec_compile([{{'$1', atomics:new(1000, [])}, [], ['$1']}])}
  end),
  Spec = receive {spec, S} -> S end,
  receive {'DOWN', Monitor, process, Pid, normal} -> ok end,
  erlang:garbage_collect(),
  Fresh = [{I, atomics:new(1000, [])} || I <- lists:seq(1, 100)],
  ets:match_spec_run(Fresh, Spec).
