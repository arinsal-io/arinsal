//! Results in heap fragments that a collection moves (docs/runtime/byte-list-building.md): lists,
//! tuples, numbers and binaries that refer to nothing outside of their fragment, the same with a
//! reference to the heap, a literal or another fragment at every place, and terms with off-heap
//! parts. Contents, sharing and the sizes `process_info/2` shows are compared with OTP 29.1.1.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(closed_fragments).
-export([run/1, bytes/0]).

rnd(N) -> rand:uniform(N) - 1.
bin(N) -> << <<(rnd(256))>> || _ <- lists:seq(1, N) >>.
size() -> element(1 + rnd(5), {rnd(4), rnd(20), rnd(70), rnd(300), rnd(3000)}).

%% A term of a kind the linear move sets right at once, or of one it leaves to the sweep.
part(0) -> [rnd(256) || _ <- lists:seq(1, rnd(20))];
part(1) -> {rnd(9), 1.5 * rnd(100), 1 bsl (60 + rnd(200)), -(1 bsl (60 + rnd(200)))};
part(2) -> bin(rnd(64));
part(3) -> {};
part(4) -> [{I, [I | I]} || I <- lists:seq(1, rnd(9))];
part(5) -> maps:from_list([{I, {I}} || I <- lists:seq(1, rnd(50))]);
part(6) -> bin(65 + rnd(100));
part(7) -> <<_:3, B/bits>> = bin(1 + rnd(90)), B;
part(8) -> make_ref();
part(9) -> X = rnd(5), fun() -> X end;
part(10) -> {literal, [1, 2, 3], "tuple"}.

value(F) when is_function(F) -> F();
value(R) when is_reference(R) -> ref;
value(L) when is_list(L) -> list(L);
value(T) when is_tuple(T) -> list_to_tuple(list(tuple_to_list(T)));
value(X) -> X.
list([H | T]) -> [value(H) | list(T)];
list([]) -> [];
list(T) -> value(T).

%% One result each, which lies in a fragment when the heap is full.
result(0, _) -> binary_to_list(bin(size()));
result(1, _) -> B = bin(size() + 3), binary_to_list(B, 2, byte_size(B) - 1);
result(2, Old) -> binary_to_list(bin(size())) ++ Old;
result(3, _) -> binary_to_term(term_to_binary([part(rnd(5)) || _ <- lists:seq(1, rnd(12))]));
result(4, _) -> binary_to_term(term_to_binary([part(rnd(9)) || _ <- lists:seq(1, rnd(12))]));
result(5, Old) -> erlang:make_tuple(rnd(300), Old);
result(6, Old) -> list_to_tuple([rnd(9) || _ <- lists:seq(1, rnd(90))] ++ [Old]);
result(7, Old) -> erlang:append_element({rnd(9), [rnd(9)]}, Old);
result(8, _) -> integer_to_list(1 bsl (8 * rnd(400)));
result(9, _) -> bitstring_to_list(<<(bin(rnd(200)))/binary, 5:3>>);
result(10, _) -> [ets:insert(t, {K, part(rnd(11))}) || K <- [1, 2, 3]], ets:tab2list(t);
result(11, Old) -> self() ! {m, [part(rnd(5)), Old]}, receive {m, M} -> M end;
result(12, _) -> maps:to_list(maps:from_list([{I, 0.5} || I <- lists:seq(1, rnd(60))]));
result(13, _) -> tuple_to_list(list_to_tuple(binary_to_list(bin(rnd(100)))));
result(14, _) -> atom_to_list(erlang:element(1 + rnd(2), {erlang, closed_fragments}));
result(15, _) -> (1 bsl (64 * rnd(300))) * 3.

%% The first of a call's results is dropped now and then: fragments hold garbage as well.
step(Kept, Pad) ->
    %% Results are put into results; the small ones only, so that they do not double each time.
    Old = case [K || K <- Kept, erts_debug:flat_size(K) < 4000] of
              [] -> none;
              Small -> lists:nth(1 + rnd(length(Small)), Small)
          end,
    New = [result(rnd(16), Old) || _ <- lists:seq(1, 1 + rnd(4))],
    Next = lists:sublist(New ++ Kept, 6),
    case rnd(6) of
        0 -> erlang:garbage_collect(self(), [{type, minor}]);
        1 -> erlang:garbage_collect();
        _ -> ok
    end,
    {Next, element(1 + rnd(2), {Pad, New})}.

