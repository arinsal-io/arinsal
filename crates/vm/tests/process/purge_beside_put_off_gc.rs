//! A literal area is retired while processes that use it have a minor collection waiting for a
//! dirty scheduler. A long queue of signals puts the collection off; by the time the request to
//! copy the literals runs, the signals are gone. `erl` 29.1.1 then replaces the old heap of the
//! process without having emptied it (erl_gc.c, erts_garbage_collect_literals) and dies sooner or
//! later, so there is no reference to compare with.

const MODULE: &str = "purge_beside_put_off_gc";

const SOURCE: &str = r#"-module(purge_beside_put_off_gc).
-export([run/1]).

run(Ms) ->
    {ok, M, Beam} = compile:forms(
        [{attribute, 1, module, purge_beside_literal},
         {attribute, 2, export, [{f, 0}]},
         {function, 3, f, 0,
          [{clause, 3, [], [], [{cons, 3, {integer, 3, 1}, {cons, 3, {integer, 3, 2}, {nil, 3}}}]}]}],
        []),
    {module, M} = code:load_binary(M, "x", Beam),
    Users = [spawn_monitor(fun() -> user(M, []) end) || _ <- lists:seq(1, 4)],
    Others = [spawn(fun() -> signals(U) end) || {U, _} <- Users, _ <- [1, 2]]
        ++ [spawn(fun() -> load(M, Beam) end)],
    receive {'DOWN', _, process, _, Why} -> {user, Why}
    after Ms ->
        [exit(P, kill) || P <- Others],
        [begin U ! {stop, self()}, receive {U, Kept} -> Kept after 60000 -> hang end end
         || {U, _} <- Users]
    end.

%% Keeps terms with the literal on its old heap and makes garbage.
user(M, Old) ->
    Kept = lists:sublist([{M:f(), length(Old)} | Old], 40),
    [lists:seq(1, 50) || _ <- lists:seq(1, 20)],
    receive {stop, From} -> From ! {self(), lists:usort([L || {L, _} <- Kept])}
    after 0 -> user(M, Kept)
    end.

signals(P) ->
    [demonitor(monitor(process, P)) || _ <- lists:seq(1, 1500)],
    receive after 1 -> signals(P) end.

load(M, Beam) -> code:purge(M), {module, M} = code:load_binary(M, "x", Beam), load(M, Beam).
"#;

#[test]
fn literals_are_copied_after_a_collection_that_was_put_off() {
    use arinsal_etf::OwnedTerm::{Int, List};
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("erlc");
    let result = crate::common::arinsal_once(MODULE, &beam, "purge_beside_put_off_gc:run(4000)");
    let list = |elems| List {
        elems,
        tail: Box::new(arinsal_etf::OwnedTerm::Nil),
    };
    let kept = list(vec![list(vec![Int(1), Int(2)])]);
    assert_eq!(
        result,
        list(vec![kept.clone(), kept.clone(), kept.clone(), kept])
    );
}
