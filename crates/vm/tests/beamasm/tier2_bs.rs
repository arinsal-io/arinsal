//! Beyond erts: binary matching inside tier-2 regions.
//!
//! The compiler thread installs the regions of the functions that match binaries, and the test
//! compares, against erl 29.1.1, results, exceptions with stack traces and the reductions each call charges, for: a byte
//! scan self loop and a bit scan at misaligned offsets that run many reduction slices (the loop
//! head yields and its exits re-execute with the committed position), integer segments of every
//! width up to 59 bits in every endianness, small and large sub-binaries and tails, matches failing
//! at each segment, `ensure_exactly` and unit tests, a match context passed on to another function,
//! loops that build sub-binaries until the heap test fails mid-loop (the baseline collects), loops
//! whose match starts on the entry edge exiting mid-loop on an overflow or a float (the exit writes
//! the position back) or passing their context on, a process killed by `max_heap_size` in such a
//! loop, the position save/restore of clause chains, and `json:decode/1`, `binary:split/3` and
//! `string:split/3` on a larger document.

const BS_SOURCE: &str = r#"
-module(tier2_bs).
-export([run/0, scan/2, bits/2, ints/1, subs/1, seg/1, exact/1, units/1,
         esc/1, chunks/2, big_chunks/2, posloop/3, cnt/2, words/2, eqm/1, heap_kill/1,
         doc/1, libs/1, sum8/2, mid/2, mid2/2, esc3/2, utf/2, str/2, split_at/2, dyn/2,
         pfx/2]).

scan(<<C, R/binary>>, N) when C =:= $a -> scan(R, N + 1);
scan(<<_, R/binary>>, N) -> scan(R, N);
scan(<<>>, N) -> N.

sum8(<<C, R/binary>>, S) -> sum8(R, S + C);
sum8(<<>>, S) -> S.

%% The loop's context leaves it mid-loop: to a call (the compiler takes its tail) and to a
%% tail call that matches on (the context itself).
mid(<<$|, R/binary>>, N) -> {N, esc2(R)};
mid(<<_, R/binary>>, N) -> mid(R, N + 1);
mid(<<>>, N) -> N.

mid2(<<$|, R/binary>>, N) -> esc3(R, N);
mid2(<<_, R/binary>>, N) -> mid2(R, N + 1);
mid2(<<>>, N) -> N.

esc3(<<X:8, R/binary>>, N) -> esc3(R, N + X);
esc3(<<>>, N) -> N.

%% A failing string match leaves the position where it was (`emit_i_bs_match_test_heap`
%% jumps to its fail label before it advances): the next clause reads from there, and an
%% overflow exit after it writes back the position of the loop head.
pfx(<<"ab", R/binary>>, N) -> pfx(R, N + 1);
pfx(<<_, R/binary>>, N) -> pfx(R, N + 2);
pfx(<<>>, N) -> N.

%% Loops whose ops a region leaves to the baseline (UTF-8, long strings, tails, dynamic
%% sizes) after the cursor moved in the iteration: each exit writes the position back.
utf(<<C/utf8, R/binary>>, Acc) -> utf(R, [C | Acc]);
utf(<<>>, Acc) -> lists:reverse(Acc);
utf(<<B, R/binary>>, Acc) -> utf(R, [{bad, B} | Acc]).

str(<<"0123456789abcdef", R/binary>>, N) -> str(R, N + 16);
str(<<"xyz", R/binary>>, N) -> str(R, N + 3);
str(<<_, R/binary>>, N) -> str(R, N + 1);
str(<<>>, N) -> N.

split_at(<<$,, R/binary>>, N) -> {N, R};
split_at(<<_, R/binary>>, N) -> split_at(R, N + 1);
split_at(<<>>, N) -> N.

