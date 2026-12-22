//! Beyond erts: a compile request races with what changes the requested code.
//!
//! On Arinsal the compiler thread serves a request while the requesting process goes on: the
//! module instance it compiles for can be replaced by a reload, purged, or get a `call_count`
//! breakpoint before, while or after its region is built and installed. Each round queues the
//! request (`{tier2_install, M, F, A}`), changes the code at once, waits until the compiler
//! thread served it (`tier2_sync:idle/0`) and calls the code: no region may run in a purged or
//! replaced instance or under a breakpoint, so every value, version and call count equals erl's
//! (where the request and the wait do nothing). A control round without a race checks that the
//! request installs the region. The compiler thread also reads the instance's literals, imports,
//! funs and catches while it goes: a last round purges the instances it reads them from.

const SOURCE: &str = r#"
-module(tier2_install_race).
-export([run/0]).

-define(T, tier2_install_race_target).

%% Version `Vsn` of the target: a self tail-call loop whose region the install rule admits.
src(Vsn) ->
    V = integer_to_list(Vsn),
    "-module(tier2_install_race_target).\n"
    "-export([sum/2, vsn/0, lit/2, mk/2, ct/2]).\n"
    "lit(0, Acc) -> {[" ++ V ++ ", lit], Acc};\n"
    "lit(N, _) when is_integer(N), N > 0 -> lit(N - 1, #{k => " ++ V ++ ", l => [1, \"text\"]}).\n"
    "mk(0, F) -> F(" ++ V ++ ");\n"
    "mk(N, _) when is_integer(N), N > 0 -> mk(N - 1, fun(X) -> {X + N, <<\"bytes\">>} end).\n"
    "ct(0, Acc) -> Acc;\n"
    "ct(N, Acc) when is_integer(N), N > 0 ->\n"
    "    A = try lists:nth(N, [1, 2, " ++ V ++ "]) catch error:_ -> 0 end,\n"
    "    ct(N - 1, Acc + A).\n"
    "vsn() -> " ++ V ++ ".\n"
    "sum(0, Acc) -> {" ++ V ++ ", Acc};\n"
    "sum(N, Acc) when is_integer(N), N > 0 -> sum(N - 1, Acc + N * " ++ V ++ ").\n".

beam(Vsn) ->
    {ok, Toks, _} = erl_scan:string(src(Vsn)),
    {ok, ?T, Beam} = compile:forms(forms(Toks, [], []), []),
    Beam.

forms([{dot, _} = Dot | Rest], Cur, Acc) ->
    {ok, Form} = erl_parse:parse_form(lists:reverse([Dot | Cur])),
    forms(Rest, [], [Form | Acc]);
forms([Tok | Rest], Cur, Acc) ->
    forms(Rest, [Tok | Cur], Acc);
forms([], [], Acc) ->
    lists:reverse(Acc).

load(Beam) ->
    {module, ?T} = code:load_binary(?T, "tier2_install_race_target.erl", Beam),
    ok.

%% The compile request of `sum/2` of the current instance (nothing on erl).
request() ->
    request(sum, 2).

request(F, A) ->
    case tier2_sync:runtime() of
        tier2 -> _ = erts_debug:get_internal_state({tier2_install, ?T, F, A}), ok;
        erts -> ok
    end.

installed() ->
    case tier2_sync:runtime() of
        tier2 -> erts_debug:get_internal_state({tier2_installed, ?T, sum, 2});
        erts -> false
    end.

clean() ->
    _ = code:purge(?T),
    _ = code:delete(?T),
    _ = code:purge(?T),
    ok.

%% The request installs the region when nothing races with it.
control(B1) ->
    ok = clean(),
    ok = load(B1),
    ok = request(),
    ok = tier2_sync:idle(),
    {installed() =:= (tier2_sync:runtime() =:= tier2), ?T:sum(1000, 0)}.

%% The other version is loaded and the requested one purged while its compile is pending.
reload(B1, B2) ->
    ok = clean(),
    ok = load(B1),
    ok = request(),
    ok = load(B2),
    _ = code:purge(?T),
    ok = tier2_sync:idle(),
    {?T:vsn(), ?T:sum(1000, 0)}.

%% The requested instance is deleted and purged while its compile is pending, then loaded
%% again.
purge(B1) ->
    ok = clean(),
    ok = load(B1),
    ok = request(),
    true = code:delete(?T),
    _ = code:purge(?T),
    ok = tier2_sync:idle(),
    ok = load(B1),
    ?T:sum(1000, 0).

%% `call_count` is set on the function while its compile is pending: it has no region
%% afterwards (the install excludes it, or the breakpoint unlinks it), and every call counts.
breakpoint(B1) ->
    ok = clean(),
    ok = load(B1),
    ok = request(),
    1 = erlang:trace_pattern({?T, sum, 2}, true, [local, call_count]),
    ok = tier2_sync:idle(),
    Installed = installed(),
    Res = ?T:sum(100, 0),
    Count = erlang:trace_info({?T, sum, 2}, call_count),
    1 = erlang:trace_pattern({?T, sum, 2}, false, [local, call_count]),
    {Installed, Res, Count}.

%% Requests for functions that use every table of the module, one the install rule rejects
%% among them, while the instance is replaced and purged twice.
tables(B1, B2) ->
    ok = clean(),
    [begin
         ok = load(B),
         [ok = request(F, A) || {F, A} <- [{lit, 2}, {mk, 2}, {ct, 2}, {vsn, 0}, {sum, 2}]],
         _ = code:purge(?T)
     end || B <- [B1, B2, B1]],
    Before = calls(),
    ok = tier2_sync:idle(),
    {Before, calls()}.

calls() ->
    {?T:lit(50, none), ?T:mk(50, none), ?T:ct(50, 0), ?T:vsn(), ?T:sum(50, 0)}.

run() ->
    B1 = beam(1),
    B2 = beam(2),
    Rounds = lists:seq(1, 30),
    Res = {[control(B1) || _ <- Rounds],
           [reload(B1, B2) || _ <- Rounds],
           [purge(B1) || _ <- Rounds],
           [breakpoint(B1) || _ <- Rounds],
           [tables(B1, B2) || _ <- Rounds]},
    ok = clean(),
    Res.
"#;

/// Reloads, purges and breakpoints racing with compile requests leave no region in code that
/// changed, and the code gives erl's values and call counts.
#[test]
fn install_racing_reload_purge_and_breakpoint_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_install_race", SOURCE)],
        flags: &[],
        hot: "[]",
        expr: "tier2_install_race:run()",
    }
    .assert_matches_erl(&[]);
}
