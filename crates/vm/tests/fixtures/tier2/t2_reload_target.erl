%% The module that is replaced while processes loop in it. Compiled once per VSN.
-module(t2_reload_target).
-export([vsn/0, local_loop/2, remote_loop/2, body_loop/2, stay/1, held_fun/0, call_held/1]).

vsn() -> ?VSN.

%% Local tail calls: the loop stays in the code it started in until told to leave.
local_loop(Ctl, N) ->
    receive
        {From, probe} -> From ! {self(), ?VSN, vsn()}, local_loop(Ctl, N);
        {From, leave} -> From ! {self(), ?VSN, left}, ?MODULE:stay(N);
        stop -> {local_done, ?VSN}
    after 0 -> local_loop(Ctl, spin(100, N))
    end.

%% Fully qualified tail calls: the loop moves to the newest code.
remote_loop(Ctl, N) ->
    receive
        {From, probe} -> From ! {self(), ?VSN, vsn()}, ?MODULE:remote_loop(Ctl, N);
        stop -> {remote_done, ?VSN}
    after 0 -> ?MODULE:remote_loop(Ctl, spin(100, N))
    end.

%% A return address into old code stays on the stack across the loop.
body_loop(Ctl, N) ->
    R = local_loop(Ctl, N),
    {body, ?VSN, R, vsn(), ?MODULE:vsn()}.

stay(N) ->
    receive
        {From, probe} -> From ! {self(), ?VSN, vsn()}, stay(N);
        stop -> {stayed, ?VSN}
    after 0 -> stay(spin(100, N))
    end.

spin(0, N) -> N + 1;
spin(K, N) -> spin(K - 1, N).

held_fun() -> fun(X) -> {?VSN, X} end.

call_held(F) -> F(?VSN).