%% A dynamic size exits to the baseline; the `<<>>` its start's fail block compares against
%% is a literal no baseline instruction patched, read from the module's literal area.
dyn(<<L, D:L/binary, R/binary>>, Acc) -> dyn(R, [D | Acc]);
dyn(<<>>, Acc) -> Acc;
dyn(Bad, Acc) -> {Bad, erlang:phash2(Acc)}.

%% Walks a bitstring one bit at a time: every read but one in eight is misaligned.
bits(<<B:1, R/bits>>, Acc) -> bits(R, Acc + B);
bits(<<>>, Acc) -> Acc.

ints(<<A:3, B:13/little, C:7/signed, D:24/little-signed, E:59, F:32/native,
       G:16/signed-native, H:8/signed, I:0, R/bits>>) -> {A, B, C, D, E, F, G, H, I, R};
ints(<<A:5/signed, B:11/signed-little, R/bits>>) -> {short, A, B, R};
ints(_) -> nomatch.

subs(<<A:2/binary, B:9/binary, C:5/bits, D:0/binary, R/bits>>) when byte_size(A) =:= 2 ->
    {A, B, C, D, R};
subs(<<A:70/binary, R/binary>>) -> {big, A, R};
subs(<<A:3/bits, B:67/bits, R/bits>>) -> {odd, A, B, R};
subs(_) -> nomatch.

seg(<<1, 2, X:8, "xyz", R/binary>>) -> {a, X, R};
seg(<<1, Y:16, _/binary>>) -> {b, Y};
seg(<<Z:4, _:4>>) -> {c, Z};
seg(<<_:3, W:13, "!">>) -> {d, W};
seg(_) -> e.

exact(<<A:8, B:8>>) -> A + B;
exact(<<A:24>>) -> A;
exact(<<_:5, A:3>>) -> {bits, A};
exact(_) -> no.

units(<<A:8, R/binary>>) -> {byte, A, R};
units(<<A:3, R/binary-unit:4>>) -> {nibbles, A, R};
units(<<A:1, R/bits>>) -> {bit, A, R};
units(_) -> empty.

%% The match context goes on to esc2/1 (the compiler passes the context, not a sub-binary).
esc(<<H, Rest/binary>>) -> {H, esc2(Rest)};
esc(_) -> none.
esc2(<<X:8, R/binary>>) -> [X | esc2(R)];
esc2(<<_:4>>) -> [half];
esc2(<<>>) -> [].

chunks(<<C:3/binary, R/binary>>, Acc) -> chunks(R, [C | Acc]);
chunks(R, Acc) -> {lists:reverse(Acc), R}.

big_chunks(<<C:100/binary, R/binary>>, Acc) -> big_chunks(R, [C | Acc]);
big_chunks(R, Acc) -> {erlang:md5(term_to_binary(Acc)), R}.

posloop(<<C, Rest/bits>>, Skip, Acc) when C < Skip -> posloop(Rest, Skip, Acc + 1);
posloop(<<_:7, Rest/bits>>, Skip, Acc) -> posloop(Rest, Skip, Acc + 2);
posloop(<<_/bits>>, _, Acc) -> Acc.

cnt(<<$\n, R/binary>>, N) -> cnt(R, N + 1);
cnt(<<_, R/binary>>, N) -> cnt(R, N);
cnt(<<>>, N) -> N.

words(<<A:16/big, B:16/little-signed, R/binary>>, Acc) -> words(R, [{A, B} | Acc]);
words(Bin, Acc) -> {lists:reverse(Acc), Bin}.

eqm(<<"GET ", Rest/binary>>) -> {get, Rest};
eqm(<<"PUT ", Rest/binary>>) -> {put, Rest};
eqm(<<1:1, X:7, _/binary>>) -> {hi, X};
eqm(_) -> other.

%% A loop that keeps every chunk: the heap grows until max_heap_size kills the process.
heap_kill(Bin) ->
    {Pid, Ref} = spawn_opt(fun() -> chunks(Bin, []) end,
                           [monitor, {max_heap_size, #{size => 20000, kill => true,
                                                       error_logger => false}}]),
    receive {'DOWN', Ref, process, Pid, Why} -> Why end.

