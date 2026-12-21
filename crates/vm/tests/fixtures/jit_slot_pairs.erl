%% Builds and runs `jit_slot_pairs_code`: one function per operand relation (consecutive, reversed,
%% overlapping, same slot, X and Y mixed) of the instructions that move two slots.
-module(jit_slot_pairs).
-export([fixture/0, run/0]).

slots() -> [{x,0},{x,1},{x,2},{y,0},{y,1},{y,2}].

%% The body of every case. x8 is a cons cell and x9 a 3-tuple made by the caller; the bodies in
%% `fresh/0` read a cell, a tuple or a fun environment the function has just written.
bodies() ->
    S = slots(),
    [[{swap,A,B}] || A <- S, B <- S, A =/= B]
        ++ [[{move,A,C},{move,B,D}] || A <- S, B <- S, C <- S, D <- S, A =/= C, B =/= D]
        ++ [[{put_list,A,B,D}] || A <- S, B <- S, D <- S]
        ++ [[tuple([A,B,C], {x,2})] || A <- S, B <- S, C <- S]
        ++ [[map([A,B,C], {x,2})] || A <- S, B <- S, C <- S]
        ++ [[{get_list,{x,8},A,B}] || A <- S, B <- S, A =/= B]
        ++ [elements({x,9}, A, B) || A <- S, B <- S, A =/= B]
        ++ fresh().

fresh() ->
    S = slots(),
    [[{put_list,A,B,{x,3}},{get_list,{x,3},B,A}] || A <- S, B <- S, A =/= B]
        ++ [[tuple([C,A,B], {x,3}) | elements({x,3}, B, A)]
            || A <- S, B <- S, C <- S, A =/= B]
        ++ [[{fun3,[A,B,C]}] || A <- S, B <- S, C <- S].

tuple(Es, D) -> {put_tuple2,D,{list,Es}}.

map([A,B,C], D) ->
    {put_map_assoc,{f,0},{literal,#{}},D,10,{list,[{integer,1},A,{integer,2},B,{integer,3},C]}}.

elements(T, A, B) -> [{get_tuple_element,T,1,A},{get_tuple_element,T,2,B}].

fixture() ->
    Bodies = lists:enumerate(bodies()),
    N = length(Bodies),
    Env = 1,
    Cases = [{warm,I,B} || {I,B} <- Bodies] ++ [{cold,I + N,B} || {I,B} <- Bodies],
    Fs = [env_function(Env)
          | [function(K, I, B, 3 * I, Env) || {K,I,B} <- Cases]],
    Exports = [{name(I),10} || {_,I,_} <- Cases],
    {ok,jit_slot_pairs_code,Beam} =
        compile:forms({jit_slot_pairs_code,Exports,[],#{},Fs,3 * (2 * N + 1) + 1},
                      [from_asm,no_postopt,binary,return_errors]),
    Beam.

name(I) -> list_to_atom("c" ++ integer_to_list(I)).

%% The lifted fun: one argument in front of the three captured values.
env_function(L) ->
    {function,env,4,L + 1,
     [{label,L},{line,[]},{func_info,{atom,jit_slot_pairs_code},{atom,env},4},
      {label,L + 1},{test_heap,5,4},tuple([{x,0},{x,1},{x,2},{x,3}], {x,0}),return]}.

%% `warm` runs the body with the values of the preceding stores in the register cache. `cold` puts a
%% branch target before it, which empties the cache.
function(Kind, I, Body, L, Env) ->
    Break = case Kind of
                warm -> [];
                cold -> [{test,is_nil,{f,L + 2},[{x,7}]},{label,L + 2},
                         {test_heap,{alloc,[{words,20},{floats,0},{funs,1}]},10}]
            end,
    {function,name(I),10,L + 1,
     [{label,L},{line,[]},{func_info,{atom,jit_slot_pairs_code},{atom,name(I)},10},
      {label,L + 1},{test,is_nonempty_list,{f,L},[{x,8}]},
      {test,is_tuple,{f,L},[{x,9}]},{test,test_arity,{f,L},[{x,9},3]},
      {allocate_heap,3,{alloc,[{words,20},{floats,0},{funs,1}]},10},
      {move,{x,4},{y,0}},{move,{x,5},{y,1}},{move,{x,6},{y,2}}]
     ++ Break ++ lists:flatmap(fun(Op) -> op(Op, Env) end, Body)
     ++ [{test_heap,8,4},tuple([{x,0},{x,1},{x,2},{x,3} | [{y,Y} || Y <- [0,1,2]]], {x,0}),
         {deallocate,3},return]}.

%% A fun is called at once with the captured values still in the store queue.
op({fun3,Vs}, Env) ->
    [{make_fun3,{f,Env + 1},0,0,{x,3},{list,Vs}},{move,{x,3},{x,1}},{move,{atom,arg},{x,0}},
     {call_fun,1},{move,{x,0},{x,1}},{move,{x,0},{x,2}},{move,{x,0},{x,3}}];
op(Op, _) -> [Op].

run() ->
    [apply(jit_slot_pairs_code, name(I), [a,"b",{c},4.0,<<"e">>,1 bsl 70,g,h,[hd|tl],{t0,t1,t2}])
     || I <- lists:seq(1, 2 * length(bodies()))].
