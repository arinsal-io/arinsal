%% Beyond erts: gives P and Q of `tier2_false_types` every type and every two types, makes every
%% function hot at once and runs them on a value of each type. `run/0` returns the answers.
-module(tier2_false_types_run).
-export([run/0]).

-define(TYPES, 13).
-define(ANY, ((1 bsl ?TYPES) - 1)).
-define(LOWER, (1 bsl 13)).
-define(UPPER, (1 bsl 14)).
-define(UNIT, (1 bsl 15)).
%% Binary, float, fun, map, reference, tuple, record: never one word.
-define(BOXED, 2#1110001011010).
-define(NUMBER, 2#0000000101000).
-define(CONS, 2#0000000000100).
%% Integer, pid, port.
-define(ONE_WORD_OR_BOXED, 2#0001100100000).
-define(NEW_REFERENCE, 15).

run() ->
    {ok, Beam} = file:read_file(code:which(tier2_false_types)),
    [begin
         Installed = tier2_sync:install(fun() -> load(Beam, Claim) end, [tier2_false_types]),
         {Claim, loops(Installed),
          [{I, J, equality(Claim, I, J, tier2_false_types:run(I, J, 1))}
           || I <- lists:seq(1, 18), J <- [I, 1 + (I * 7) rem 18], defined(Claim, I), defined(Claim, J)]}
     end || Claim <- claims()].

%% For "a list or an integer" (a pid, a port) erl finds two equal terms unequal that are both boxed
%% and no lists. Arinsal compares them, so the answers of `same` and `other` are put right in erl.
equality(Claim, I, J, Answers) ->
    case tier2_sync:runtime() of
        erts when Claim band ?CONS =/= 0, Claim band ?ONE_WORD_OR_BOXED =/= 0, Claim band ?BOXED =:= 0 ->
            case boxed(I) andalso boxed(J) of
                true ->
                    Equal = I =:= J andalso I =/= ?NEW_REFERENCE,
                    {Before, [[N | _], [M | _] | Behind]} = lists:split(18, Answers),
                    Before ++ [[N | answers(Equal)], [M | answers(not Equal)] | Behind];
                false -> Answers
            end;
        _ -> Answers
    end.
answers(true) -> [yes, yes, yes];
answers(false) -> [no, no, no].

boxed(I) -> lists:member(I, [3, 4, 9, 10, 11, 12, 13, 15, 16, 17, 18]).

claims() ->
    Bits = [1 bsl N || N <- lists:seq(0, ?TYPES - 1)],
    [A bor B || A <- Bits, B <- Bits, A =< B].

%% Every loop runs as a region, or the test compares nothing.
loops(none) -> ok;
loops(Installed) -> 28 = length([F || {_, F, 5} <- Installed]), ok.

%% erl reads through a word that is no pointer where the type has pointers only, and the word
%% before a list where it is a number.
defined(Claim, I) ->
    (boxed(I) orelse Claim band bnot ?BOXED =/= 0)
        andalso (I =/= 8 orelse Claim band bnot ?NUMBER =/= 0).

load(Beam, Claim) ->
    _ = code:purge(tier2_false_types),
    {ok, _, Chunks} = beam_lib:all_chunks(Beam),
    {ok, New} = beam_lib:build_module([chunk(C, Claim) || C <- Chunks]),
    {module, _} = code:load_binary(tier2_false_types, "tier2_false_types.beam", New).

chunk({"Type", <<Version:32, Count:32, Types/binary>>}, Claim) ->
    {"Type", <<Version:32, Count:32, (types(Types, Claim))/binary>>};
chunk(C, _) -> C.

types(<<Bits:16, Rest0/binary>>, Claim) ->
    Skip = 8 * (min(1, Bits band ?LOWER) + min(1, Bits band ?UPPER)) + min(1, Bits band ?UNIT),
    <<Extra:Skip/binary, Rest/binary>> = Rest0,
    Named = length([1 || <<1:1>> <= <<(Bits band ?ANY):?TYPES>>]),
    New = if Named > 5, Named < ?TYPES -> <<Claim:16>>;
             true -> <<Bits:16, Extra/binary>>
          end,
    <<New/binary, (types(Rest, Claim))/binary>>;
types(<<>>, _) -> <<>>.
