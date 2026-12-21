//! The collector moves the following cells of a list in one loop, whole blocks when they are
//! adjacent (docs/runtime/byte-list-building.md). Lists that ascend, descend, mix directions,
//! hold non-immediate heads, share tails, are referenced in the middle, and span the young heap,
//! the old heap, fragments and literals keep their contents, their sharing and their size.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(list_move).
-export([run/0]).

%% Consing descends through the heap; a collected list ascends.
down(N) -> lists:foldl(fun(I, A) -> [I band 255 | A] end, [], lists:seq(1, N)).
%% Runs of K cells between other heap data: K cells, then a pad.
broken(0, _, A, P) -> {A, P};
broken(N, K, A, P) when N rem K =:= 0 -> broken(N - 1, K, [N | A], {N, P});
broken(N, K, A, P) -> broken(N - 1, K, [N | A], P).
%% Every K-th head is boxed, a list, a binary or a float.
heads(N, K) ->
    [case I rem K of
         0 -> element(1 + (I div K) rem 5, {{I}, [I, I], <<I:32>>, I + 0.5, make(I)});
         _ -> I
     end || I <- lists:seq(1, N)].
make(I) -> fun() -> I end.
value(F) when is_function(F) -> {f, F()};
value(X) -> X.

nth(0, L) -> L;
nth(N, [_ | T]) -> nth(N - 1, T).

same(L, Mids) -> [erts_debug:same(nth(P, L), M) || {P, M} <- Mids].

digest(L) -> {length(L), erlang:phash2([value(X) || X <- L])}.

%% Collections: minor ones first promote part of the list, a full one moves both heaps.
collect(0, X) -> X;
collect(G, X) ->
    _ = lists:seq(1, 100 * G),
    erlang:garbage_collect(self(), [{type, element(1 + G rem 2, {minor, major})}]),
    collect(G - 1, X).

check(L0, Tail) ->
    L = L0 ++ Tail,
    N = length(L0),
    Mids = [{P, nth(P, L)} || P <- [1, 7, 8, 9, N div 2, N - 1], P > 0, P < N],
    lists:map(
        fun(G) ->
            {L1, M1, T1} = collect(G, {L, Mids, Tail}),
            Copy = [y | L1],
            erlang:garbage_collect(self(), [{type, minor}]),
            {digest(L1), same(L1, M1), erts_debug:same(nth(N, L1), T1),
             erts_debug:size({L1, M1, T1}), hd(Copy)}
        end, [0, 1, 2, 3, 5]).

child(Parent, F) -> Parent ! {self(), F()}.
fresh(F, Opts) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() -> child(Self, F) end, [monitor | Opts]),
    receive
        {Pid, R} -> erlang:demonitor(Ref, [flush]), R;
        {'DOWN', Ref, process, Pid, Why} -> {down, Why}
    end.

run() ->
    Lit = "a literal tail of more than a few cells",
    Sizes = [1, 2, 7, 8, 9, 10, 15, 16, 17, 18, 24, 25, 40, 100, 1000],
    Opts = [[], [{fullsweep_after, 0}], [{fullsweep_after, 2}], [{min_heap_size, 20000}]],
    A = [{N, fresh(fun() -> {check(down(N), []), check(lists:seq(1, N), Lit),
                             check(lists:reverse(down(N)), down(9))} end, O)}
         || N <- Sizes, O <- Opts],
    B = [{K, fresh(fun() ->
                       {L, P} = broken(400, K, [], []),
                       R = check(L, []),
                       {R, erts_debug:flat_size(P)}
                   end, O)} || K <- lists:seq(1, 20), O <- Opts],
    C = [{K, fresh(fun() -> check(heads(200, K), []) end, O)}
         || K <- lists:seq(1, 18), O <- Opts],
    %% A received list lies in a message fragment until the next collection.
    D = [fresh(fun() ->
                   Self = self(),
                   [spawn(fun() -> Self ! {I, down(I * 13)} end) || I <- lists:seq(1, 20)],
                   Ls = [receive {I, L} -> L end || I <- lists:seq(1, 20)],
                   {[digest(L) || L <- collect(3, Ls)], [digest(lists:reverse(L)) || L <- Ls]}
               end, O) || O <- Opts],
    {A, B, C, D}.
"#;

#[test]
fn list_cells_keep_contents_and_sharing_across_collections() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let beam = reference.compile_named("list_move", SOURCE, &[]).unwrap();
    reference.load("list_move", &beam).unwrap();
    let expected = reference.call("list_move", "run", &[]);
    assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled("list_move", "run", &[], 1).unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}
