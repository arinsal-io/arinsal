%% Load barrier of the tier-2 differential tests. On erl it only loads. On Arinsal every
%% function of the loaded modules becomes hot at once (`{tier2_install, M, F, A}`): the
%% compiler thread builds, admits and installs its region exactly as for a function its samples
%% made hot, and the barrier waits until the thread has served every request (`tier2_idle`).
%% It returns the functions that have a region then, which the tests compare with the exact
%% list or count they expect.
%% `idle/0` is the compile queue barrier alone. The module uses no macros: tests may compile it
%% from source with the difftest parser.
-module(tier2_sync).
-export([load/1, install/2, idle/0, runtime/0]).

%% `Hot` lists modules (all their functions) and `{M, F, A}`s. Returns the `{M, F, A}` of
%% `Hot` with an installed region after the loads, in `Hot` order: `none` on erl.
load(Hot) ->
    Modules = lists:usort([module(H) || H <- Hot]),
    install(fun() -> [{module, M} = code:ensure_loaded(M) || M <- Modules] end, Hot).

%% `Load` must load new code of the modules of `Hot`. A region the hot sampling installed first
%% counts.
install(Load, Hot) ->
    _ = Load(),
    case runtime() of
        erts ->
            none;
        tier2 ->
            Funs = lists:append([functions(H) || H <- Hot]),
            _ = [erts_debug:get_internal_state({tier2_install, M, F, A}) || {M, F, A} <- Funs],
            ok = erts_debug:get_internal_state(tier2_idle),
            [MFA || {M, F, A} = MFA <- Funs,
                    erts_debug:get_internal_state({tier2_installed, M, F, A})]
    end.

module({M, _, _}) -> M;
module(M) when is_atom(M) -> M.

functions({_, _, _} = MFA) -> [MFA];
functions(M) when is_atom(M) -> [{M, F, A} || {F, A} <- M:module_info(functions)].

%% Returns once the compiler thread has served every request queued so far; at once on erl.
idle() ->
    case runtime() of
        erts -> ok;
        tier2 -> erts_debug:get_internal_state(tier2_idle)
    end.

%% Which runtime this is (`erts` or `tier2`), asked once: erl has no `tier2` internal state.
runtime() ->
    case persistent_term:get(tier2_sync, unknown) of
        unknown ->
            ok = enable_internal_state(),
            Runtime = try erts_debug:get_internal_state(tier2) of
                          C when is_list(C) -> tier2
                      catch
                          error:badarg -> erts
                      end,
            persistent_term:put(tier2_sync, Runtime),
            Runtime;
        Runtime ->
            Runtime
    end.

%% Enables the internal state for this process. A process that enables it first gets a warning
%% report from the emulator (erts_send_warning_to_logger), which `logger` would format
%% asynchronously, autoloading its formatter modules while a test measures; the barrier takes
%% that report itself.
enable_internal_state() ->
    Self = self(),
    Logger = erlang:system_flag(system_logger, Self),
    case erts_debug:set_internal_state(available_internal_state, true) of
        false ->
            receive
                {log, warning, _, _, #{error_logger := #{emulator := true}, pid := Self}} -> ok
            end;
        true ->
            ok
    end,
    Self = erlang:system_flag(system_logger, Logger),
    ok.
