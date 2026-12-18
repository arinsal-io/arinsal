//! Differential regressions for BeamAsm code paths: native results must match OTP 29.1.1.

use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;
use std::process::Command;

const CHILD: &str = "ARINSAL_NATIVE_REGRESS_CHILD";
const CHILD_MODULE: &str = "ARINSAL_NATIVE_REGRESS_MODULE";
#[cfg(target_arch = "aarch64")]
const MODULE: &str = "native_regress_test";
#[cfg(target_arch = "aarch64")]
const GC_MODULE: &str = "native_regress_gc";
#[cfg(target_arch = "aarch64")]
const FRAMES_MODULE: &str = "native_regress_frames";
// Value-producing comparison BIFs (`bif_is_eq_exact`, `bif_is_ne_exact`, `bif_is_lt`,
// `bif_is_ge`): immediate, small-typed and generic operand paths.
const COMPARE_MODULE: &str = "native_compare_bifs";
const COMPARE_SOURCE: &str = r#"-module(native_compare_bifs).
-export([run/0]).
-compile(no_inline).
eq0(X) -> X =:= 0.
ne0(X) -> X =/= 0.
eqa(X) -> X =:= ok.
eqg(X, Y) -> X =:= Y.
eql(X, Y) -> X == Y.
neg(X, Y) -> X =/= Y.
lt(X, Y) -> X < Y.
ge(X, Y) -> X >= Y.
ge5(X) -> X >= 5.
lt5(X) -> X < 5.
gei(X) when is_integer(X) -> {X >= 5, 5 >= X, X < 5, 5 < X}.
gesm(X, Y) when is_integer(X), X > -10, X < 10, is_integer(Y) -> {X >= Y, Y >= X, X < Y, Y < X}.
geib(X, Y) when is_integer(X), is_tuple(Y) -> {X >= Y, X < Y, Y >= X, Y < X}.
fresh_big(N) -> (1 bsl 80) + N.
fresh_tup(A) -> {A, A + 1, [A]}.
boxed() ->
    B1 = fresh_big(0), B2 = fresh_big(0), B3 = fresh_big(1),
    T1 = fresh_tup(7), T2 = fresh_tup(7), T3 = fresh_tup(8),
    {B1 =:= B2, B1 =:= B3, B1 =/= B3, B1 < B3, B3 >= B1, B1 >= 1.0, 1.0 < B1,
     T1 =:= T2, T1 =/= T3, T1 < T3, T3 >= T1,
     1.0 =:= 1, 1.0 < 2, 1.0 >= 1, 2 >= 1.0, 1 < 1.0, 5.0 < 5, 5.0 >= 5}.
