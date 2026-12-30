%% Beyond erts: gives every integer type in the `Type` chunk of `tier2_false_ranges` a false range,
%% loads the module, makes every function hot at once and runs all of them. `run/0` returns the
%% outcomes for each false range; all have to be those of the module as compiled.
-module(tier2_false_ranges_run).
-export([run/0]).

-define(INTEGER, (1 bsl 5)).
-define(ANY, ((1 bsl 13) - 1)).
-define(LOWER, (1 bsl 13)).
-define(UPPER, (1 bsl 14)).
-define(UNIT, (1 bsl 15)).

run() ->
    {ok, Beam} = file:read_file(code:which(tier2_false_ranges)),
    [begin
         Installed = tier2_sync:install(fun() -> load(Beam, Range) end, [tier2_false_ranges]),
         Regions = case Installed of
                       none -> none;
                       _ -> [F || {_, F, _} <- Installed, F =/= module_info]
                   end,
         {Range, regions(Regions), [tier2_call:call(tier2_false_ranges, F, Args) || {F, Args} <- cases()]}
     end || Range <- ranges()].

%% As compiled; without; too low; too high; one wrong value; none at all.
ranges() ->
    [compiled, {none, none}, {none, -1000000}, {1000000, none}, {5, 5}, {-1000001, -1000000},
     {1000000, 1000001}, {5, -5}].

%% Every function with a loop runs as a region, or the test compares nothing.
regions(none) -> ok;
regions(Fs) -> [] = [F || {F, _} <- cases(), not lists:member(F, Fs)], ok.

cases() ->
    Xs = lists:seq(-12, 12) ++ [99, 100, 101, 999, -999],
    [{F, [L | Rest]} || {F, Rest} <- [{compare, [[]]}, {between, [0, []]}, {table, [[]]},
                                      {sparse, [[]]}, {arith, [0, []]}, {signs, [0, []]}, {nested, [[]]}],
                        L <- [Xs, lists:reverse(Xs), [4], [5]]]
        ++ [{count, [N, 0]} || N <- [0, 1, 5, 2000]]
        ++ [{bytes, [list_to_binary(lists:seq(90, 110)), 0, []]}].

load(Beam, Range) ->
    _ = code:purge(tier2_false_ranges),
    {ok, _, Chunks} = beam_lib:all_chunks(Beam),
    {ok, New} = beam_lib:build_module([chunk(C, Range) || C <- Chunks]),
    {module, _} = code:load_binary(tier2_false_ranges, "tier2_false_ranges.beam", New).

chunk({"Type", <<Version:32, Count:32, Types/binary>>}, Range) when Range =/= compiled ->
    New = << <<(type(T, Range))/binary>> || T <- types(Types) >>,
    {"Type", <<Version:32, Count:32, New/binary>>};
chunk(C, _) -> C.

types(<<Bits:16, Rest0/binary>>) ->
    Skip = 8 * (min(1, Bits band ?LOWER) + min(1, Bits band ?UPPER)),
    UnitSize = min(1, Bits band ?UNIT),
    <<_:Skip/binary, Unit:UnitSize/binary, Rest/binary>> = Rest0,
    [{Bits, Unit} | types(Rest)];
types(<<>>) -> [].

type({Bits, Unit}, {Min, Max}) when Bits band ?INTEGER =/= 0, Bits band ?ANY =/= ?ANY ->
    Plain = Bits band bnot (?LOWER bor ?UPPER),
    <<(Plain bor flag(Min, ?LOWER) bor flag(Max, ?UPPER)):16, (bound(Min))/binary,
      (bound(Max))/binary, Unit/binary>>;
type({Bits, Unit}, _) -> <<(Bits band bnot (?LOWER bor ?UPPER)):16, Unit/binary>>.

flag(none, _) -> 0;
flag(_, Flag) -> Flag.

bound(none) -> <<>>;
bound(N) -> <<N:64>>.
