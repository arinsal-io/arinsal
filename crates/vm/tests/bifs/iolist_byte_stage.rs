//! Differential tests for the staged unit-8 conversion of docs/runtime/byte-list-building.md:
//! stage edges, spill to the ordinary copy, first error after progress, visit-credit and
//! publication boundaries, traps with GC and exit.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

fn run_both(module: &str, source: &str) {
    let reference = RefErl::start().expect("OTP 29 reference");
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    assert_eq!(expected, CallResult::Ok(actual.term));
}

const CONVERT: &str = r#"
frame(X, [{M, F, Args, Info} | _]) -> {M, F, Args =:= [X], Info}.
convert(X) ->
    [try F(X) of
         B -> {byte_size(B), erlang:phash2(B), binary:referenced_byte_size(B),
               erts_debug:same(B, X)}
     catch C:R:St -> {C, R, frame(X, St)}
     end || F <- [fun erlang:iolist_to_binary/1, fun erlang:list_to_binary/1,
                  fun binary:list_to_bin/1]].
"#;

fn with_convert(source: &str) -> String {
    source.replace("%%CONVERT%%", CONVERT)
}

#[test]
fn byte_stage_identity_and_edges() {
    let source = with_convert(
        r#"
-module(byte_stage_edges).
-export([run/0]).
%%CONVERT%%
run() ->
    Big = binary:copy(<<7>>, 32768),
    <<_:5/binary, View:200/binary, _/binary>> = Big,
    <<_:3, Unaligned:20/binary, _/bitstring>> = binary:copy(<<16#a5>>, 30),
    All = lists:seq(0, 255),
    Sizes = [0, 1, 31, 32, 33, 63, 64, 65, 4095, 4096, 4097],
    Res = [convert(X) || X <-
        [[], [[]], [[], []], [<<>>], [<<1>>], [View], [Unaligned], [Big],
         [0, 0 | <<0>>], [[[[0]]], 0], All, [All, [All]] |
         [lists:duplicate(N, 0) || N <- Sizes] ++
         [[lists:duplicate(N, 255), <<1>>] || N <- Sizes] ++
         [[[N rem 256, <<N:16>>] || _ <- lists:seq(1, N)] || N <- [0, 1, 1000, 1400]]]],
    {Res, byte_size(View), binary:referenced_byte_size(View)}.
"#,
    );
    run_both("byte_stage_edges", &source);
}

#[test]
fn byte_stage_spill_and_bulk_copy() {
    let source = with_convert(
        r#"
-module(byte_stage_spill).
-export([run/0]).
%%CONVERT%%
leaf(N) -> list_to_binary([I rem 251 || I <- lists:seq(1, N)]).
run() ->
    Leaves = [leaf(N) || N <- [31, 32, 33, 63, 64, 65, 3 * 1024 * 1024]],
    Run = lists:duplicate(4000, 97),
    Shared = binary:copy(<<1,2,3,4,5,6,7,8,9>>, 8),
    Subs = [S || Off <- lists:seq(0, 7), <<_:Off, S:31/binary, _/bitstring>> <- [Shared]],
    Literal = <<"a literal binary longer than thirty-two bytes">>,
    Writable = <<<<"w">>/binary, (leaf(40))/binary>>,
    Appended = <<Writable/binary, "x">>,
    Inputs =
        [[L] ++ [L | L] || L <- Leaves] ++
        [[Run, L] || L <- Leaves] ++
        [[L, Run] || L <- Leaves] ++
        [[Run | L] || L <- Leaves] ++
        [[lists:duplicate(4090, 1), L] || L <- Leaves] ++
        [[lists:duplicate(4080, 1) | Subs], [Subs, Subs, Subs],
         [Literal, Run, Literal], [Writable, Appended, Writable],
         lists:duplicate(200, leaf(31)), lists:duplicate(200, leaf(32))],
    {[convert(X) || X <- Inputs], byte_size(Writable), byte_size(Appended),
     erlang:phash2(Shared)}.
"#,
    );
    run_both("byte_stage_spill", &source);
}

#[test]
fn byte_stage_first_error_after_progress() {
    let source = with_convert(
        r#"
-module(byte_stage_error).
-export([run/0]).
%%CONVERT%%
run() ->
    Bad = [-1, 256, 1 bsl 70, -(1 bsl 70), 1.0, atom, {t}, #{}, make_ref(), self(),
           <<1:1>>, <<1:7>>, fun() -> ok end],
    Prefixes = [[], lists:duplicate(31, 1), lists:duplicate(4096, 1),
                lists:duplicate(5000, 1), [binary:copy(<<1>>, 100000)]],
    Heads = [[P, B] || P <- Prefixes, B <- Bad],
    Tails = [P ++ X || P <- [[1, 2], lists:duplicate(4100, 3)],
                       X <- [42, <<1:3>>, <<1:4>>, atom, <<1,2>>]],
    Pairs = [[<<1:4>>, <<2:4>>], [1, <<1:4>> | <<2:4>>]],
    Repeat = [lists:duplicate(50, binary:copy(<<9>>, 70000)), bad],
    {[convert(X) || X <- Heads ++ Tails ++ Pairs ++ [Repeat]],
     [try erlang:list_to_bitstring(X) catch C:R:St -> {C, R, frame(X, St)} end
      || X <- Pairs ++ Tails]}.
"#,
    );
    run_both("byte_stage_error", &source);
}

#[test]
fn byte_run_credit_and_overflow() {
    // From a fresh timeslice, K empty-list visits plus a few staged bytes put the visit count V
    // below, at and above 8R at copy entry (R: reductions left after sizing), so the staged
    // publication and the ordinary copy with its yield meet at OTP's boundary. Byte runs end at
    // the visit credit: long flat lists trap inside a run. Each row pairs the output with the
    // reductions used.
    let source = r#"
-module(byte_run_credit).
-export([run/0]).
measure(X) ->
    %% No collection inside the measured window: GC timing depends on the fixture heap.
    erlang:garbage_collect(),
    erlang:yield(),
    {reductions, Before} = process_info(self(), reductions),
    R = try erlang:list_to_binary(X) catch C:E -> {C, E} end,
    {reductions, After} = process_info(self(), reductions),
    {erlang:phash2(R), After - Before}.
run() ->
    process_flag(min_heap_size, 400000),
    Empty = [{K, fun() -> [lists:duplicate(K, []), 97, [98 | <<99>>]] end}
             || K <- lists:seq(15880, 16040)],
    Mixed = [{K, fun() -> [lists:duplicate(K, 7) | lists:duplicate(K, [])] end}
             || K <- lists:seq(7940, 8020)],
    Flat = [{N, fun() -> lists:duplicate(N, 1) end}
            || N <- [4095, 4096, 4097, 31999, 32000, 32001]],
    Trailing = [{N, fun() -> [lists:duplicate(N, 1), [], [[]]] end}
                || N <- [31990, 31996, 32000]],
    [{K, measure(Gen())} || {K, Gen} <- Empty ++ Mixed ++ Flat ++ Trailing].
"#;
    run_both("byte_run_credit", source);
}

#[test]
fn iolist_trap_gc_and_exit() {
    let source = r#"
-module(iolist_trap_gc).
-export([run/0]).
deep(0, Acc) -> Acc;
deep(N, Acc) -> deep(N - 1, [N rem 256, Acc]).
frame(X, [{M, F, Args, Info} | _]) -> {M, F, Args =:= [X], Info}.
sparse(0) -> [];
sparse(N) -> [[], sparse(N - 1), [[]]].
run() ->
    Deep = deep(100000, []),
    Flat = lists:duplicate(1000000, 5),
    Sparse = sparse(20000),
    Leaf = [lists:duplicate(7000, 3), binary:copy(<<4>>, 2000000), 9],
    Late = [lists:duplicate(200000, 1), lists:duplicate(200000, 2), bad],
    Self = self(),
    Peer = spawn(fun() -> peer(Self, 0) end),
    Results = [begin
                   Peer ! tick,
                   erlang:garbage_collect(),
                   R = try iolist_to_binary(X)
                       catch C:Reason:St -> {C, Reason, frame(X, St)}
                       end,
                   erlang:garbage_collect(),
                   case R of
                       B when is_binary(B) -> {byte_size(B), erlang:phash2(B)};
                       E -> E
                   end
               end || X <- [Deep, Flat, Sparse, Leaf, Late]],
    Size = iolist_size(Deep) + iolist_size(Sparse) + iolist_size(Leaf),
    Peer ! stop,
    Worker = spawn(fun() -> worker(Flat) end),
    Ref = monitor(process, Worker),
    erlang:yield(),
    exit(Worker, kill),
    Down = receive {'DOWN', Ref, process, Worker, Why} -> Why end,
    erlang:garbage_collect(),
    {Results, Size, Down, erlang:is_process_alive(Worker)}.
peer(Parent, N) ->
    receive
        tick -> peer(Parent, N + 1);
        stop -> N
    end.
worker(X) -> _ = iolist_to_binary(X), worker(X).
"#;
    run_both("iolist_trap_gc", source);
}
