//! Beyond erts: binary construction inside tier-2 regions.
//!
//! `bs_create_bin` and `bs_init_writable` run in the region through their baseline emitters from
//! the exact baseline state. Compares against erl 29.1.1, per call in a fresh process: results,
//! exceptions with stack traces and `error_info`, reductions, and the process state a construction
//! leaves (collections, heap size, binary references) for: static and dynamic segments with
//! integers, floats, UTF-8/16/32 and binaries; size errors (`badarg`, `system_limit`);
//! private-append loops (`bs_init_writable` and in-place append) with
//! `binary:referenced_byte_size/1` and `process_info(_, binary)` afterwards; loops whose
//! construction collects (with the collections traced); and `max_heap_size` killing a process
//! inside a construction; match loops whose construction or light BIF call collects while the
//! region holds the match position. The compiler thread installs the regions (`tier2_sync`); a
//! loop that matches and then builds a new binary from the match (`hex/2`, `split/3`, `tag/3`)
//! removes no work on its path and stays baseline, so its cases compare the baseline.

const SOURCE: &str = r#"
-module(tier2_bs_create).
-export([run/0, segs/3, str/2, app/2, utf/2, flt/2, dyn/3, sized/3, words/2,
         keep/3, unesc/3, hex/2, split/3, tag/3, pre/2]).

%% Static segments around a value carried by the loop.
segs(0, _, Acc) -> Acc;
segs(N, X, Acc) -> segs(N - 1, X, [<<N:16, X:8, 1:1, N:7, "ab">> | Acc]).

%% A string segment: the module's string table.
str(0, Acc) -> Acc;
str(N, Acc) -> str(N - 1, [<<N:8, "hello world">> | Acc]).

%% Private append: the accumulator is written in place (`bs_init_writable` before the loop).
app(0, Acc) -> Acc;
app(N, Acc) -> app(N - 1, <<Acc/binary, N:24>>).

%% UTF-8/16/32 segments of a code point from the list.
utf([C | Cs], Acc) -> utf(Cs, <<Acc/binary, C/utf8, C/utf16, C/little-utf32>>);
utf([], Acc) -> Acc.

%% Float segments.
flt([F | Fs], Acc) -> flt(Fs, <<Acc/binary, F/float, F:32/float>>);
flt([], Acc) -> Acc.

%% A dynamic size from the loop.
dyn(0, _, Acc) -> Acc;
dyn(N, B, Acc) -> dyn(N - 1, B, [<<B:N/binary, N:(N rem 9)>> | Acc]).

%% A size the caller passes (errors: negative, not an integer, too large).
sized(0, _, Acc) -> Acc;
sized(N, S, Acc) -> sized(N - 1, S, [<<N:S>> | Acc]).

%% Words joined with a separator: the loop's terms survive each construction's collection.
words([W | Ws], Acc) -> words(Ws, <<Acc/binary, W/binary, $,>>);
words([], Acc) -> Acc.

%% Each iteration keeps the previous binaries in a list: the heap grows until it collects.
keep(0, _, Acc) -> erlang:phash2(Acc);
keep(N, B, Acc) -> keep(N - 1, B, [<<B/binary, N:32>> | Acc]).

%% Match loops whose construction or light BIF call collects while the region holds the match
%% position: the position comes back from the moved context.
unesc(<<$\\, C, Rest/binary>>, Acc, N) -> unesc(Rest, <<Acc/binary, (C + 1)>>, N + 1);
unesc(<<C, Rest/binary>>, Acc, N) -> unesc(Rest, <<Acc/binary, C>>, N);
unesc(<<>>, Acc, N) -> {Acc, N}.

hex(<<C:4, D:4, Rest/binary>>, Acc) -> hex(Rest, [<<C, D, (C + D)>> | Acc]);
hex(<<>>, Acc) -> Acc.

split(<<C, Rest/binary>>, Sep, Acc) when C =:= Sep -> split(Rest, Sep, [<<>> | Acc]);
split(<<C, Rest/binary>>, Sep, [H | T]) -> split(Rest, Sep, [<<H/binary, C>> | T]);
split(<<>>, _, Acc) -> Acc.

%% A size error inside the loop raises from the region with the loop's stack.
tag(<<N:8, Rest/binary>>, K, Acc) -> tag(Rest, K, [<<K:8, N:8, K:16>> | Acc]);
tag(<<>>, _, Acc) -> Acc.

pre(<<C, Rest/binary>>, Acc) -> pre(Rest, [integer_to_binary(C) | Acc]);
pre(<<>>, Acc) -> Acc.

strip(St) ->
    [{M, F, A, proplists:get_value(line, Loc), proplists:get_value(error_info, Loc)}
     || {M, F, A, Loc} <- St].

shape(B) when is_binary(B) ->
    {byte_size(B), erlang:phash2(B), binary:referenced_byte_size(B)};
shape(L) when is_list(L) -> {length(L), erlang:phash2(L)};
shape(X) -> X.

%% One call in a fresh process: its result or exception, the reductions it charged, its
%% collections, heap size and binaries after it.
call(F, Args) -> call(F, Args, []).
call(F, Args, Opts) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        Res = try {ok, shape(apply(?MODULE, F, Args))}
              catch C:E:St -> {C, E, strip(St)}
              end,
        {reductions, R1} = process_info(self(), reductions),
        {garbage_collection, G} = process_info(self(), garbage_collection),
        {binary, Bins} = process_info(self(), binary),
        Self ! {self(), Res, {reductions, R1 - R0}, proplists:get_value(minor_gcs, G),
                length(Bins)}
    end, [monitor | Opts]),
    receive
        {Pid, Res, Reds, Gcs, NBins} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            {F, Res, Reds, Gcs, NBins};
        {'DOWN', Ref, _, _, Why} ->
            {F, down, Why}
    end.