doc(N) ->
    iolist_to_binary(json:encode(
        #{<<"items">> => [#{<<"id">> => I,
                            <<"name">> => <<"item \"", (integer_to_binary(I))/binary,
                                            "\" é ☃"/utf8>>,
                            <<"vals">> => [I * 1.5, -I, true, null, <<"\\n\t">>]}
                          || I <- lists:seq(1, N)]})).

libs(D) ->
    {erlang:md5(term_to_binary(json:decode(D))),
     length(binary:split(D, <<",">>, [global])),
     length(string:split(D, <<"\"">>, all)),
     json:decode(<<"[1, 2.5e3, \"\\u00e9\\ud83d\\ude00\", {\"a\": [] }]">>)}.

strip(St) -> [{M, F, A, proplists:get_value(line, Loc)} || {M, F, A, Loc} <- St].

%% One call in a fresh process: its result or exception and the reductions it charged.
call(F, Args) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        {reductions, R0} = process_info(self(), reductions),
        Res = try {ok, apply(?MODULE, F, Args)}
              catch C:E:St -> {C, E, strip(St)}
              end,
        {reductions, R1} = process_info(self(), reductions),
        Self ! {self(), Res, {reductions, R1 - R0}}
    end, [monitor]),
    receive
        {Pid, Res, Reds} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            {F, Res, Reds};
        {'DOWN', Ref, _, _, Why} ->
            {F, down, Why}
    end.

