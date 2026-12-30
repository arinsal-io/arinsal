%% BEAM assembly with every choice of equal and different registers for the instructions that write
%% more than one register, or one they also read.
%%
%% Each function is a loop over tuples of four terms. It loads them into the registers of regs/0
%% (two X and two Y registers, each pair next to each other, so that the loader fuses what it can),
%% runs the instructions under test, and keeps what the four registers hold then. The validator of
%% the compiler decides which choices are BEAM code at all.
-module(tier2_registers).
-export([names/0, module/1, cold/2, run/2]).

regs() -> [{x,0}, {x,1}, {y,2}, {y,3}].

names() -> [Name || {Name, _} <- groups()].

%% `{Assembly, [Function], [Function]}`: the module same_<Name>, its functions, and those of them
%% that tier 2 compiles.
module(Name) ->
    {Name, Bodies} = lists:keyfind(Name, 1, groups()),
    Mod = list_to_atom("same_" ++ atom_to_list(Name)),
    {Fs0, Labels} = lists:mapfoldl(fun({I, Body}, L) ->
                                           {function(Mod, list_to_atom("f" ++ integer_to_list(I)), Body, L), L + 5}
                                   end, 1, lists:enumerate(Bodies)),
    Fs = [F || F <- Fs0, beam_validator:validate({Mod, [], [], #{}, [F], Labels}, strong) =:= ok],
    Terms = [{module, Mod}, {exports, [{F, 2} || {function, F, _, _, _} <- Fs]}, {attributes, []}, {labels, Labels}
             | lists:append([[{function, F, A, E} | Is] || {function, F, A, E, Is} <- Fs])],
    {iolist_to_binary([io_lib:format("~0tp.~n", [T]) || T <- Terms]),
     [F || {function, F, _, _, _} <- Fs],
     [F || {function, F, _, _, Is} <- Fs, not lists:any(fun baseline_only/1, Is)]}.

%% The instructions that make tier 2 leave a function to the baseline.
baseline_only(I) ->
    is_tuple(I) andalso
        (lists:member(element(1, I), [get_map_elements, put_map_assoc, put_map_exact, update_record, bs_get_tail])
         orelse size(I) > 1 andalso {element(1, I), element(2, I)} =:= {bif, map_get}).

%% The functions of a module, after the baseline ran them.
cold(Mod, Fs) ->
    persistent_term:put(Mod, run(Mod, Fs)),
    [{Mod, F, 2} || F <- Fs].

run(Mod, Fs) ->
    [{F, [try {ok, Mod:F([Input], [])} catch Class:Reason -> {Class, Reason} end || Input <- inputs(Mod)]} || F <- Fs].

function(Mod, Name, Body, L) ->
    [Info, Entry, Nil, Fail, Bad] = lists:seq(L, L + 4),
    %% Type tests whose outcome is known, for a region is installed only where it removes work. The
    %% BIFs after them take what the region computed from the baseline registers, and the
    %% baseline goes on after the second one.
    Known = fun(Test) -> lists:duplicate(40, {test, Test, {f, Bad}, [{x,0}]}) end,
    Next = fun(V, Test, Bif) ->
                   V ++ Known(Test) ++
                       [{call_ext, 1, {extfunc, erlang, Bif, 1}},
                        {test, is_nonempty_list, {f, Bad}, [{x,0}]},
                        {call_ext, 1, {extfunc, erlang, list_to_tuple, 1}},
                        {test_heap, 2, 1},
                        {put_list, {x,0}, {y,0}, {x,1}}, {move, {y,1}, {x,0}}, {call_last, 2, {f, Entry}, 4}]
           end,
    {function, Name, 2, Entry,
     [{label, Info}, {func_info, {atom, Mod}, {atom, Name}, 2}, {label, Entry},
      {test, is_nonempty_list, {f, Nil}, [{x,0}]},
      {allocate, 4, 2},
      {move, {x,1}, {y,0}},
      {get_list, {x,0}, {x,2}, {y,1}},
      {init_yregs, {list, [{y,2}, {y,3}]}},
      {test, is_tuple, {f, Fail}, [{x,2}]},
      {test, test_arity, {f, Fail}, [{x,2}, 4]}]
     ++ [{get_tuple_element, {x,2}, I, R} || {I, R} <- lists:zip([0, 1, 2, 3], regs())]
     ++ [fail(I, Fail) || I <- Body]
     ++ Next([{test_heap, 5, 2}, {put_tuple2, {x,0}, {list, regs()}}], is_tuple, tuple_to_list)
     ++ [{label, Fail}] ++ Next([{move, {atom, fail}, {x,0}}], is_atom, atom_to_list)
     ++ [{label, Bad}, {move, {atom, bad}, {x,0}}, {deallocate, 4}, return,
         {label, Nil}, {test, is_nil, {f, Info}, [{x,0}]}, {move, {x,1}, {x,0}}, return]}.

%% `fail` stands for the label of the function that is taken when a test or a guard fails.
fail(I, L) when is_tuple(I) -> list_to_tuple([fail(E, L) || E <- tuple_to_list(I)]);
fail({f, fail}, L) -> {f, L};
fail(fail, L) -> {f, L};
fail(I, _) -> I.

%% Swaps that share registers are one rotation of different registers in code from the compiler
%% (all 1993 of them in the beams of OTP 29.1.1 and Elixir 1.20.4). The arm64 loader of erl relies
%% on it: `swap2` of a register that comes back, as in `swap x0 x1, swap x1 x0`, is wrong there.
rotates([{swap, A, B}, {swap, C, D}]) ->
    case length(lists:usort([A, B, C, D])) of
        4 -> true;
        N -> N =:= 3 andalso A =/= B andalso C =/= D
    end;
rotates([{swap, A, _}, {swap, B, _}, {swap, C, D}]) -> length(lists:usort([A, B, C, D])) =:= 4;
rotates(_) -> true.

groups() ->
    R = regs(),
    [{X0, X1}, {Y2, Y3}] = [{{x,0}, {x,1}}, {{y,2}, {y,3}}],
    Bif = fun(Op, Fail, As, D) -> {gc_bif, Op, Fail, 2, As, D} end,
    Cons = fun(S) -> {test, is_nonempty_list, fail, [S]} end,
    Tuple = fun(S, N) -> [{test, is_tuple, fail, [S]}, {test, test_arity, fail, [S, N]}] end,
    Raise = {f, 0},
    [{lists,
      [[Cons(S), {get_list, S, D1, D2}] || S <- R, D1 <- R, D2 <- R, D1 =/= D2]
      ++ [[Cons(S), {A, S, D1}, {B, S, D2}] || S <- R, D1 <- R, D2 <- R, {A, B} <- [{get_hd, get_tl}, {get_tl, get_hd}]]},
     {tuples,
      [Tuple(S, 2) ++ [{get_tuple_element, S, A, D1}, {get_tuple_element, S, 1 - A, D2}]
       || S <- R, D1 <- R, D2 <- R, A <- [0, 1]]
      ++ [Tuple(S, 2) ++ [{get_tuple_element, S, 0, D}, {swap, A, B}] || S <- R, D <- R, A <- R, B <- R]
      ++ [[{put_tuple2, D, {list, [A, B, A]}}] || D <- R, A <- R, B <- R]
      ++ [[{bif, element, Raise, [{integer, 1}, S], D1}, {bif, element, Raise, [{integer, 2}, S], D2}]
          || S <- R, D1 <- R, D2 <- R]},
     {moves,
      [Is || Is <- [[{Op1, A, B}, {Op2, C, D}] || A <- R, B <- R, C <- R, D <- R, Op1 <- [move, swap], Op2 <- [move, swap]]
                 ++ [[{swap, A, B}, {swap, B, C}, {swap, C, D}] || A <- R, B <- R, C <- R, D <- R],
             rotates(Is)]},
     {cons,
      [[{test_heap, 4, 2}, {put_list, X0, T, D}, {put_list, H, T2, D2}]
       || T <- R, D <- R, H <- R, T2 <- R, D2 <- [X1, Y2]]},
     {divrem,
      [[Bif(A, Fail, [L, N], D1), Bif(B, Fail, [L, N], D2)]
       || {A, B} <- [{'div', 'rem'}, {'rem', 'div'}], L0 <- [X0, Y2],
          {N, L} <- [{Y3, L0}, {{integer, -1}, L0}]
              ++ [{{integer, I}, T} || I <- [2, 7, 16], T <- [L0, {tr, L0, {t_integer, any}}, {tr, L0, {t_integer, {0, 1000}}}]],
          D1 <- R, D2 <- R, Fail <- [Raise, fail]]},
     {arith,
      [[Bif(Op, Raise, [A, B], D)]
       || Op <- ['+', '-', '*', 'div', 'rem', 'band', 'bor', 'bxor', 'bsl', 'bsr'], A <- R, B <- R, D <- R]
      ++ [[Bif('*', Raise, [X0, Y2], D1), Bif('+', Raise, As, D2)] || D1 <- R, C <- R, D2 <- R, As <- [[D1, C], [C, D1]]]
      ++ [[Bif(Op, Raise, [A], D)] || Op <- ['-', 'bnot'], A <- R, D <- R]},
     {maps,
      [[{test, is_map, fail, [S]}, {get_map_elements, fail, S, {list, [{atom, key_a}, D1, {atom, key_b}, D2]}}]
       || S <- R, D1 <- R, D2 <- R]
      ++ [[{test, is_map, fail, [S]}, {get_map_elements, fail, S, {list, [{atom, key_a}, D1, K, D2, {atom, key_b}, D3]}}]
          || S <- R, K <- [{atom, key_c}, X0], D1 <- R, D2 <- R, D3 <- R]
      ++ [[{test, is_map, fail, [S]}, {Op, Raise, S, D, 2, {list, [{atom, key_a}, A, {atom, key_b}, B]}}]
          || Op <- [put_map_assoc, put_map_exact], S <- R, D <- R, A <- R, B <- R]
      ++ [[{bif, map_get, Raise, [{atom, key_a}, S], D}] || S <- R, D <- R]},
     {update_record,
      [Tuple(S, 4) ++ [{test_heap, 5, 2}, {update_record, {atom, Hint}, 4, S, D, {list, [2, A, 3, B]}}]
       || Hint <- [reuse, copy], S <- R, D <- R, A <- R, B <- R]},
     {binaries,
      [[{test, bs_start_match3, fail, 2, [S], C},
        {bs_match, fail, C, {commands, [{ensure_at_least, 24, 1}, Seg(D1), {integer, 2, {literal, []}, 8, 1, D2}]}} | Tail]
       || S <- R, C <- R, D1 <- R, D2 <- R,
          Seg <- [fun(D) -> {integer, 2, {literal, []}, 8, 1, D} end, fun(D) -> {binary, 2, {literal, []}, 8, 1, D} end],
          Tail <- [[{bs_get_tail, C, C, 2}], [{bs_get_tail, C, S, 2}], [{move, nil, C}]]]
      ++ [[{bs_create_bin, Raise, 0, 2, 8, D,
            {list, [{atom, binary}, 1, 8, nil, A, {atom, all}, {atom, binary}, 2, 8, nil, B, {atom, all}]}}]
          || D <- R, A <- R, B <- R]}].

%% The tuples that the functions of a module run over.
inputs(same_lists) -> [{[{h,I} | {t,I}], [{h,J} | []], [a | b], [[] | [I]]} || {I, J} <- [{1, 2}, {3, 4}]];
inputs(same_tuples) -> [{{{1,a},{1,b}}, {{2,a},{2,b}}, {{3,a},{3,b}}, {{4,a},{4,b}}}];
inputs(same_divrem) ->
    [{X, 5, Y, 3} || X <- [0, 1, 2, 9, 15, 16, 17, 999], Y <- [1000, 14, 16]];
inputs(same_arith) ->
    [{17, 5, 9, 3}, {-17, 5, -9, 3}, {(1 bsl 59) - 1, 2, 1 bsl 58, 1}, {-(1 bsl 59), 1, -1, 7}, {1 bsl 70, 4, 1 bsl 65, 2}];
inputs(same_maps) ->
    Small = [#{key_a => {I,a}, key_b => {I,b}, key_c => {I,c}} || I <- [1, 2, 3, 4]],
    Large = [maps:merge(M, maps:from_list([{K, K} || K <- lists:seq(1, 40)])) || M <- Small],
    [list_to_tuple(Small), list_to_tuple(Large), {#{}, #{key_a => 1}, #{key_b => 1}, x}, {key_c, #{key_a => 1, key_b => 2, key_c => 3}, #{}, #{}}];
inputs(same_update_record) -> [{{1,a,b,c}, {2,d,e,f}, {3,g,h,i}, {4,j,k,l}}, {{1,a,b,c}, a, b, {4,j,k,l}}];
inputs(same_binaries) -> [{<<1,2,3,4,5>>, <<6,7,8,9>>, <<10,11,12>>, <<13,14,15,16:16>>}, {<<1>>, <<2>>, <<3>>, <<4>>}];
inputs(_) -> [{{v,1}, {v,2}, {v,3}, {v,4}}].