%% The collections a traced call runs, as `gc_minor_start` events with the heap sizes.
traced(F, Args) ->
    Self = self(),
    Tracer = spawn(fun() -> tracer(Self, []) end),
    {Pid, Ref} = spawn_opt(fun() ->
        receive go -> ok end,
        _ = apply(?MODULE, F, Args),
        ok
    end, [monitor]),
    erlang:trace(Pid, true, [garbage_collection, {tracer, Tracer}]),
    Pid ! go,
    receive {'DOWN', Ref, _, _, _} -> ok end,
    erlang:trace_delivered(Pid),
    receive {trace_delivered, Pid, _} -> ok end,
    Tracer ! {done, self()},
    receive {events, Es} -> {F, Es} end.

tracer(Parent, Acc) ->
    receive
        {trace, _, Ev, Info} when Ev =:= gc_minor_start; Ev =:= gc_major_start ->
            tracer(Parent, [{Ev, proplists:get_value(heap_size, Info),
                             proplists:get_value(old_heap_size, Info)} | Acc]);
        {trace, _, _, _} -> tracer(Parent, Acc);
        {done, From} -> From ! {events, lists:reverse(Acc)}
    end.

run() ->
    B = list_to_binary([X rem 256 || X <- lists:seq(1, 300)]),
    Ws = [integer_to_binary(X) || X <- lists:seq(1, 4000)],
    Big = list_to_binary([X rem 251 || X <- lists:seq(1, 6000)]),
    Esc = list_to_binary([case X rem 5 of 0 -> [$\\, X rem 200]; _ -> X rem 256 end
                          || X <- lists:seq(1, 6000)]),
    Cases = [{str, [3000, []]}, {segs, [3000, 7, []]}, {segs, [10, -1, []]}, {segs, [5, foo, []]},
             {app, [20000, <<>>]}, {app, [5, <<1:3>>]}, {app, [3, foo]},
             {utf, [lists:seq(16#20, 16#3000, 7), <<>>]}, {utf, [[65, 16#D800, 66], <<>>]},
             {utf, [[16#10FFFF, -1], <<>>]},
             {flt, [[float(X) / 7 || X <- lists:seq(1, 3000)], <<>>]}, {flt, [[1.0, 1 bsl 1100], <<>>]},
             {flt, [[1.5, x], <<>>]},
             {dyn, [200, B, []]}, {dyn, [400, B, []]}, {dyn, [5, foo, []]},
             {sized, [1000, 13, []]}, {sized, [3, -1, []]}, {sized, [3, a, []]},
             {sized, [2, 1 bsl 62, []]}, {sized, [2, 1 bsl 70, []]},
             {words, [Ws, <<>>]}, {words, [[<<"a">>, b], <<>>]},
             {keep, [20000, B, []]}, {keep, [3000, <<1:7>>, []]},
             {unesc, [Esc, <<>>, 0]}, {unesc, [<<"ab\\">>, <<>>, 0]}, {unesc, [<<1:12>>, <<>>, 0]},
             {hex, [Big, []]}, {hex, [<<1:12>>, []]},
             {split, [Big, 7, [<<>>]]}, {split, [<<1, 2, 3>>, 2, []]},
             {tag, [Big, 9, []]}, {tag, [<<1, 2>>, foo, []]}, {tag, [<<1, 2>>, 1 bsl 70, []]},
             {pre, [Big, []]}],
    Calls = [call(F, Args) || {F, Args} <- Cases],
    Killed = call(keep, [1000000, B, []],
                  [{max_heap_size, #{size => 20000, kill => true, error_logger => false}}]),
    Traced = [traced(keep, [20000, B, []]), traced(app, [30000, <<>>]),
              traced(words, [Ws, <<>>]), traced(unesc, [Esc, <<>>, 0]),
              traced(hex, [Big, []]), traced(pre, [Big, []])],
    {Calls, Killed, Traced}.
"#;

/// Region binary construction equals erl on results, exceptions, reductions, collections and
/// binary references. `hex`, `split` and `tag` keep their baseline code, and on x86-64 `unesc`
/// too: storing the registers their constructions collect with costs what a region would save,
/// counted in the backend's own instructions.
#[test]
fn tier2_bs_create_matches_erl() {
    let mut installed = vec![
        "tier2_bs_create:segs/3",
        "tier2_bs_create:str/2",
        "tier2_bs_create:app/2",
        "tier2_bs_create:utf/2",
        "tier2_bs_create:flt/2",
        "tier2_bs_create:dyn/3",
        "tier2_bs_create:sized/3",
        "tier2_bs_create:words/2",
        "tier2_bs_create:keep/3",
    ];
    if cfg!(target_arch = "aarch64") {
        installed.push("tier2_bs_create:unesc/3");
    }
    installed.push("tier2_bs_create:pre/2");
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_bs_create", SOURCE)],
        flags: &[],
        hot: "[{tier2_bs_create, F, A} || {F, A} <- [{segs, 3}, {str, 2}, {app, 2}, {utf, 2}, \
              {flt, 2}, {dyn, 3}, {sized, 3}, {words, 2}, {keep, 3}, {unesc, 3}, {hex, 2}, \
              {split, 3}, {tag, 3}, {pre, 2}]]",
        expr: "tier2_bs_create:run()",
    }
    .assert_matches_erl(&installed);
}
