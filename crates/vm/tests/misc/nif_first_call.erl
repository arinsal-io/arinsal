%% A dirty NIF is called `Wait` milliseconds after its library was loaded, its module is replaced
%% while it runs, and it raises.
-module(nif_first_call).
-export([run/3]).

run(Library, Dir, Wait) ->
    Started = filename:join(Dir, "started"),
    Go = filename:join(Dir, "go"),
    [file:delete(File) || File <- [Started, Go]],
    Main = self(),
    {Caller, Monitor} = spawn_monitor(fun() ->
        Main ! {result, load_and_call(Library, Wait, name(Started), name(Go))}
    end),
    await(Started),
    Current = process_info(Caller, current_function),
    {module, _} = code:load_file(nif_first_call_target),
    Purged = code:soft_purge(nif_first_call_target),
    ok = file:write_file(Go, <<>>),
    Result = receive {result, Value} -> Value; {'DOWN', Monitor, _, _, Reason} -> Reason end,
    {Current, Purged, class(Result)}.

%% The call leaves no return address in the module: only the running NIF belongs to it.
load_and_call(Library, Wait, Started, Go) ->
    ok = nif_first_call_target:load(Library),
    receive after Wait -> ok end,
    try nif_first_call_target:wait_and_raise(Started, Go)
    catch Class:Reason:Stack -> {Class, Reason, hd(Stack)}
    end.

name(File) -> <<(unicode:characters_to_binary(File))/binary, 0>>.

%% The arguments in the stack trace name files of this run.
class({Class, Reason, {Module, Function, Args, Info}}) ->
    {Class, Reason, Module, Function, length(Args), Info};
class(Other) -> Other.

await(File) ->
    case filelib:is_file(File) of
        true -> ok;
        false -> receive after 5 -> await(File) end
    end.