steps(0, Kept, _, Acc) -> {Kept, Acc};
steps(N, Kept, Pad, Acc) ->
    {Next, Pad1} = step(Kept, Pad),
    steps(N - 1, Next, Pad1,
          [erlang:phash2([value(X) || X <- Next], 1 bsl 32) | Acc]).

%% Every other child has its collections traced.
child(Seed, Opts) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(
        fun() ->
            receive go -> ok end,
            _ = rand:seed(exsss, {Seed, 5, 7}),
            _ = ets:new(t, [named_table]),
            {Kept, Acc} = steps(60, [], [], []),
            Shared = {Kept, Kept},
            erlang:garbage_collect(),
            {A, B} = Shared,
            Self ! {self(), {Acc, erts_debug:same(A, B), erts_debug:size(Shared)}}
        end, [monitor | Opts]),
    Traced = Seed rem 2 =:= 0,
    Traced andalso erlang:trace(Pid, true, [garbage_collection]),
    Pid ! go,
    Result = receive
        {Pid, R} -> receive {'DOWN', Ref, _, _, normal} -> R end;
        {'DOWN', Ref, _, _, Why} -> {down, Why}
    end,
    Delivered = erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, Delivered} -> ok end,
    {Traced =:= (collections(Pid, 0) > 0), Result}.

collections(Pid, N) ->
    receive {trace, Pid, _, _} -> collections(Pid, N + 1) after 0 -> N end.

run(Seed) ->
    [child(Seed * 1000 + I, O)
     || I <- [1, 2],
        O <- [[], [{fullsweep_after, 0}], [{fullsweep_after, 1}], [{min_heap_size, 5000}]]].

%% Every size around the blocks, every alignment, and the memory a loop of them is left with.
bytes() ->
    Self = self(),
    B = list_to_binary([I * 37 band 255 || I <- lists:seq(1, 1200)]),
    A = [begin
             <<_:F/binary, P:N/binary, _/binary>> = B,
             <<_:3, Q:N/binary, _/bits>> = B,
             {binary_to_list(P), binary_to_list(Q), binary_to_list(B, F + 1, F + N),
              binary:bin_to_list(B, F, N), bitstring_to_list(P)}
         end || N <- lists:seq(1, 70) ++ [127, 128, 129, 1000, 1024], F <- [0, 1, 5, 8]],
    {Pid, Ref} = spawn_opt(
        fun() ->
            Sizes = [begin
                         L = binary_to_list(B, 1, 1 + I * 7 rem 1200),
                         {_, G} = process_info(self(), garbage_collection_info),
                         {length(L), lists:sum(L), lists:sort(G)}
                     end || I <- lists:seq(1, 300)],
            Self ! {self(), Sizes}
        end, [monitor]),
    receive {Pid, S} -> receive {'DOWN', Ref, _, _, _} -> {A, S} end end.
"#;

#[test]
fn results_in_fragments_survive_collections_as_in_otp() {
    let reference = RefErl::start().expect("OTP 29 reference");
    let beam = reference
        .compile_named("closed_fragments", SOURCE, &[])
        .unwrap();
    reference.load("closed_fragments", &beam).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let mut check = |function: &str, args: &[i64]| {
        let owned: Vec<_> = args.iter().map(|&arg| OwnedTerm::Int(arg)).collect();
        let expected = reference.call("closed_fragments", function, &owned);
        assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");
        let terms: Vec<_> = args.iter().map(|&arg| Term::small(arg).unwrap()).collect();
        let actual = vm
            .eval_scheduled("closed_fragments", function, &terms, 1)
            .unwrap();
        assert_eq!(expected, CallResult::Ok(actual.term));
    };
    for seed in 1..=36 {
        check("run", &[seed]);
    }
    check("bytes", &[]);
}
