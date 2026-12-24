//! `bs_create_bin` private append when the source lives on the stack and the buffer must grow.

use arinsal_difftest::{CallResult, RefErl};
use std::fmt::Write;

const MODULE: &str = "bs_private_append_grow";
const SOURCE: &str = r#"
-module(bs_private_append_grow).
-export([run/0, x_source/0, wide/0, y_all/0, across_gc/0, bits/0, reductions/0, traced/0]).
-export([bad_element/0]).
-export([tr/2]).
run() -> [pct(S) || S <- [<<"/%2f">>, <<"%2f">>, <<"/a%2f%41b">>, <<"abc%7e%7E">>]].
%% The accumulator stays in an X register: no call between the loads and the append.
x_source() -> [xs(S, <<>>) || S <- [<<"/%2f">>, <<"ab%2f%2fcd">>, binary:copy(<<"x%41">>, 50)]].
xs(<<$%,C0,C1,Cs/binary>>, Acc) -> xs(Cs, <<Acc/binary,$%,C0,C1>>);
xs(<<C,Cs/binary>>, Acc) -> xs(Cs, <<Acc/binary,C>>);
xs(<<>>, Acc) -> Acc.
%% Five integer segments after a Y-register accumulator, several buffer growths in a row.
wide() -> wd(lists:seq(1, 40), <<>>).
wd([], Acc) -> Acc;
wd([N | T], Acc) ->
    A = id(N), B = id(N + 1), C = id(N + 2),
    wd(T, <<Acc/binary,A,B,C,$-,N:8>>).
%% eval_bits:create_binary: a Y-register accumulator and a sized-at-runtime `all` segment, so
%% the private append takes the runtime size (not the constant-size fast path).
y_all() -> cb([fun() -> <<N:8>> end || N <- lists:seq(1, 300)], <<>>).
cb([F | Fs], Acc) -> B = F(), cb(Fs, <<Acc/binary-unit:1, B/binary-unit:1>>);
cb([], Acc) -> Acc.
pct(S) -> d(S, <<>>).
%% The accumulator stays in a Y register across the calls, and the 3-byte append after a
%% 1-byte buffer takes the grow path of the private append.
d(<<$%,C0,C1,Cs/binary>>, Acc) ->
    H0 = id(C0), H1 = id(C1),
    d(Cs, <<Acc/binary,$%,H0,H1>>);
d(<<C,Cs/binary>>, Acc) -> d(Cs, <<Acc/binary, C>>);
d(<<>>, Acc) -> Acc.
%% Appends with room left, while collections move the accumulator to the old heap and clear
%% its active-writer flag. The added words are charged to the heap that holds its BinRef.
across_gc() ->
    {P, M} = spawn_monitor(fun() -> exit(gc(lists:seq(1, 400), <<>>, [])) end),
    receive {'DOWN', M, process, P, R} -> R end.
gc([], Acc, Rows) -> {erlang:md5(Acc), Rows};
gc([N | T], Acc, Rows) when N rem 40 =:= 0 ->
    erlang:garbage_collect(self(), [{type, case N rem 80 of 0 -> major; _ -> minor end}]),
    Row = {N, byte_size(Acc), vheap()},
    gc(T, <<Acc/binary, N:16, N:32, 0:64>>, [Row | Rows]);
gc([N | T], Acc, Rows) when N rem 13 =:= 0 -> gc(T, <<Acc/binary, N:64>>, [vheap() | Rows]);
gc([N | T], Acc, Rows) -> gc(T, <<Acc/binary, N:16, N:32, 0:64>>, Rows).
vheap() ->
    {_, I} = process_info(self(), garbage_collection_info),
    [proplists:get_value(K, I) || K <- [bin_vheap_size, bin_old_vheap_size]].
