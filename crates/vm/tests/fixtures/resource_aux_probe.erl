-module(resource_aux_probe).
-export([run/0, normal/1, dirty/1, unmanaged/1]).
-nifs([normal/1, dirty/1, unmanaged/1]).

normal(_) -> erlang:nif_error(not_loaded).
dirty(_) -> erlang:nif_error(not_loaded).
unmanaged(_) -> erlang:nif_error(not_loaded).

run() ->
    ok = erlang:load_nif(os:getenv("RESOURCE_AUX_PROBE"), 0),
    Parent = self(),
    {Target, Ref} = spawn_monitor(fun() -> receive quit -> ok end end),
    lists:foreach(
        fun({Mode, Release}) ->
            ok = Release(Target),
            PeerMode = Mode + 10,
            await_dtor(Mode),
            await_dtor(PeerMode),
            {monitored_by, [Parent]} = process_info(Target, monitored_by)
        end,
        [{1, fun normal/1}, {2, fun dirty/1}, {3, fun unmanaged/1}]),
    Target ! quit,
    receive {'DOWN', Ref, process, Target, normal} -> ok after 5000 -> error(target_timeout) end,
    receive Other -> error({unexpected_event, Other}) after 0 -> ok end.

await_dtor(Mode) ->
    receive
        {resource_destroyed, Mode, 1, 0, 0} -> ok;
        {resource_destroyed, Mode, Type, Self, Demonitor} ->
            error({unexpected_dtor_context, Mode, Type, Self, Demonitor});
        unexpected_down -> error(unexpected_down)
    after 5000 ->
        error({dtor_timeout, Mode})
    end.
