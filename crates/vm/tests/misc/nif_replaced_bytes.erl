%% The bytes `load_nif` writes: the code of module `Target` is read before and after the load,
%% and every byte that differs must lie in a function of `Replaced`, less than `Limit` bytes
%% behind its prologue.
-module(nif_replaced_bytes).
-export([load/1, peek/2, run/5]).
-nifs([peek/2]).

load(Library) -> erlang:load_nif(Library, 0).

peek(_Address, _Size) -> erlang:nif_error(not_loaded).

run(Dir, Target, Library, Limit, Replaced) ->
    {module, Target} = code:ensure_loaded(Target),
    Ranges = ranges(Dir, Target),
    First = lists:min([Start || {Start, _, _} <- Ranges]),
    Size = lists:max([Start + Length || {Start, Length, _} <- Ranges]) - First,
    Before = peek(First, Size),
    ok = Target:load(Library),
    After = peek(First, Size),
    Changed = [{Name, Offsets}
               || {Start, Length, Name} <- Ranges,
                  Offsets <- [differ(binary:part(Before, Start - First, Length),
                                     binary:part(After, Start - First, Length), 0)],
                  Offsets =/= []],
    Expected = lists:sort([lists:flatten(io_lib:format("$~s:~s", [Target, Function]))
                           || Function <- Replaced]),
    case lists:sort([Name || {Name, _} <- Changed]) of
        Expected ->
            case [{Name, lists:max(Offsets)} || {Name, Offsets} <- Changed,
                                                 lists:max(Offsets) >= Limit] of
                [] -> ok;
                Beyond -> {beyond_the_native_code, Beyond}
            end;
        Names ->
            {changed, Names, expected, Expected}
    end.

%% `{Start, Length, Name}` of every range the module registered with `+JPperf map`: its header,
%% the CodeInfo and prologue of each function, each function behind its prologue, the footer.
ranges(Dir, Target) ->
    {ok, Map} = file:read_file(filename:join(Dir, "perf-" ++ os:getpid() ++ ".map")),
    Prefix = "$" ++ atom_to_list(Target) ++ ":",
    [{list_to_integer(Start, 16), list_to_integer(Length, 16), Name}
     || Line <- string:lexemes(binary_to_list(Map), "\n"),
        ["0x" ++ Start, Length, Name] <- [string:lexemes(Line, " ")],
        lists:prefix(Prefix, Name)].

differ(<<Byte, Before/binary>>, <<Byte, After/binary>>, Offset) ->
    differ(Before, After, Offset + 1);
differ(<<_, Before/binary>>, <<_, After/binary>>, Offset) ->
    [Offset | differ(Before, After, Offset + 1)];
differ(<<>>, <<>>, _) ->
    [].