bits() -> [erlang:md5(<<(bt(lists:seq(1, 900), S, <<>>))/bitstring, 0:(-(900 * S) band 7)>>) || S <- [1, 3, 7, 13, 61]].
bt([N | T], S, Acc) -> bt(T, S, <<Acc/bitstring, N:S>>);
bt([], _, Acc) -> Acc.
%% The reductions of one long build: the buffer growths are charged, the other appends are not.
reductions() ->
    {P, M} = spawn_monitor(fun() ->
        {_, R0} = process_info(self(), reductions),
        B = bt(lists:seq(1, 1500), 8, <<>>),
        {_, R1} = process_info(self(), reductions),
        exit({byte_size(B), R1 - R0}) end),
    receive {'DOWN', M, process, P, R} -> R end.
%% The trace messages hold on to the accumulator, so every append has to copy it.
traced() ->
    Self = self(),
    {P, M} = spawn_monitor(fun() -> receive go -> exit(tr(lists:seq(1, 60), <<>>)) end end),
    erlang:trace_pattern({bs_private_append_grow, tr, 2}, true, [local]),
    erlang:trace(P, true, [call, {tracer, Self}]),
    P ! go,
    R = receive {'DOWN', M, process, P, Bin} -> Bin end,
    erlang:trace_pattern({bs_private_append_grow, tr, 2}, false, [local]),
    {R, seen([])}.
seen(L) -> receive {trace, _, call, {_, _, [_, Acc]}} -> seen([Acc | L]) after 100 -> L end.
tr([N | T], Acc) -> tr(T, <<Acc/binary, N, (N + 1):16>>);
tr([], Acc) -> Acc.
id(X) when X > 0 -> X;
id(X) -> throw(X).
%% A segment that fails right after an append that called the runtime (the trace message holds
%% the accumulator): the stack trace of every comprehension of `layouts/0`.
bad_element() -> [stack(F) || F <- tuple_to_list(layouts())].
drained() -> receive {trace, _, call, _} -> drained() after 0 -> ok end.
stack(F) ->
    Self = self(),
    {P, M} = spawn_monitor(fun() ->
        receive go -> ok end,
        exit(try F([1, 2, 3, a]) catch error:badarg:St -> [{Mod, N, A} || {Mod, N, A, _} <- St] end)
    end),
    erlang:trace_pattern({bs_private_append_grow, '_', '_'}, true, [local]),
    erlang:trace(P, true, [call, {tracer, Self}]),
    P ! go,
    R = receive {'DOWN', M, process, P, Stack} -> Stack end,
    erlang:trace_pattern({bs_private_append_grow, '_', '_'}, false, [local]),
    drained(),
    R.
"#;

/// 64 comprehensions that differ in the length of the code before the append, so that its
/// return address takes every alignment: a stale word of the stack is a frame or a catch only
/// when its low bits say so.
fn layouts() -> String {
    let mut source = String::new();
    for index in 0..64 {
        let (short, long, segment) = (index % 8, index / 8 % 4, index / 32);
        let first = if segment == 1 { "1:9, " } else { "" };
        write!(source, "l{index}(L) -> << <<{first}X:13>> || X <- L").unwrap();
        (1..=short).for_each(|n| write!(source, ", X =/= -{n}").unwrap());
        (0..long).for_each(|n| write!(source, ", X =/= {}", 1000 + n).unwrap());
        source.push_str(" >>.\n");
    }
    let names: Vec<String> = (0..64).map(|index| format!("fun l{index}/1")).collect();
    writeln!(source, "layouts() -> {{{}}}.", names.join(", ")).unwrap();
    source
}

#[test]
fn private_append_grow_reads_the_stack_source_again() {
    const FUNCTIONS: [&str; 9] = [
        "run",
        "x_source",
        "wide",
        "y_all",
        "across_gc",
        "bits",
        "reductions",
        "traced",
        "bad_element",
    ];
    // Every reference result comes from one `erl`.
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference
        .compile_named(MODULE, &format!("{SOURCE}{}", layouts()), &[])
        .unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = FUNCTIONS.map(|function| reference.call(MODULE, function, &[]));
    drop(reference);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    for (function, expected) in FUNCTIONS.into_iter().zip(expected) {
        let actual = vm
            .eval_scheduled(MODULE, function, &[], 1)
            .map(|outcome| CallResult::Ok(outcome.term))
            .unwrap_or_else(|error| CallResult::TransportError(format!("{error:?}")));
        assert_eq!(expected, actual, "{function}");
    }
}