%% `tier2_sync` lists the installed regions before the cases: a case that traps on every
%% iteration (the count overflowing to a bignum) may storm-unlink its region by design.
run() ->
    B = list_to_binary([X rem 256 || X <- lists:seq(1, 5000)]),
    A = binary:copy(<<"abcaxa">>, 20000),
    Odd = <<1:3, B/binary>>,
    %% Workloads whose garbage collections erl repeats exactly from run to run (larger ones
    %% vary in erl itself, with its heap sizes, and so do their reductions).
    Mid = binary:copy(<<"0123456789abcdefghij">>, 1500),
    Big = binary:copy(<<"0123456789abcdefghij">>, 30000),
    D = doc(300),
    Ints = <<5:3, 4000:13/little, -3:7/signed, -70000:24/little-signed, 123456789012345:59,
             3000000000:32/native, -2:16/signed-native, -128:8/signed, 1:5>>,
    <<Ints10:10/binary, _/bits>> = Ints,
    Cases = [{scan, [A, 0]}, {scan, [<<>>, 0]}, {scan, [<<1:3>>, 0]}, {scan, [foo, 0]},
             {scan, [A, foo]}, {scan, [Odd, 0]}, {scan, [<<1:3, A/binary>>, 0]},
             %% The count overflows to a bignum mid-loop: the exit writes back the position
             %% before the byte the iteration read.
             {scan, [A, (1 bsl 59) - 3]}, {scan, [<<"a">>, (1 bsl 59) - 1]},
             {sum8, [B, 0]}, {sum8, [B, 0.5]}, {sum8, [<<>>, x]}, {sum8, [Odd, 0]},
             {mid, [<<"abc|", B/binary>>, 0]}, {mid, [<<"abc|", 1:1>>, 0]}, {mid, [<<"ab">>, 0]},
             {mid2, [<<"abcd|", B/binary>>, 0]}, {mid2, [<<"ab">>, 0]},
             {mid2, [<<"ab|", 1:2>>, 0]},
             {pfx, [binary:copy(<<"abxab">>, 100), (1 bsl 59) - 41]},
             {pfx, [binary:copy(<<"xabyy">>, 100), (1 bsl 59) - 41]},
             {pfx, [binary:copy(<<"abxab">>, 100), 0]},
             {utf, [unicode:characters_to_binary(lists:seq(32, 2000) ++ [16#1F600]), []]},
             {utf, [<<"a", 255, "b", 1:1>>, []]}, {utf, [<<>>, []]},
             {str, [binary:copy(<<"0123456789abcdefxyz-0123">>, 500), 0]},
             {str, [<<"0123456789abcde">>, 0]}, {str, [<<"xy", 1:4>>, 0]},
             {split_at, [<<"abcdef,ghi">>, 0]}, {split_at, [binary:copy(<<"x">>, 5000), 0]},
             {split_at, [<<"ab", 1:3>>, 0]},
             {dyn, [<<3, "abc", 0, 2, "xy", 5, "hello">>, []]}, {dyn, [<<3, "ab">>, []]},
             {dyn, [binary:copy(<<4, "abcd">>, 3000), []]},
             {bits, [Odd, 0]}, {bits, [<<>>, 0]}, {bits, [<<255, 1:1>>, 0]},
             {ints, [Ints]}, {ints, [<<-1:5/signed, -5:11/signed-little, 7:2>>]},
             {ints, [<<1:4>>]}, {ints, [Ints10]},
             {subs, [B]}, {subs, [<<1:2/unit:8, 2:9/unit:8, 3:5, 4:3>>]},
             {subs, [binary:part(B, 0, 75)]}, {subs, [Odd]}, {subs, [<<1:69>>]},
             {subs, [<<1:70>>]}, {subs, [<<>>]},
             {seg, [<<1, 2, 3, "xyz", 9>>]}, {seg, [<<1, 2, 3, "xyw", 9>>]},
             {seg, [<<1, 2, 3, "xy">>]}, {seg, [<<1, 2>>]}, {seg, [<<1, 2, 3>>]},
             {seg, [<<7:4, 1:4>>]}, {seg, [<<1:3, 99:13, "!">>]},
             {seg, [<<1:3, 99:13, "?">>]}, {seg, [<<>>]}, {seg, [<<1:7>>]},
             {exact, [<<1, 2>>]}, {exact, [<<1, 2, 3>>]}, {exact, [<<1, 2, 3, 4>>]},
             {exact, [<<1:5, 3:3>>]}, {exact, [<<>>]}, {exact, [<<1:9>>]},
             {units, [<<9, 1, 2>>]}, {units, [<<5:3, 1:4, 2:4>>]}, {units, [<<5:3, 1:5>>]},
             {units, [<<1:1>>]}, {units, [<<>>]},
             {esc, [B]}, {esc, [<<1, 2, 3:4>>]}, {esc, [<<1, 2, 3:3>>]}, {esc, [<<>>]},
             {chunks, [B, []]}, {chunks, [Odd, []]}, {chunks, [Mid, []]},
             {big_chunks, [Mid, []]}, {big_chunks, [Odd, []]},
             {posloop, [B, 100, 0]}, {posloop, [Odd, 50, 0]},
             {cnt, [binary:copy(<<"ab\ncd\n">>, 30000), 0]}, {cnt, [<<"a\nb", 1:1>>, 0]},
             {words, [B, []]}, {words, [Odd, []]},
             {eqm, [<<"GET /x">>]}, {eqm, [<<"PUT /y">>]}, {eqm, [<<"PUT">>]},
             {eqm, [<<200, 1>>]}, {eqm, [<<1>>]}, {eqm, [<<>>]}, {eqm, [<<"GET ", 1:1>>]},
             {heap_kill, [Big]},
             {libs, [D]}],
    [call(F, Args) || {F, Args} <- Cases].
"#;

/// Region binary matches equal erl on results, exceptions, stack traces and reductions.
#[test]
fn tier2_bs_matches_erl() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_bs", BS_SOURCE)],
        flags: &[],
        hot: "[tier2_bs]",
        expr: "tier2_bs:run()",
    }
    .assert_matches_erl(&[
        "tier2_bs:scan/2",
        "tier2_bs:sum8/2",
        "tier2_bs:mid/2",
        "tier2_bs:mid2/2",
        "tier2_bs:esc3/2",
        "tier2_bs:pfx/2",
        "tier2_bs:split_at/2",
        "tier2_bs:bits/2",
        "tier2_bs:chunks/2",
        "tier2_bs:big_chunks/2",
        "tier2_bs:posloop/3",
        "tier2_bs:cnt/2",
        "tier2_bs:words/2",
        "tier2_bs:-run/0-lc$^0/1-0-/1",
    ]);
}

const STOP_SOURCE: &str = r#"
-module(tier2_bs_stop).
-export([run/0, ctx_scan/3, tail_scan/3]).

%% `$` hands the loop's context to a function that matches on (the compiler passes the
%% context): the frame and `init_yregs` run in the region before the call stops it.
ctx_scan(<<>>, Cur, Toks) -> flush(Cur, Toks);
ctx_scan(<<$$, Rest/binary>>, Cur, Toks) ->
    case ctx_tag(Rest) of
        {ok, T, R} -> [{dollar, T, R} | flush(Cur, Toks)];
        error -> ctx_scan(Rest, [$$ | Cur], Toks)
    end;
ctx_scan(<<C, Rest/binary>>, Cur, Toks) -> ctx_scan(Rest, [C | Cur], Toks).

ctx_tag(<<"$", R/binary>>) -> {ok, <<"$">>, R};
ctx_tag(_) -> error.

%% As Elixir compiles a scanner that hands its rest to a regular expression: the callee needs
%% a binary, so `bs_get_tail` (left to the baseline) follows `init_yregs` and its heap test.
tail_scan(<<>>, Cur, Toks) -> flush(Cur, Toks);
tail_scan(<<$', Rest/binary>>, Cur, Toks) -> [{quote, Rest} | flush(Cur, Toks)];
tail_scan(<<"--", Rest/binary>>, Cur, Toks) -> [{comment, Rest} | flush(Cur, Toks)];
tail_scan(<<$$, Rest/binary>>, Cur, Toks) ->
    case tail_tag(Rest) of
        {ok, T, R} -> [{dollar, T, R} | flush(Cur, Toks)];
        error -> tail_scan(Rest, [$$ | Cur], Toks)
    end;
tail_scan(<<C, Rest/binary>>, Cur, Toks) -> tail_scan(Rest, [C | Cur], Toks).

tail_tag(R) ->
    case binary:match(R, <<"$">>) of
        {0, 1} -> {ok, <<"$">>, binary:part(R, 1, byte_size(R) - 1)};
        _ -> error
    end.

flush([], Toks) -> Toks;
flush(Cur, Toks) -> [{code, lists:reverse(Cur)} | Toks].

run() ->
    Ins = [<<"AB$CD">>, <<"SELECT $1::bigint + $2::bigint AS sum">>, <<"x$$y">>, <<"$">>,
           <<"$$">>, <<"a$b$c$$d">>, <<"it's -- $1">>, binary:copy(<<"ab$1 ">>, 2000)],
    [{F, I, lists:usort([?MODULE:F(I, [], []) || _ <- lists:seq(1, 50)])}
     || F <- [ctx_scan, tail_scan], I <- Ins].
"#;

/// A block that an op left to the baseline stops right after its last re-execution point, and
/// the exit writes the match position back there: a frame, `init_yregs` and a heap test before
/// the call or the `bs_get_tail` that stops the block do not keep the context's position stale
/// (smolquery's SQL scanner restarted its scan at a stale position and never finished).
#[test]
fn tier2_bs_stop_writes_position_back() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_bs_stop", STOP_SOURCE)],
        flags: &[],
        hot: "[tier2_bs_stop]",
        expr: "tier2_bs_stop:run()",
    }
    .assert_matches_erl(&["tier2_bs_stop:ctx_scan/3", "tier2_bs_stop:tail_scan/3"]);
}