atom_eq(X, Y) when is_atom(X) -> X =:= Y.
atom_ne(X, Y) when is_atom(Y) -> X =/= Y.
guard_atom(X, Y) when is_atom(X), X =:= Y -> eq;
guard_atom(X, Y) when is_atom(X), X =/= Y -> ne;
guard_atom(_, _) -> other.
read_map(#{a := A, {boxed, key} := B, [key] := C}) ->
    {eq0(A), B, C};
read_map(_) -> missing.
map_cases() ->
    Flat = #{a => 0, {boxed, key} => tuple, [key] => list},
    Hash = maps:merge(maps:from_list([{I, I} || I <- lists:seq(1, 40)]), Flat),
    {read_map(Flat), read_map(Hash), read_map(maps:remove([key], Flat)),
     read_map(maps:remove([key], Hash)), read_map(#{}), read_map([]),
     eqg(Flat, binary_to_term(term_to_binary(Flat))),
     eqg(Hash, binary_to_term(term_to_binary(Hash))),
     eql(Hash, Hash#{a := 0.0}), eql(Hash, Hash#{a := 1}),
     eql({<<1:2>>, a}, {<<0:1>>, a}), eql({1, <<1:2>>}, {1.0, <<1:2>>})}.
flatmap_key_cases() ->
    Keys = [ok, [], 1.0, -0.0, 1, 0.0, 0, -1, 1 bsl 80, -(1 bsl 80),
            {key, 1.0}, {key, 1}, {key, 1, 0}, {key, {nested, 1}},
            {key, {nested, 1.0}}, {key, 1 bsl 80}, {key, -(1 bsl 80)},
            <<1>>, <<1:1>>, [1], [1.0], #{key => 1}, #{key => 1.0}],
    Pairs = lists:zip(Keys, lists:seq(1, length(Keys))),
    A = maps:from_list(Pairs),
    B = maps:from_list(lists:reverse(Pairs) ++ [{1, updated}, {{key, 1}, updated}]),
    {maps:to_list(A), maps:to_list(B),
     [maps:get(Key, B) || Key <- Keys],
     maps:to_list(maps:merge(A, B)),
     maps:to_list(maps:from_keys(Keys ++ [1, 1.0], present))}.
run() ->
    Vs = [0, 1, -1, 5, 4, 6, 1 bsl 70, -(1 bsl 70), 0.0, 5.0, 4.9, ok, [], [1], {}, {1}, <<>>, self(), #{}, "a"],
    R = [{eq0(A), ne0(A), eqa(A), ge5(A), lt5(A),
          [{eqg(A,B), neg(A,B), lt(A,B), ge(A,B)} || B <- Vs]} || A <- Vs],
    I = [gei(A) || A <- [0, 5, 4, 6, 1 bsl 70, -(1 bsl 70)]],
    S = [gesm(A, B) || A <- [-9, 0, 5, 9], B <- [-9, 0, 5, 9, 1 bsl 70, -(1 bsl 70)]],
    B = [geib(A, T) || A <- [0, 1 bsl 70], T <- [{}, {1}]],
    {R, I, S, B, boxed(), map_cases(), flatmap_key_cases(),
     atom_eq(ok, ok), atom_eq(ok, 1), atom_eq(ok, {1}),
     atom_ne(1, ok), atom_ne(ok, ok),
     guard_atom(ok, ok), guard_atom(ok, error), guard_atom(1, 1)}.
"#;
#[cfg(target_arch = "x86_64")]
const BIT_GETTER_MODULE: &str = "native_bit_getters";
#[cfg(target_arch = "x86_64")]
const BIT_GETTER_SOURCE: &str = r#"-module(native_bit_getters).
-export([run/0]).
run() ->
    <<Integer:80/little-signed-integer, Tail/binary>> =
        <<-12345678901234567890:80/little-signed-integer, 1, 2, 3>>,
    <<Pair:2/binary, Rest/binary>> = Tail,
    <<Float:32/little-float>> = <<3.25:32/little-float>>,
    ZeroFloat = zero_float(0),
    <<Utf8/utf8>> = <<16#1F642/utf8>>,
    <<Utf16/utf16-little>> = <<16#1F680/utf16-little>>,
    {Integer, Pair, Rest, Float, ZeroFloat, Utf8, Utf16}.
zero_float(Size) ->
    <<Value:Size/float>> = <<>>,
    Value.
"#;
#[cfg(target_arch = "aarch64")]
const LIST_FIELDS_SOURCE: &str = r#"-module(native_list_fields).
-export([run/0]).

head([H|_]) -> H.
tail([_|T]) -> T.
len([_|T], N) -> len(T, N + 1);
len([], N) -> N.

run() -> {head([first|last]), tail([first|last]), tail([first, second]), len([1, 2, 3], 0)}.
"#;
#[cfg(target_arch = "aarch64")]
const BIF_FRAMES_MODULE: &str = "native_bif_frames";

#[cfg(target_arch = "aarch64")]
const BIF_FRAMES_SOURCE: &str = r#"-module(native_bif_frames).
-export([run/0]).

frames([{M, F, A, Info}, {CallerM, CallerF, CallerA, _} | _]) ->
    [{M, F, A, Info}, {CallerM, CallerF, CallerA}].
set_state() ->
    try erts_debug:set_internal_state(foo, foo)
    catch Class:Reason:Stack -> {Class, Reason, frames(Stack)} end.
run() ->
    Dirty1 = try erts_debug:dirty_cpu(reschedule, 1001)
             catch Class1:Reason1:Stack1 -> {Class1, Reason1, frames(Stack1)} end,
    Dirty2 = try erts_debug:dirty_cpu(reschedule, 1001)
             catch Class2:Reason2:Stack2 -> {Class2, Reason2, frames(Stack2)} end,
    [Dirty1, Dirty2, set_state(), set_state()].
"#;

// A failing BIF is the top frame and the calling function the next one, including BIFs
// the scheduler runs for native code (spawn/3) and BIF calls in tail position.
#[cfg(target_arch = "aarch64")]
const FRAMES_SOURCE: &str = r#"-module(native_regress_frames).
-export([run/0]).

bad(e_node) -> node(xxx);
bad(e_plus) -> 1 + b;
bad(e_spawn) -> spawn({}, {}, {});
bad(e_tail_spawn) -> erlang:spawn(id({}), {}, {}).
id(X) -> X.
f(W) -> catch bad(W).

run() ->
    [begin {'EXIT', {R, S}} = f(W), {R, [{M, F, A} || {M, F, A, _} <- lists:sublist(S, 3)]} end
     || W <- [e_node, e_plus, e_spawn, e_tail_spawn]].
"#;

// Match contexts, extracted binaries and tails must survive allocation pressure while
// a match context is saved in a Y register.
#[cfg(target_arch = "aarch64")]
const GC_SOURCE: &str = r#"-module(native_regress_gc).
-export([run/0]).

lines(<<>>, Acc) -> lists:reverse(Acc);
lines(Bin, Acc) ->
    case line(Bin, Bin, []) of
        {stop, Line, Rest} -> lines(Rest, [Line | Acc]);
        More -> lists:reverse([More | Acc])
    end.

line(<<$\n, T/binary>>, Data, Stack) ->
    N = byte_size(Data) - byte_size(T),
    <<Line:N/binary, _/binary>> = Data,
    {stop, rev(Stack, [Line]), T};
line(<<$\r, $\n, T/binary>>, Data, Stack) ->
    N = byte_size(Data) - byte_size(T) - 2,
    <<Line:N/binary, _/binary>> = Data,
    {stop, rev(Stack, [Line, $\n]), T};
line(<<_, T/binary>>, Data, Stack) -> line(T, Data, Stack);
line(<<>>, Data, Stack) -> [Data | Stack].

rev(L, T) -> list_to_binary(lists:reverse(L, T)).

floats(<<F:32/float, R/binary>>, Acc) -> floats(R, [F | Acc]);
floats(<<>>, Acc) -> Acc.

run() ->
    Text = iolist_to_binary([[integer_to_list(I), " line\r\n", binary:copy(<<"x">>, I), "\n"]
                             || I <- lists:seq(1, 90)]),
    Floats = << <<(float(I)):32/float>> || I <- lists:seq(1, 50) >>,
    true = erlang:garbage_collect(),
    Pid = self(),
    Tracer = spawn(fun() -> checked_gc(Pid) end),
    1 = erlang:trace(Pid, true, [garbage_collection, {tracer, Tracer}]),
    Result = {lines(Text, []), lists:sum(floats(Floats, [])),
              [binary_part(Text, 0, 70) =:= Chunk || <<Chunk:70/binary, _/binary>> <- [Text]]},
    1 = erlang:trace(Pid, false, [garbage_collection]),
    Tracer ! check,
    receive {Tracer, true} -> ok; {Tracer, false} -> error(no_collection) end,
    Result.

checked_gc(Pid) ->
    receive check -> ok end,
    Ref = erlang:trace_delivered(Pid),
    Collected = receive
        {trace, Pid, Tag, _} when Tag =:= gc_minor_end; Tag =:= gc_major_end -> true;
        {trace_delivered, Pid, Ref} -> false
    end,
    Pid ! {self(), Collected}.
"#;

// Each case is evaluated separately so one mismatch names its case. Stack frames are cut to
// {M,F,Arity-or-Args} because line information of the caller differs between runs.
#[cfg(target_arch = "aarch64")]
const SOURCE: &str = r#"-module(native_regress_test).
-export([run/0, yget/2, ykey/2]).

top({'EXIT', {Reason, [{M, F, A, _} | _]}}) -> {Reason, M, F, A};
top(Other) -> Other.

id(X) -> X.
% Exported so the map stays untyped. A tuple key plus a call spills both into Y,
% which is the boxed-key map_get / is_map_key path that reads the map after the header test.
yget(K, M) when is_tuple(K) ->
    yid(),
    map_get(K, M).
ykey(K, M) when is_tuple(K) ->
    yid(),
    is_map_key(K, M).
yid() -> ok.

ib(B) when is_binary(B) -> yes;
ib(_) -> no.

ge(X) when is_integer(X), X >= 3 -> big;
ge(_) -> small.

fc1(one) -> ok.
fc3(a, b, c) -> ok.

call1(F) -> F(1).
call2(F, A) -> F(A, 2).

e(N, T) -> element(N, T).
h(L) -> hd(L).
t(L) -> tl(L).
g(N, T) when element(N, T) =:= a -> yes;
g(_, _) -> no.

cc(X) -> case X of a -> 1 end.
bm(X) -> {ok, _} = X.
tc(X) -> try X of a -> 1 after ok end.

wide(K, [A], F, Adj, P, Pad, Enc, Str, Ord, CL, I) when K =:= $p ->
    narrow(A, -1, F, Adj, P, Pad, Enc, list, Str, Ord, CL, I);
wide(_, _, _, _, _, _, _, _, _, _, _) -> other.

narrow(A, B, C, D, E, F, G, H, I, J, K, L) -> {A, B, C, D, E, F, G, H, I, J, K, L}.

bs(X) -> {byte_size(X), bit_size(X)}.
gbs(X) when byte_size(X) > 1 -> big;
gbs(X) when bit_size(X) >= 0 -> small;
gbs(_) -> other.
misc(X) -> [catch length(X), catch abs(X), catch tuple_size(X), catch map_size(X)].

rr(X) -> try throw(X) catch error:_ -> no end.

ov(<<_:144115188075855872/binary-unit:128, 0, _/binary>>) -> 2;
ov(<<_:33554432/binary-unit:128, 0, _/binary>>) -> 1;
ov(_) -> nomatch.
sk(N, B) -> <<_:N/binary, R/binary>> = B, R.
ar(A, B) -> {A + B, A div B}.
nzm(A, B) -> <<(A * B)/float>>.
nzn(A) -> <<(-A)/float>>.
hmf(#{a := _, b := _}) -> ab;
hmf(#{[] := _, 42.0 := _}) -> boxed;
hmf(#{#{k => v} := V}) -> {map_key, V};
hmf(#{}) -> none.
body_key_loop(0, _M, _K, Acc) -> Acc;
body_key_loop(N, M, K, Acc) ->
    Present = is_map_key(K, M),
    Value = case Present of true -> 1; false -> 0 end,
    body_key_loop(N - 1, M, K, Acc + Value).
body_get_loop(0, _M, _K, Acc) -> Acc;
body_get_loop(N, M, K, Acc) -> body_get_loop(N - 1, M, K, Acc + map_get(K, M)).
body_map_bifs() ->
    Flat = #{a => 1},
    Hash = maps:from_list([{I, I + 1} || I <- lists:seq(0, 39)]),
    Boxed = #{{k} => 41},
    [is_map_key(a, Flat), is_map_key(c, Flat), map_get(a, Flat),
     is_map_key(27, Hash), map_get(27, Hash),
     is_map_key({k}, Boxed), map_get({k}, Boxed),
     tmk(Boxed), tmk(Flat), tmk(maps:put({k}, 0, Hash)), tmk(Hash),
     top(catch is_map_key(a, not_a_map)), top(catch map_get(a, not_a_map)),
     top(catch map_get(c, Flat)),
     body_key_loop(100, Flat, a, 0), body_key_loop(100, Flat, c, 0),
     body_get_loop(100, Flat, a, 0),
     body_key_loop(100, Hash, 27, 0), body_get_loop(100, Hash, 27, 0)].
tmk(M) when is_map(M) -> is_map_key({k}, M).
gar(A) when A + 1 > 2 -> big;
gar(_) -> small.
gl(L) when length(L) >= 0 -> ok;
gl(_) -> error.
ga(X) when abs(X) > 1 -> big;
ga(_) -> small.
gn(P) when node(P) =:= nonode@nohost -> local;
gn(_) -> other.
gm(K, M) when map_get(K, M) =:= 1 -> one;
gm(_, _) -> other.
gk(K, M) when is_map_key(K, M) -> yes;
gk(_, _) -> no.
rr2() -> try e(5, {a}) catch throw:_ -> no end.
tsz(A) -> tuple_size(A).
cec() -> try cec1(fun() -> throw(arne) end) catch C:R -> {C, R} end.
cec1(F) -> try cec2(F) after ok end.
cec2(F) -> try F() catch throw:R:S -> erlang:raise(error, R, S) end.
lnc(W) ->
    try
        lnc1(W),
        lnc1(crash)
    catch error:crash:S -> [L || {_, _, _, [_, {line, L}]} <- lists:sublist(S, 2)]
    end.
lnc1(W) -> case id(W) of crash -> erlang:error(crash); _ -> ok end.
ea(T) -> try ea1(T) catch error:oops:S -> [{M, F, A} || {M, F, A, _} <- lists:sublist(S, 2)] end.
ea1(apply) -> erlang:apply(id(erlang), id(error), id([oops, [apply]])), ok;
ea1(apply_last) -> erlang:apply(id(erlang), id(error), id([oops, [apply_last]]));
ea1(double) -> erlang:apply(id(erlang), id(apply), [id(erlang), id(error), id([oops, [double]])]), ok;
ea1(fixed) -> erlang:apply(erlang, apply, [erlang, error, [oops, [fixed]]]), ok.
rec(0) -> erlang:error(oops);
rec(N) -> rec(N - 1), id(ok).
recs() -> try rec(3) catch error:oops:S -> length([x || {_, rec, _, _} <- S]) end.
bsz(S) -> <<0:S>>.
bsi() -> try bsz(id(bad)) catch error:badarg:S -> [{_, _, _, L} | _] = S, lists:keyfind(error_info, 1, L) end.
cl() -> {current_location, {_, F, A, [_, Line]}} = process_info(self(), current_location), {F, A, Line}.
burn(0) -> ok;
burn(N) -> burn(N - 1).
rd() -> {R0, _} = statistics(reductions), burn(id(100000)), {R1, _} = statistics(reductions), R1 - R0 >= 100000.
% `ok` predates the fresh atom, so flatmap (atom index) order differs from name order.
mkm(L, F) -> #{ok => L, aaa_fresh_key => F}.

run() ->
    Buf = prim_buffer:new(),
    [[ge(1), ge(3), ge(a), ge(3.5)],
     top(catch fc1(two)),
     top(catch fc3(a, b, x)),
     top(catch call1(fun(A, B) -> A + B end)),
     top(catch call1(not_a_fun)),
     top(catch call2(fun lists:reverse/1, x)),
     call1(erlang:make_fun(erlang, abs, 1)),
     erlang:fun_info(erlang:make_fun(lists, reverse, 1), arity),
     [catch apply(F, A) || {F, A} <- [{fun erlang:element/2, [1, {a}]},
                                       {fun erlang:max/2, [1, 2]}]],
     [top(catch e(N, T)) || {N, T} <- [{1, {a, b}}, {3, {a}}, {0, {a}}, {x, {a}}, {1, x}]],
     [g(1, {a}), g(2, {a}), g(1, x)],
     [top(catch h(L)) || L <- [[1], [], x]],
     [top(catch t(L)) || L <- [[1, 2], <<1>>]],
     [top(catch cc(b)), top(catch bm(x)), top(catch tc(b))],
     wide($p, [{a, 1}], 3, 4, 5, 6, 7, 8, 9, 10, 11),
     prim_buffer:size(Buf),
     top(catch prim_buffer:size(x)),
     lists:flatten(io_lib:format("~p ~w ~s", [{a, "b", 1.5}, [1, 2], "c"])),
     [bs(B) || B <- [<<>>, <<1>>, <<1:9>>, <<1,2,3:5>>, binary:part(<<1,2,3,4>>, 1, 2)]],
     [top(catch bs(X)) || X <- [x, 1, [1], {1}]],
     [gbs(X) || X <- [<<1,2>>, <<1>>, <<1:3>>, x, [], 1.0]],
     [[case R of {'EXIT', {Reason, _}} -> Reason; _ -> R end || R <- misc(X)]
      || X <- [[1, 2], [1 | 2], -5, 1 bsl 70, {a, b}, #{a => 1}, x]],
     catch rr(x),
     [top(catch ar(1, 0)), top(catch ar(1, ok)), top(catch -id(a)), top(catch bnot id(1.0)),
      gar(5), nzm(id(-1.0), id(0.0)), nzm(id(0), id(-0.0)), nzm(id(-1), id(0.0)), nzn(id(0.0))],
     [hmf(M) || M <- [#{a => 1, b => 2}, #{[] => 1, 42.0 => 2}, #{#{k => v} => 3}, #{42.0 => 1}, #{}]],
     body_map_bifs(),
     [top(catch length(id([1 | 2]))), top(catch abs(id(a))),
      top(catch map_get(a, id(#{}))), top(catch map_get(a, id(x))), top(catch is_map_key(a, id(x)))],
     [gl([1, 2]), gl([1 | 2]), gl(x), ga(-5), ga(x), ga(0), gn(self()), gn(x),
      gm(a, #{a => 1}), gm(b, #{a => 1}), gm(a, x), gk(a, #{a => 1}), gk(b, #{}), gk(a, x)],
     [ov(<<0:64, 0>>), sk(2, <<1, 2, 3>>), top(catch sk(-1, <<1>>)), top(catch sk(a, <<1>>))],
     re:replace(<<"a\nb\nc">>, "\n", "<br />", [global, {return, binary}]),
     erlang:phash2([lists:flatten(io_lib:format("      ~w: { sorter: '~s' },\n", [I, "CTValSorter"]))
                    || I <- lists:seq(1, 300)]),
     try rr2() catch C:R:S -> {C, R, [{M, F} || {M, F, _, _} <- lists:sublist(S, 2)]} end,
     [mkm(1, 2) =:= maps:from_list([{aaa_fresh_key, 2}, {ok, 1}]),
      [mkm(1, 2)] =:= binary_to_term(term_to_binary([mkm(1, 2)])),
      (id(mkm(1, 2)))#{ok := 3, aaa_fresh_key => 4} =:= #{ok => 3, aaa_fresh_key => 4},
      map_size((id(mkm(1, 2)))#{ok => 5}), maps:get(ok, (id(mkm(1, 2)))#{ok => 5}),
      maps:keys(mkm(1, 2))],
     [top(catch tsz(id([a]))), cec(), lnc(crash), lnc(x),
      try erlang:fun_info(id(abc), module) catch C2:R2 -> {C2, R2} end],
     [max(id({1.0, b}), id({1, b})), min(id(1), id(1.0)), recs(),
      [ea(T) || T <- [apply, apply_last, double, fixed]]],
     [bsi(), cl(), rd()],
     begin
         K = {key, 1},
         M = #{K => value, a => 1, b => 2, c => 3, d => 4, e => 5, f => 6, g => 7},
         [yget(K, M), ykey(K, M), ykey({missing, 2}, M), top(catch yget({nope}, not_a_map))]
     end,
     begin
         Off = list_to_binary(lists:duplicate(80, $a)),
         Part = binary:part(Off, 1, 3),
         [ib(Part), ib(Off), ib(<<"literal">>), ib(<<>>), ib(<<5:3>>), ib(id(<<"x">>)), ib(a)]
     end].
"#;

/// Runs `module:run/0` in a child test process when this process is one; returns whether it was.
fn run_child_case() -> bool {
    let Some(beam_path) = std::env::var_os(CHILD) else {
        return false;
    };
    let module = std::env::var(CHILD_MODULE).unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &std::fs::read(beam_path).unwrap()).unwrap();
    let actual = vm.eval_scheduled(&module, "run", &[], 1).unwrap();
    println!("RESULT:{}", actual.text());
    arinsal_vm::erts_exit(0)
}

/// Compares `module:run/0` under BeamAsm and under OTP 29.1.1.
fn assert_native_matches(test: &str, module: &str, source: &str) {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this test");
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = match reference.call(module, "run", &[]) {
        CallResult::Ok(term) => format!("{term}"),
        other => panic!("OTP call failed: {other:?}"),
    };

    let dir = std::env::temp_dir().join(format!("arinsal-{test}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let beam_path = dir.join(format!("{module}.beam"));
    std::fs::write(&beam_path, beam).unwrap();
    let run_child = || {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([test, "--nocapture"])
            .env(CHILD, &beam_path)
            .env(CHILD_MODULE, module)
            .output_polled()
            .unwrap();
        assert!(
            output.status.success(),
            "{} child failed ({:?}): stdout={} stderr={}",
            "native",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("RESULT:"))
            .expect("child prints a result")
            .to_owned()
    };
    let native = run_child();
    assert_eq!(native, expected, "BeamAsm result must match OTP");
    drop(std::fs::remove_dir_all(dir));
}

#[test]
fn large_select_val_loads_and_runs_like_erts() {
    if run_child_case() {
        return;
    }
    let clauses = (0..5_000)
        .map(|value| {
            let writes = (0..16)
                .map(|index| format!("put({{native_large_select, {index}}}, X)"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{value} -> begin {writes}, {value} end")
        })
        .collect::<Vec<_>>()
        .join("; ");
    let source = format!(
        "-module(native_large_select).\n-export([run/0, f/1]).\n\
         f(X) -> case X of {clauses}; _ -> miss end.\n\
         run() -> {{f(0), f(2500), f(4999), f(-1)}}.\n"
    );
    assert_native_matches(
        "large_select_val_loads_and_runs_like_erts",
        "native_large_select",
        &source,
    );
}

#[test]
#[cfg(target_arch = "aarch64")]
fn native_regressions_match_otp() {
    if run_child_case() {
        return;
    }
    assert_native_matches("native_regressions_match_otp", MODULE, SOURCE);
}

#[test]
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn native_comparison_bifs_match_otp() {
    if run_child_case() {
        return;
    }
    assert_native_matches(
        "native_comparison_bifs_match_otp",
        COMPARE_MODULE,
        COMPARE_SOURCE,
    );
}

#[test]
#[cfg(target_arch = "x86_64")]
fn x86_bit_getters_match_otp() {
    if run_child_case() {
        return;
    }
    assert_native_matches(
        "x86_bit_getters_match_otp",
        BIT_GETTER_MODULE,
        BIT_GETTER_SOURCE,
    );
}

#[test]
#[cfg(target_arch = "aarch64")]
fn native_bit_syntax_survives_gc_pressure() {
    if run_child_case() {
        return;
    }
    assert_native_matches(
        "native_bit_syntax_survives_gc_pressure",
        GC_MODULE,
        GC_SOURCE,
    );
}

#[test]
#[cfg(target_arch = "aarch64")]
fn native_bif_error_frames_match_otp() {
    if run_child_case() {
        return;
    }
    assert_native_matches(
        "native_bif_error_frames_match_otp",
        FRAMES_MODULE,
        FRAMES_SOURCE,
    );
}

#[test]
#[cfg(target_arch = "aarch64")]
fn native_lazy_debug_bif_frames_match_otp() {
    if run_child_case() {
        return;
    }
    assert_native_matches(
        "native_lazy_debug_bif_frames_match_otp",
        BIF_FRAMES_MODULE,
        BIF_FRAMES_SOURCE,
    );
}

#[test]
#[cfg(target_arch = "aarch64")]
fn native_list_field_loads_match_otp() {
    if run_child_case() {
        return;
    }
    assert_native_matches(
        "native_list_field_loads_match_otp",
        "native_list_fields",
        LIST_FIELDS_SOURCE,
    );
}
